// SPDX-License-Identifier: MPL-2.0
//! Non-blocking asynchronous GPU texture readback for single-threaded wasm32 hosts.
//! Drives bounded `MAP_READ` transfers via `map_async` + `device.poll(PollType::Poll)`
//! so QLIE save thumbnails (`dat\s`) and screen captures (`cap`) never stall the worker.
use super::Gpu;
use anyhow::{Context, Result, ensure};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
};

const MAX_PENDING_READBACKS: usize = 4;
const MAX_CACHED_RESULTS: usize = 8;

const STATE_PENDING: u8 = 0;
const STATE_READY: u8 = 1;
const STATE_FAILED: u8 = 2;

struct PendingReadback {
    width: u32,
    height: u32,
    stride: u32,
    bgra: bool,
    buffer: wgpu::Buffer,
    state: Arc<AtomicU8>,
}

#[derive(Default)]
pub(super) struct BrowserReadbackActor {
    pending: BTreeMap<String, PendingReadback>,
    ready: BTreeMap<String, Arc<[u8]>>,
    ready_order: VecDeque<String>,
}

impl BrowserReadbackActor {
    pub(super) fn poll(&mut self, gpu: &Gpu) {
        if self.pending.is_empty() {
            return;
        }
        let _ = gpu.device.poll(wgpu::PollType::Poll);
        let finished: Vec<String> = self
            .pending
            .iter()
            .filter_map(|(k, p)| {
                let s = p.state.load(Ordering::Acquire);
                (s == STATE_READY).then(|| k.clone())
            })
            .collect();
        for key in finished {
            if let Some(job) = self.pending.remove(&key) {
                if let Ok(pixels) = extract_pixels(&job) {
                    self.store_ready(key, pixels);
                }
            }
        }
    }

    pub(super) fn poll_or_start(
        &mut self,
        gpu: &Gpu,
        key: &str,
        texture: &wgpu::Texture,
        size: [u32; 2],
    ) -> Result<Option<Arc<[u8]>>> {
        let _ = gpu.device.poll(wgpu::PollType::Poll);
        if let Some(pixels) = self.ready.remove(key) {
            self.ready_order.retain(|k| k != key);
            return Ok(Some(pixels));
        }
        if let Some(job) = self.pending.get(key) {
            match job.state.load(Ordering::Acquire) {
                STATE_PENDING => return Ok(None),
                STATE_FAILED => {
                    self.pending.remove(key);
                    anyhow::bail!("browser GPU readback mapping failed for {key}");
                }
                STATE_READY => {
                    let job = self.pending.remove(key).expect("pending key present");
                    return Ok(Some(extract_pixels(&job)?));
                }
                _ => unreachable!(),
            }
        }
        if self.pending.len() >= MAX_PENDING_READBACKS {
            return Ok(None);
        }
        let format = texture.format();
        ensure!(
            matches!(
                format,
                wgpu::TextureFormat::Rgba8UnormSrgb
                    | wgpu::TextureFormat::Bgra8UnormSrgb
                    | wgpu::TextureFormat::Rgba8Unorm
                    | wgpu::TextureFormat::Bgra8Unorm
            ),
            "unsupported RGBA8 browser readback source format: {format:?}"
        );
        let [width, height] = size;
        crysirror_image::rgba_len(width, height)?;
        let stride = (width * 4).div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT)
            * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
        let buffer = gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("browser async capture readback"),
            size: u64::from(stride) * u64::from(height),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut enc = gpu.device.create_command_encoder(&Default::default());
        enc.copy_texture_to_buffer(
            texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(stride),
                    rows_per_image: Some(height),
                },
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        gpu.queue.submit([enc.finish()]);
        let state = Arc::new(AtomicU8::new(STATE_PENDING));
        let callback_state = state.clone();
        buffer.slice(..).map_async(wgpu::MapMode::Read, move |res| {
            callback_state.store(
                if res.is_ok() { STATE_READY } else { STATE_FAILED },
                Ordering::Release,
            );
        });
        let _ = gpu.device.poll(wgpu::PollType::Poll);
        let job = PendingReadback {
            width,
            height,
            stride,
            bgra: matches!(
                format,
                wgpu::TextureFormat::Bgra8UnormSrgb | wgpu::TextureFormat::Bgra8Unorm
            ),
            buffer,
            state,
        };
        match job.state.load(Ordering::Acquire) {
            STATE_READY => Ok(Some(extract_pixels(&job)?)),
            STATE_FAILED => anyhow::bail!("browser GPU readback mapping failed for {key}"),
            _ => {
                self.pending.insert(key.to_owned(), job);
                Ok(None)
            }
        }
    }

    fn store_ready(&mut self, key: String, pixels: Arc<[u8]>) {
        self.ready_order.retain(|k| k != &key);
        self.ready_order.push_back(key.clone());
        self.ready.insert(key, pixels);
        while self.ready_order.len() > MAX_CACHED_RESULTS {
            if let Some(old) = self.ready_order.pop_front() {
                self.ready.remove(&old);
            }
        }
    }
}

fn extract_pixels(job: &PendingReadback) -> Result<Arc<[u8]>> {
    let data = job
        .buffer
        .slice(..)
        .get_mapped_range()
        .context("map browser readback range")?;
    let row_bytes = job.width as usize * 4;
    let mut pixels = Vec::with_capacity(row_bytes * job.height as usize);
    for row in data.chunks_exact(job.stride as usize).take(job.height as usize) {
        pixels.extend_from_slice(&row[..row_bytes]);
    }
    drop(data);
    job.buffer.unmap();
    if job.bgra {
        for p in pixels.chunks_exact_mut(4) {
            p.swap(0, 2);
        }
    }
    Ok(Arc::from(pixels))
}

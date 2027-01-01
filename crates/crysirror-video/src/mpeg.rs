// SPDX-License-Identifier: MPL-2.0
//! Incremental MPEG CPU services. Callers own readers, cancellation, queues,
//! playback clocks and native policy. No VM, filesystem path or device is held.
#[cfg(feature = "mpeg")]
use anyhow::{Context, Result, bail, ensure};
#[cfg(feature = "mpeg")]
use na_mpeg2_decoder::{Ac3AudioDecoder, Demuxer, MpaAudioDecoder, StreamType};
#[cfg(feature = "mpeg")]
use std::io::{Read, Seek, SeekFrom};
pub const CHUNK_BYTES: usize = 256 * 1024;
pub const MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VideoFrame {
    pub pts_ms: i64,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioChunk {
    pub pts_ms: i64,
    pub sample_rate: u32,
    pub channels: u16,
    pub samples: Vec<i16>,
}
#[derive(Clone, Copy, Debug, Default)]
pub struct DecodeStats {
    pub encoded_bytes: u64,
    pub outputs: u64,
    pub cancelled: bool,
}
#[cfg(feature = "mpeg")]
mod imp {
use super::*;
/// Sequence metadata read through the caller's seekable capability. Cursor
/// position is restored; absence of a header is distinct from a read failure.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SequenceInfo {
    pub width: u32,
    pub height: u32,
    pub frame_ms: f64,
}
pub fn sequence_info(reader: &mut (impl Read + Seek)) -> Result<Option<SequenceInfo>> {
    let start = reader.stream_position()?;
    let mut head = Vec::new();
    let read = reader.by_ref().take(64 * 1024).read_to_end(&mut head);
    let restored = reader.seek(SeekFrom::Start(start));
    read.context("MPEG sequence read")?;
    restored.context("restore MPEG sequence cursor")?;
    Ok(
        crate::mpeg_probe::find_sequence_header(&head).map(|h| SequenceInfo {
            width: u32::from(h.width),
            height: u32::from(h.height),
            frame_ms: crate::mpeg_probe::fps_from_frame_rate_code(h.frame_rate_code)
                .map_or(1000. / 29.97, |fps| 1000. / f64::from(fps)),
        }),
    )
}
/// Identify an MPEG-1/2 program or elementary stream without consuming the
/// caller's seekable capability cursor.
pub fn is_input(reader: &mut (impl Read + Seek)) -> Result<bool> {
    let start = reader.stream_position()?;
    let mut head = Vec::new();
    let read = reader.by_ref().take(64 * 1024).read_to_end(&mut head);
    let restored = reader.seek(SeekFrom::Start(start));
    read.context("MPEG probe read")?;
    restored.context("restore MPEG probe cursor")?;
    if head.len() >= 4 && head[..3] == [0, 0, 1] && matches!(head[3], 0xBA | 0xB3) {
        return Ok(true);
    }
    Ok(crate::mpeg_probe::find_sequence_header(&head).is_some())
}
fn video_frame(
    f: &na_mpeg2_decoder::Frame,
    crop: Option<(u32, u32)>,
    index: u64,
    per_frame: f64,
) -> Result<VideoFrame> {
    ensure!(
        f.width > 0
            && f.height > 0
            && f.width <= 8192
            && f.height <= 8192
            && f.width * f.height * 4 <= MAX_FRAME_BYTES,
        "MPEG decoded frame budget"
    );
    let (w, h) = (f.width as u32, f.height as u32);
    let mut rgba = vec![0; f.width * f.height * 4];
    na_mpeg2_decoder::frame_to_rgba_bt601_limited(f, &mut rgba);
    let (width, height) = crop.filter(|&(cw, ch)| cw < w || ch < h).unwrap_or((w, h));
    ensure!(
        width > 0 && height > 0 && width <= w && height <= h,
        "MPEG sequence crop exceeds decoded frame"
    );
    if width != w || height != h {
        let mut cropped = Vec::with_capacity(width as usize * height as usize * 4);
        for y in 0..height as usize {
            cropped.extend_from_slice(&rgba[y * f.width * 4..y * f.width * 4 + width as usize * 4]);
        }
        rgba = cropped;
    }
    Ok(VideoFrame {
        pts_ms: f
            .pts_90k
            .map_or((index as f64 * per_frame) as i64, |pts| pts / 90),
        width,
        height,
        rgba,
    })
}
fn video_frame_packed_alpha(
    f: &na_mpeg2_decoder::Frame,
    crop: Option<(u32, u32)>,
    index: u64,
    per_frame: f64,
) -> Result<VideoFrame> {
    ensure!(
        f.width > 0
            && f.height > 0
            && f.width <= 8192
            && f.height <= 8192
            && f.width * f.height * 4 <= MAX_FRAME_BYTES,
        "MPEG decoded frame budget"
    );
    let (w, h) = (f.width as u32, f.height as u32);
    let (width, height) = crop.filter(|&(cw, ch)| cw < w || ch < h).unwrap_or((w, h));
    ensure!(
        width > 0 && height > 0 && width <= w && height <= h,
        "MPEG sequence crop exceeds decoded frame"
    );
    ensure!(
        height >= 2 && height % 2 == 0,
        "packed-alpha video height must be positive and even"
    );
    let out_w = width as usize;
    let half_h = (height / 2) as usize;
    let (cx, cy) = f.chroma_shifts();
    let w_uv = f.width >> cx;
    let mut rgba = vec![0u8; out_w * half_h * 4];
    for y in 0..half_h {
        let y_row = &f.data_y[y * f.linesize_y..][..out_w];
        let uv_y = y >> cy;
        let u_row = &f.data_u[uv_y * f.linesize_u..][..w_uv];
        let v_row = &f.data_v[uv_y * f.linesize_v..][..w_uv];

        let ay = half_h + y;
        let ay_row = &f.data_y[ay * f.linesize_y..][..out_w];
        let auv_y = ay >> cy;
        let au_row = &f.data_u[auv_y * f.linesize_u..][..w_uv];
        let av_row = &f.data_v[auv_y * f.linesize_v..][..w_uv];

        let out_row = &mut rgba[y * out_w * 4..(y + 1) * out_w * 4];
        if cx == 1 && out_w % 2 == 0 {
            for (pair_idx, ((px_pair, y_pair), ay_pair)) in out_row
                .chunks_exact_mut(8)
                .zip(y_row.chunks_exact(2))
                .zip(ay_row.chunks_exact(2))
                .enumerate()
            {
                let d = u_row[pair_idx] as i32 - 128;
                let e = v_row[pair_idx] as i32 - 128;
                let r_uv = 409 * e + 128;
                let g_uv = -100 * d - 208 * e + 128;
                let b_uv = 516 * d + 128;

                let ad = au_row[pair_idx] as i32 - 128;
                let ae = av_row[pair_idx] as i32 - 128;
                let ag_uv = -100 * ad - 208 * ae + 128;

                let c0 = 298 * (y_pair[0] as i32 - 16).max(0);
                let ac0 = 298 * (ay_pair[0] as i32 - 16).max(0);
                px_pair[0] = ((c0 + r_uv) >> 8).clamp(0, 255) as u8;
                px_pair[1] = ((c0 + g_uv) >> 8).clamp(0, 255) as u8;
                px_pair[2] = ((c0 + b_uv) >> 8).clamp(0, 255) as u8;
                px_pair[3] = ((ac0 + ag_uv) >> 8).clamp(0, 255) as u8;

                let c1 = 298 * (y_pair[1] as i32 - 16).max(0);
                let ac1 = 298 * (ay_pair[1] as i32 - 16).max(0);
                px_pair[4] = ((c1 + r_uv) >> 8).clamp(0, 255) as u8;
                px_pair[5] = ((c1 + g_uv) >> 8).clamp(0, 255) as u8;
                px_pair[6] = ((c1 + b_uv) >> 8).clamp(0, 255) as u8;
                px_pair[7] = ((ac1 + ag_uv) >> 8).clamp(0, 255) as u8;
            }
        } else {
            for (x, px) in out_row.chunks_exact_mut(4).enumerate() {
                let uv_x = x >> cx;
                // Top half: BT.601 limited-range RGB (exact match to
                // `na_mpeg2_decoder::frame_to_rgba_bt601_limited`).
                let c = (y_row[x] as i32 - 16).max(0);
                let d = u_row[uv_x] as i32 - 128;
                let e = v_row[uv_x] as i32 - 128;
                let r = ((298 * c + 409 * e + 128) >> 8).clamp(0, 255) as u8;
                let g = ((298 * c - 100 * d - 208 * e + 128) >> 8).clamp(0, 255) as u8;
                let b = ((298 * c + 516 * d + 128) >> 8).clamp(0, 255) as u8;
                // Bottom half: BT.601 limited-range green channel supplies alpha.
                let ac = (ay_row[x] as i32 - 16).max(0);
                let ad = au_row[uv_x] as i32 - 128;
                let ae = av_row[uv_x] as i32 - 128;
                let a = ((298 * ac - 100 * ad - 208 * ae + 128) >> 8).clamp(0, 255) as u8;
                px[0] = r;
                px[1] = g;
                px[2] = b;
                px[3] = a;
            }
        }
    }
    Ok(VideoFrame {
        pts_ms: f
            .pts_90k
            .map_or((index as f64 * per_frame) as i64, |pts| pts / 90),
        width,
        height: half_h as u32,
        rgba,
    })
}
fn decode_video_frame(
    f: &na_mpeg2_decoder::Frame,
    crop: Option<(u32, u32)>,
    index: u64,
    per_frame: f64,
    packed_alpha: bool,
) -> Result<VideoFrame> {
    if packed_alpha {
        video_frame_packed_alpha(f, crop, index, per_frame)
    } else {
        video_frame(f, crop, index, per_frame)
    }
}
/// Callback true continues, false stops intentionally. Read/decode/callback
/// errors are errors, never an EOF. Sequence crop, BT601 and PTS truncation
/// match the pinned RealLive movie helper; delayed frames flush at true EOF.
pub fn decode_video<R: Read + Seek>(
    mut reader: R,
    cancel: impl Fn() -> bool,
    mut output: impl FnMut(VideoFrame) -> Result<bool>,
) -> Result<DecodeStats> {
    let mut stats = DecodeStats::default();
    if cancel() {
        stats.cancelled = true;
        return Ok(stats);
    }
    let header = sequence_info(&mut reader)?;
    let per_frame = header.map_or(1000. / 29.97, |h| h.frame_ms);
    let crop = header.map(|h| (h.width, h.height));
    let mut pipe = na_mpeg2_decoder::MpegVideoPipeline::new();
    let mut bytes = vec![0; CHUNK_BYTES];
    let mut alive = true;
    let mut callback_error = None;
    loop {
        if cancel() || !alive {
            stats.cancelled = true;
            break;
        }
        let n = reader.read(&mut bytes).context("MPEG video read")?;
        if n == 0 {
            let result = pipe.flush_with(|f| {
                if alive && !cancel() {
                    match video_frame(&f, crop, stats.outputs, per_frame).and_then(&mut output) {
                        Ok(keep) => {
                            stats.outputs += 1;
                            alive = keep
                        }
                        Err(e) => {
                            callback_error = Some(e);
                            alive = false
                        }
                    }
                }
            });
            if let Some(e) = callback_error {
                return Err(e);
            }
            result.map_err(|e| anyhow::anyhow!("MPEG video flush: {e}"))?;
            stats.cancelled = !alive || cancel();
            break;
        }
        stats.encoded_bytes = stats
            .encoded_bytes
            .checked_add(n as u64)
            .context("MPEG input counter overflow")?;
        let result = pipe.push_with(&bytes[..n], None, |f| {
            if alive && !cancel() {
                match video_frame(&f, crop, stats.outputs, per_frame).and_then(&mut output) {
                    Ok(keep) => {
                        stats.outputs += 1;
                        alive = keep
                    }
                    Err(e) => {
                        callback_error = Some(e);
                        alive = false
                    }
                }
            }
        });
        if let Some(e) = callback_error {
            return Err(e);
        }
        result.map_err(|e| anyhow::anyhow!("MPEG video decode: {e}"))?;
    }
    ensure!(
        stats.cancelled || stats.outputs > 0,
        "MPEG stream produced no video frames"
    );
    Ok(stats)
}
pub(crate) fn chunk(pts_ms: i64, rate: u32, channels: u16, samples: &[f32]) -> Result<AudioChunk> {
    ensure!(
        (8000..=192000).contains(&rate)
            && (1..=8).contains(&channels)
            && samples.len() <= 4 * 1024 * 1024
            && samples.len() % channels as usize == 0,
        "MPEG audio chunk format/budget"
    );
    ensure!(
        samples.iter().all(|v| v.is_finite()),
        "MPEG audio nonfinite sample"
    );
    Ok(AudioChunk {
        pts_ms,
        sample_rate: rate,
        channels,
        samples: samples
            .iter()
            .map(|&s| (s.clamp(-1., 1.) * 32767.) as i16)
            .collect(),
    })
}
fn lpcm(data: &[u8], pts: i64) -> Result<AudioChunk> {
    ensure!(data.len() >= 8, "truncated DVD LPCM packet");
    let l = &data[4..];
    let format = l[1];
    let channels = u16::from((format & 7) + 1);
    let rate = match (format >> 4) & 3 {
        0 => 48000,
        1 => 96000,
        2 => 44100,
        _ => 32000,
    };
    let samples = match format >> 6 {
        0 => l[3..]
            .chunks_exact(2)
            .map(|b| i16::from_be_bytes([b[0], b[1]]) as f32 / 32768.)
            .collect::<Vec<_>>(),
        2 => l[3..]
            .chunks_exact(3)
            .map(|b| {
                let raw = ((b[0] as i32) << 24) | ((b[1] as i32) << 16) | ((b[2] as i32) << 8);
                raw as f32 / 2147483648.
            })
            .collect(),
        _ => bail!("unsupported DVD LPCM bit depth"),
    };
    ensure!(!samples.is_empty(), "empty DVD LPCM packet");
    chunk(pts, rate, channels, &samples)
}
/// Strict incremental audio demux: unlike the original convenience pipeline,
/// decoder Result errors are not discarded. Codec-internal resynchronization
/// remains codec behavior; no claim of detecting every damaged bit is made.
pub fn decode_audio<R: Read>(
    mut reader: R,
    cancel: impl Fn() -> bool,
    mut output: impl FnMut(AudioChunk) -> Result<bool>,
) -> Result<DecodeStats> {
    let mut stats = DecodeStats::default();
    let mut demux = Demuxer::new_auto();
    let mut mpa = MpaAudioDecoder::new();
    let mut ac3 = Ac3AudioDecoder::new();
    let mut packets = Vec::new();
    let mut bytes = vec![0; CHUNK_BYTES];
    let mut alive = true;
    loop {
        if cancel() || !alive {
            stats.cancelled = true;
            break;
        }
        let n = reader.read(&mut bytes).context("MPEG audio read")?;
        if n == 0 {
            break;
        }
        stats.encoded_bytes = stats
            .encoded_bytes
            .checked_add(n as u64)
            .context("MPEG audio input counter")?;
        packets.clear();
        demux.push_into(&bytes[..n], None, &mut packets);
        for packet in packets.drain(..) {
            if cancel() || !alive {
                stats.cancelled = true;
                break;
            }
            let pts = packet.pts_90k.map(|p| p / 90);
            let mut callback_error = None;
            let mut emit = |pts, rate, channels, samples: &[f32]| {
                if alive && !cancel() {
                    match chunk(pts, rate, channels, samples).and_then(&mut output) {
                        Ok(keep) => {
                            stats.outputs += 1;
                            alive = keep
                        }
                        Err(e) => {
                            callback_error = Some(e);
                            alive = false
                        }
                    }
                }
            };
            match packet.stream_type {
                StreamType::MpegAudio => mpa
                    .push_with(&packet.data, pts, |c| {
                        emit(c.pts_ms, c.sample_rate, c.channels, &c.samples)
                    })
                    .map_err(|e| anyhow::anyhow!("MPEG audio decode: {e}"))?,
                StreamType::DvdLpcmAudio => {
                    let (&id, rest) = packet
                        .data
                        .split_first()
                        .context("empty DVD private audio packet")?;
                    match id {
                        0x80..=0x87 => {
                            let payload = if rest.len() >= 3 { &rest[3..] } else { rest };
                            ac3.push_with(payload, Some(pts.unwrap_or(0)), |c| {
                                emit(c.pts_ms, c.sample_rate, c.channels, &c.samples)
                            })
                            .map_err(|e| anyhow::anyhow!("AC3 decode: {e}"))?;
                        }
                        0xa0..=0xaf => {
                            let c = lpcm(&packet.data, pts.unwrap_or(0))?;
                            alive = output(c)?;
                            stats.outputs += 1;
                        }
                        _ => bail!("unsupported DVD private audio substream {id:#x}"),
                    }
                }
                _ => {}
            }
            if let Some(e) = callback_error {
                return Err(e);
            }
        }
    }
    Ok(stats)
}

const STREAM_CHUNK_BYTES: usize = 64 * 1024;
const DECODE_SLICE_BYTES: usize = 4 * 1024;
const AUDIO_PROBE_BYTES: u64 = 1024 * 1024;

/// Incremental single-frame MPEG-1/2 decoder for cooperative single-threaded
/// hosts (e.g. wasm32). Matches `decode_video` sequence crop, BT.601 conversion,
/// and PTS semantics while buffering 64 KiB reads and feeding 4 KiB decode
/// slices so each `next_frame()` call decodes ~1 picture instead of a multi-frame
/// burst.
pub struct FrameDecoder<R: Read + Seek> {
    reader: R,
    pipe: na_mpeg2_decoder::MpegVideoPipeline,
    crop: Option<(u32, u32)>,
    per_frame: f64,
    packed_alpha: bool,
    metadata: Option<crate::VideoMetadata>,
    chunk: Vec<u8>,
    buf_pos: usize,
    buf_len: usize,
    queue: std::collections::VecDeque<VideoFrame>,
    outputs: u64,
    encoded_bytes: u64,
    flushed: bool,
}

impl<R: Read + Seek> FrameDecoder<R> {
    pub fn open(reader: R) -> Result<Self> {
        Self::open_with_packed_alpha(reader, false)
    }

    pub fn open_with_packed_alpha(mut reader: R, packed_alpha: bool) -> Result<Self> {
        let header = sequence_info(&mut reader)?;
        let per_frame = header.map_or(1000. / 29.97, |h| h.frame_ms);
        let crop = header.map(|h| (h.width, h.height));
        let metadata = header.map(|h| crate::VideoMetadata {
            size: [h.width, h.height],
            duration_ms: None,
            frame_ms: Some(h.frame_ms),
        });
        Ok(Self {
            reader,
            pipe: na_mpeg2_decoder::MpegVideoPipeline::new(),
            crop,
            per_frame,
            packed_alpha,
            metadata,
            chunk: vec![0u8; STREAM_CHUNK_BYTES],
            buf_pos: 0,
            buf_len: 0,
            queue: std::collections::VecDeque::new(),
            outputs: 0,
            encoded_bytes: 0,
            flushed: false,
        })
    }

    pub fn metadata(&self) -> Option<crate::VideoMetadata> {
        self.metadata
    }

    pub fn next_frame(&mut self) -> Result<Option<VideoFrame>> {
        while self.queue.is_empty() {
            if self.flushed {
                return Ok(None);
            }
            let crop = self.crop;
            let per_frame = self.per_frame;
            let packed_alpha = self.packed_alpha;
            if self.buf_pos >= self.buf_len {
                let n = self.reader.read(&mut self.chunk).context("MPEG video read")?;
                self.buf_pos = 0;
                self.buf_len = n;
                if n == 0 {
                    self.flushed = true;
                    let mut callback_error = None;
                    let result = self.pipe.flush_with(|f| {
                        if callback_error.is_none() {
                            match decode_video_frame(&f, crop, self.outputs, per_frame, packed_alpha)
                            {
                                Ok(frame) => {
                                    self.outputs += 1;
                                    self.queue.push_back(frame);
                                }
                                Err(e) => callback_error = Some(e),
                            }
                        }
                    });
                    if let Some(e) = callback_error {
                        return Err(e);
                    }
                    result.map_err(|e| anyhow::anyhow!("MPEG video flush: {e}"))?;
                    ensure!(self.outputs > 0, "MPEG stream produced no video frames");
                    break;
                }
                self.encoded_bytes = self
                    .encoded_bytes
                    .checked_add(n as u64)
                    .context("MPEG input counter overflow")?;
            }
            let start = self.buf_pos;
            let end = (start + DECODE_SLICE_BYTES).min(self.buf_len);
            self.buf_pos = end;
            let mut callback_error = None;
            let result = self.pipe.push_with(&self.chunk[start..end], None, |f| {
                if callback_error.is_none() {
                    match decode_video_frame(&f, crop, self.outputs, per_frame, packed_alpha) {
                        Ok(frame) => {
                            self.outputs += 1;
                            self.queue.push_back(frame);
                        }
                        Err(e) => callback_error = Some(e),
                    }
                }
            });
            if let Some(e) = callback_error {
                return Err(e);
            }
            result.map_err(|e| anyhow::anyhow!("MPEG video decode: {e}"))?;
        }
        Ok(self.queue.pop_front())
    }
}

fn f32_audio_chunk(
    pts_ms: i64,
    rate: u32,
    channels: u16,
    samples: Vec<f32>,
) -> Result<crate::asf::AudioChunk> {
    ensure!(
        (8000..=192000).contains(&rate)
            && (1..=8).contains(&channels)
            && samples.len() <= 4 * 1024 * 1024
            && samples.len() % channels as usize == 0,
        "MPEG audio chunk format/budget"
    );
    ensure!(
        samples.iter().all(|v| v.is_finite()),
        "MPEG audio nonfinite sample"
    );
    Ok(crate::asf::AudioChunk {
        pts_ms,
        sample_rate: rate,
        channels,
        samples,
    })
}

fn lpcm_f32(data: &[u8], pts: i64) -> Result<crate::asf::AudioChunk> {
    ensure!(data.len() >= 8, "truncated DVD LPCM packet");
    let l = &data[4..];
    let format = l[1];
    let channels = u16::from((format & 7) + 1);
    let rate = match (format >> 4) & 3 {
        0 => 48000,
        1 => 96000,
        2 => 44100,
        _ => 32000,
    };
    let samples = match format >> 6 {
        0 => l[3..]
            .chunks_exact(2)
            .map(|b| i16::from_be_bytes([b[0], b[1]]) as f32 / 32768.)
            .collect::<Vec<_>>(),
        2 => l[3..]
            .chunks_exact(3)
            .map(|b| {
                let raw = ((b[0] as i32) << 24) | ((b[1] as i32) << 16) | ((b[2] as i32) << 8);
                raw as f32 / 2147483648.
            })
            .collect(),
        _ => bail!("unsupported DVD LPCM bit depth"),
    };
    ensure!(!samples.is_empty(), "empty DVD LPCM packet");
    f32_audio_chunk(pts, rate, channels, samples)
}

/// Incremental MPEG-PS/TS audio-track probe result for non-blocking hosts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioProbeState {
    Pending,
    Ready,
    NoAudio,
}

/// Incremental MPEG-PS/TS audio-track decoder (MP1/2/3, AC3, DVD LPCM) for
/// cooperative single-threaded hosts.
pub struct AudioDecoder<R: Read> {
    reader: R,
    demux: Demuxer,
    mpa: MpaAudioDecoder,
    ac3: Ac3AudioDecoder,
    chunk: Vec<u8>,
    queue: std::collections::VecDeque<crate::asf::AudioChunk>,
    rate: u32,
    channels: u16,
    encoded_bytes: u64,
    eof: bool,
}

impl<R: Read> AudioDecoder<R> {
    /// Creates an incremental MPEG audio probe without performing upfront I/O.
    pub fn start_probe(reader: R) -> Self {
        Self {
            reader,
            demux: Demuxer::new_auto(),
            mpa: MpaAudioDecoder::new(),
            ac3: Ac3AudioDecoder::new(),
            chunk: vec![0u8; STREAM_CHUNK_BYTES],
            queue: std::collections::VecDeque::new(),
            rate: 0,
            channels: 0,
            encoded_bytes: 0,
            eof: false,
        }
    }

    /// Reads at most `max_bytes` from the stream toward discovering the first
    /// decoded audio chunk, bounded overall by `AUDIO_PROBE_BYTES` (1 MiB).
    pub fn probe_step(&mut self, max_bytes: u64) -> Result<AudioProbeState> {
        let start = self.encoded_bytes;
        while self.queue.is_empty()
            && !self.eof
            && self.encoded_bytes < AUDIO_PROBE_BYTES
            && self.encoded_bytes.saturating_sub(start) < max_bytes
        {
            self.pump_once()?;
        }
        if let Some(first) = self.queue.front() {
            self.rate = first.sample_rate;
            self.channels = first.channels;
            return Ok(AudioProbeState::Ready);
        }
        if self.eof || self.encoded_bytes >= AUDIO_PROBE_BYTES {
            return Ok(AudioProbeState::NoAudio);
        }
        Ok(AudioProbeState::Pending)
    }

    /// Probes up to `AUDIO_PROBE_BYTES` (1 MiB) for the first decoded audio
    /// chunk; returns `Ok(None)` cleanly for video-only MPEG streams.
    pub fn open(reader: R) -> Result<Option<Self>> {
        let mut decoder = Self::start_probe(reader);
        loop {
            match decoder.probe_step(AUDIO_PROBE_BYTES)? {
                AudioProbeState::Ready => return Ok(Some(decoder)),
                AudioProbeState::NoAudio => return Ok(None),
                AudioProbeState::Pending => {}
            }
        }
    }

    pub fn info(&self) -> (u32, u16) {
        (self.rate, self.channels)
    }

    pub fn encoded_bytes(&self) -> u64 {
        self.encoded_bytes
    }

    pub fn next_chunk(&mut self) -> Result<Option<crate::asf::AudioChunk>> {
        while self.queue.is_empty() && !self.eof {
            self.pump_once()?;
        }
        Ok(self.queue.pop_front())
    }

    fn pump_once(&mut self) -> Result<()> {
        let n = self.reader.read(&mut self.chunk).context("MPEG audio read")?;
        if n == 0 {
            self.eof = true;
            return Ok(());
        }
        self.encoded_bytes = self
            .encoded_bytes
            .checked_add(n as u64)
            .context("MPEG audio input counter")?;
        let mut packets = Vec::new();
        self.demux.push_into(&self.chunk[..n], None, &mut packets);
        for packet in packets {
            let pts = packet.pts_90k.map(|p| p / 90);
            let mut callback_error = None;
            match packet.stream_type {
                StreamType::MpegAudio => self
                    .mpa
                    .push_with(&packet.data, pts, |c| {
                        if callback_error.is_none() {
                            match f32_audio_chunk(c.pts_ms, c.sample_rate, c.channels, c.samples) {
                                Ok(chunk) => self.queue.push_back(chunk),
                                Err(e) => callback_error = Some(e),
                            }
                        }
                    })
                    .map_err(|e| anyhow::anyhow!("MPEG audio decode: {e}"))?,
                StreamType::DvdLpcmAudio => {
                    let (&id, rest) = packet
                        .data
                        .split_first()
                        .context("empty DVD private audio packet")?;
                    match id {
                        0x80..=0x87 => {
                            let payload = if rest.len() >= 3 { &rest[3..] } else { rest };
                            self.ac3
                                .push_with(payload, Some(pts.unwrap_or(0)), |c| {
                                    if callback_error.is_none() {
                                        match f32_audio_chunk(
                                            c.pts_ms,
                                            c.sample_rate,
                                            c.channels,
                                            c.samples,
                                        ) {
                                            Ok(chunk) => self.queue.push_back(chunk),
                                            Err(e) => callback_error = Some(e),
                                        }
                                    }
                                })
                                .map_err(|e| anyhow::anyhow!("AC3 decode: {e}"))?;
                        }
                        0xa0..=0xaf => {
                            self.queue.push_back(lpcm_f32(&packet.data, pts.unwrap_or(0))?);
                        }
                        _ => bail!("unsupported DVD private audio substream {id:#x}"),
                    }
                }
                _ => {}
            }
            if let Some(e) = callback_error {
                return Err(e);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sequence_metadata_preserves_the_capability_cursor() {
        let bytes = include_bytes!("../tests/fixtures/red_blue.mpg");
        let mut reader = std::io::Cursor::new(bytes);
        let info = sequence_info(&mut reader).unwrap().unwrap();
        assert!(info.width > 0 && info.height > 0 && info.frame_ms > 0.);
        assert_eq!(reader.position(), 0);
        struct PartialFailure {
            position: u64,
        }
        impl Read for PartialFailure {
            fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
                if self.position > 0 {
                    return Err(std::io::Error::other("partial source fault"));
                }
                out[0] = 0;
                self.position += 1;
                Ok(1)
            }
        }
        impl Seek for PartialFailure {
            fn seek(&mut self, target: SeekFrom) -> std::io::Result<u64> {
                match target {
                    SeekFrom::Current(0) => Ok(self.position),
                    SeekFrom::Start(p) => {
                        self.position = p;
                        Ok(p)
                    }
                    _ => unreachable!(),
                }
            }
        }
        let mut reader = PartialFailure { position: 0 };
        assert!(sequence_info(&mut reader).is_err());
        assert_eq!(reader.position, 0);
    }
    #[test]
    fn native_crop_and_pts_keep_top_left_pixels_and_signed_time() {
        let mut frame =
            na_mpeg2_decoder::Frame::new(16, 16, na_mpeg2_decoder::PixelFormat::Yuv420p);
        frame.data_y.fill(235);
        frame.pts_90k = Some(-9001);
        let actual = video_frame(&frame, Some((10, 9)), 8, 40.).unwrap();
        assert_eq!((actual.width, actual.height, actual.pts_ms), (10, 9, -100));
        assert_eq!(actual.rgba, vec![255; 10 * 9 * 4]);
        assert!(video_frame(&frame, Some((20, 9)), 0, 40.).is_err());
    }
    #[test]
    fn dvd_lpcm_uses_original_integer_conversion_and_rejects_unsupported_depth() {
        let mut bytes = vec![0xa0, 0, 0, 0, 0, 0, 0];
        bytes.extend_from_slice(&[0x80, 0, 0, 0, 0x7f, 0xff]);
        let result = lpcm(&bytes, 123).unwrap();
        assert_eq!(
            (result.pts_ms, result.sample_rate, result.channels),
            (123, 48000, 1)
        );
        assert_eq!(result.samples, vec![-32767, 0, 32766]);
        bytes[5] = 1 << 6;
        assert!(lpcm(&bytes, 0).is_err());
    }
    #[test]
    fn incremental_frame_decoder_matches_decode_video_and_handles_video_only_audio() {
        let bytes = include_bytes!("../tests/fixtures/red_blue.mpg");
        let mut probe_reader = std::io::Cursor::new(bytes.as_slice());
        assert!(is_input(&mut probe_reader).unwrap());
        assert_eq!(probe_reader.position(), 0);

        let mut expected = Vec::new();
        decode_video(std::io::Cursor::new(bytes.as_slice()), || false, |f| {
            expected.push(f);
            Ok(true)
        })
        .unwrap();
        assert!(!expected.is_empty());

        let mut dec = FrameDecoder::open(std::io::Cursor::new(bytes.as_slice())).unwrap();
        let meta = dec.metadata().expect("MPEG fixture sequence header");
        assert_eq!(meta.size, [expected[0].width, expected[0].height]);
        let mut actual = Vec::new();
        while let Some(frame) = dec.next_frame().unwrap() {
            actual.push(frame);
        }
        assert_eq!(actual, expected);
        assert!(
            AudioDecoder::open(std::io::Cursor::new(bytes.as_slice()))
                .unwrap()
                .is_none(),
            "video-only MPEG stream must return Ok(None) for audio"
        );

        // Verify incremental probe yields Pending across small slices before NoAudio.
        let mut padded = bytes.to_vec();
        padded.resize(256 * 1024, 0);
        let mut probe = AudioDecoder::start_probe(std::io::Cursor::new(padded.as_slice()));
        let mut pending_steps = 0usize;
        let final_state = loop {
            match probe.probe_step(64 * 1024).unwrap() {
                AudioProbeState::Pending => pending_steps += 1,
                other => break other,
            }
        };
        assert!(pending_steps >= 2, "expected incremental Pending steps, got {pending_steps}");
        assert_eq!(final_state, AudioProbeState::NoAudio);
    }
    #[test]
    fn incremental_mpeg_av_decodes_both_video_and_audio_streams() {
        let bytes = include_bytes!("../tests/fixtures/media_av.mpg");
        let mut probe_reader = std::io::Cursor::new(bytes.as_slice());
        assert!(is_input(&mut probe_reader).unwrap());
        assert_eq!(probe_reader.position(), 0);

        let mut vdec = FrameDecoder::open(std::io::Cursor::new(bytes.as_slice())).unwrap();
        let mut frames = 0usize;
        while let Some(frame) = vdec.next_frame().unwrap() {
            assert!(frame.width > 0 && frame.height > 0);
            assert_eq!(
                frame.rgba.len(),
                frame.width as usize * frame.height as usize * 4
            );
            frames += 1;
        }
        assert!(frames > 0, "media_av.mpg must decode video frames");

        let mut adec = AudioDecoder::open(std::io::Cursor::new(bytes.as_slice()))
            .unwrap()
            .expect("media_av.mpg must expose an MPEG audio track");
        let (rate, channels) = adec.info();
        assert!((8000..=192_000).contains(&rate));
        assert!((1..=8).contains(&channels));
        let mut total_samples = 0usize;
        while let Some(chunk) = adec.next_chunk().unwrap() {
            assert_eq!(chunk.sample_rate, rate);
            assert_eq!(chunk.channels, channels);
            total_samples += chunk.samples.len();
        }
        assert!(total_samples > 0, "media_av.mpg must yield audio samples");
    }
    #[test]
    fn incremental_packed_alpha_matches_full_bt601_decode_and_unpack() {
        let bytes = include_bytes!("../tests/fixtures/red_blue.mpg");
        let mut expected = Vec::new();
        decode_video(std::io::Cursor::new(bytes.as_slice()), || false, |mut f| {
            assert!(f.height >= 2 && f.height % 2 == 0);
            let pixels = f.width as usize * f.height as usize;
            let half = pixels / 2;
            for at in 0..half {
                f.rgba[at * 4 + 3] = f.rgba[(half + at) * 4 + 1];
            }
            f.rgba.truncate(half * 4);
            f.height /= 2;
            expected.push(f);
            Ok(true)
        })
        .unwrap();
        assert!(!expected.is_empty());

        let mut dec =
            FrameDecoder::open_with_packed_alpha(std::io::Cursor::new(bytes.as_slice()), true)
                .unwrap();
        // Container metadata retains full source dimensions; display_size halves height.
        let meta = dec.metadata().expect("MPEG fixture sequence header");
        assert_eq!(meta.size, [expected[0].width, expected[0].height * 2]);
        let mut actual = Vec::new();
        while let Some(frame) = dec.next_frame().unwrap() {
            actual.push(frame);
        }
        assert_eq!(actual, expected);

        // Odd cropped height must fail cleanly for packed_alpha.
        let frame = na_mpeg2_decoder::Frame::new(16, 16, na_mpeg2_decoder::PixelFormat::Yuv420p);
        assert!(video_frame_packed_alpha(&frame, Some((10, 9)), 0, 40.).is_err());
    }
}
}
#[cfg(feature = "mpeg")]
pub use imp::*;

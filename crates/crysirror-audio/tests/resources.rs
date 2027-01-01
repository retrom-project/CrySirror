// Copyright (c) 2026 CrySirror contributors.
// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. A copy is available at https://mozilla.org/MPL/2.0/.
//! Resource ownership and sample oracles without any native VM or device.
use crysirror_audio::{channels::ChannelAudio, resources::AudioResources};
use crysirror_core::{
    path::{Mount, VfsPath},
    service::{
        AudioAsset, AudioParameters, AudioPreparePhase, AudioRequest, AudioResourceHandle,
        ClientStorage,
    },
};
use crysirror_tasks::TaskPool;
use std::{
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};
fn wave() -> Vec<u8> {
    let size = 2000u32;
    let mut b = b"RIFF".to_vec();
    b.extend((36 + size).to_le_bytes());
    b.extend(b"WAVEfmt ");
    b.extend(16u32.to_le_bytes());
    b.extend(1u16.to_le_bytes());
    b.extend(1u16.to_le_bytes());
    b.extend(48000u32.to_le_bytes());
    b.extend(96000u32.to_le_bytes());
    b.extend(2u16.to_le_bytes());
    b.extend(16u16.to_le_bytes());
    b.extend(b"data");
    b.extend(size.to_le_bytes());
    for i in 0..1000i16 {
        b.extend((i * 20).to_le_bytes());
    }
    b
}
#[derive(Default)]
struct Storage {
    data: Mutex<Vec<u8>>,
    calls: Mutex<Vec<thread::ThreadId>>,
}
impl Storage {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            data: Mutex::new(wave()),
            ..Default::default()
        })
    }
}
impl ClientStorage for Storage {
    fn read(&self, _: &VfsPath) -> crysirror_core::Result<Vec<u8>> {
        self.calls.lock().unwrap().push(thread::current().id());
        Ok(self.data.lock().unwrap().clone())
    }
    fn write_atomic(&self, _: &VfsPath, _: &[u8]) -> crysirror_core::Result<()> {
        Err(crysirror_core::Error::ReadOnly)
    }
    fn remove(&self, _: &VfsPath) -> crysirror_core::Result<()> {
        Err(crysirror_core::Error::ReadOnly)
    }
    fn list(&self, _: Mount, _: &str) -> crysirror_core::Result<Vec<String>> {
        Ok(vec![])
    }
}
fn asset(limit: Option<u64>) -> AudioAsset {
    AudioAsset {
        path: VfsPath::new(Mount::Asset, "tone.wav").unwrap(),
        frame_limit: limit,
    }
}
fn ready(bank: &mut AudioResources, client: u32, t: u64) -> AudioResourceHandle {
    let end = Instant::now() + Duration::from_secs(5);
    loop {
        let s = bank.preparation(client, t).unwrap();
        if s.phase != AudioPreparePhase::Pending {
            assert_eq!(s.phase, AudioPreparePhase::Ready, "{:?}", s.error);
            return s.resource.unwrap();
        }
        assert!(Instant::now() < end);
        thread::sleep(Duration::from_millis(1));
    }
}
fn prepare(bank: &mut AudioResources, storage: Arc<Storage>) -> AudioResourceHandle {
    let t = bank
        .begin(1, asset(Some(61)), true, storage, None, false)
        .unwrap();
    let h = ready(bank, 1, t);
    bank.release_preparation(1, t).unwrap();
    h
}
#[test]
fn immutable_snapshot_independent_cursors_scopes_and_last_lease_charge() {
    let storage = Storage::new();
    let mut bank = AudioResources::default();
    let h = prepare(&mut bank, storage.clone());
    let resource = bank.capture(1, h).unwrap();
    assert_eq!(resource.info().source_frames, Some(61));
    assert_eq!(resource.info().encoded_bytes, wave().len() as u64);
    *storage.data.lock().unwrap() = b"deleted or replaced".to_vec();
    let mut a = resource.open().unwrap();
    let mut b = resource.open().unwrap();
    let mut out = [[0.; 2]; 2];
    a.seek(7).unwrap();
    assert_eq!(a.read(&mut out).unwrap(), 2);
    assert!((out[0][0] - 140. / 32768.).abs() < 1e-6);
    b.read(&mut out).unwrap();
    assert_eq!(out[0][0], 0.);
    assert!((out[1][0] - 20. / 32768.).abs() < 1e-6);
    assert_eq!(storage.calls.lock().unwrap().len(), 1);
    assert!(bank.capture(2, h).is_err());
    assert!(bank.release(2, h).is_err());
    bank.release(1, h).unwrap();
    assert!(bank.capture(1, h).is_err());
    assert!(bank.resident_bytes() > 0);
    bank.clear();
    assert!(bank.resident_bytes() > 0);
    drop(resource);
    drop(a);
    assert!(bank.resident_bytes() > 0);
    drop(b);
    assert_eq!(bank.resident_bytes(), 0);
}
#[test]
fn first_ready_observation_always_includes_the_published_handle_and_metadata() {
    let pool = TaskPool::new("resource-publish", 1, 8).unwrap();
    let storage = Storage::new();
    let mut bank = AudioResources::default();
    let end = Instant::now() + Duration::from_secs(10);
    // Poll short jobs without sleeping to exercise completion during observation.
    for frames in 1..=256 {
        let ticket = bank
            .begin(
                1,
                asset(Some(frames)),
                true,
                storage.clone(),
                Some(pool.clone()),
                true,
            )
            .unwrap();
        let receipt = loop {
            let s = bank.preparation(1, ticket).unwrap();
            if s.phase != AudioPreparePhase::Pending {
                break s;
            }
            assert!(s.resource.is_none() && s.info.is_none());
            assert!(Instant::now() < end);
            std::hint::spin_loop();
        };
        assert_eq!(receipt.phase, AudioPreparePhase::Ready, "{receipt:?}");
        let handle = receipt.resource.expect("ready before resource publication");
        let info = bank.capture(1, handle).unwrap().info();
        assert_eq!(info.source_frames, Some(frames));
        assert_eq!(receipt.info, Some(info));
        let again = bank.preparation(1, ticket).unwrap();
        assert_eq!((again.resource, again.info), (Some(handle), Some(info)));
        bank.release_preparation(1, ticket).unwrap();
        bank.release(1, handle).unwrap();
    }
    assert_eq!(bank.resource_count(), 0);
}
#[test]
fn worker_reads_and_canceling_an_unobserved_ready_result_do_not_publish() {
    let pool = TaskPool::new("resource-test", 1, 8).unwrap();
    let storage = Storage::new();
    let mut bank = AudioResources::default();
    let (start_tx, start_rx) = std::sync::mpsc::channel();
    let initial_blocker = pool
        .spawn(move |_| {
            start_rx.recv_timeout(Duration::from_secs(5))?;
            Ok(())
        })
        .unwrap();
    let t = bank
        .begin(
            1,
            asset(None),
            true,
            storage.clone(),
            Some(pool.clone()),
            true,
        )
        .unwrap();
    assert_eq!(
        bank.preparation(1, t).unwrap().phase,
        AudioPreparePhase::Pending
    );
    start_tx.send(()).unwrap();
    initial_blocker.wait().unwrap();
    // A FIFO sentinel completes after preparation, without a publication poll.
    pool.spawn(|_| Ok(())).unwrap().wait().unwrap();
    assert_eq!(bank.resource_count(), 0);
    assert!(bank.resident_bytes() > 0);
    assert!(bank.preparation(2, t).is_err());
    assert!(
        storage
            .calls
            .lock()
            .unwrap()
            .iter()
            .all(|id| *id != thread::current().id())
    );
    bank.release_preparation(1, t).unwrap();
    assert_eq!(bank.resource_count(), 0);
    assert_eq!(bank.resident_bytes(), 0);
    assert!(bank.preparation(1, t).is_err());
    let (tx, rx) = std::sync::mpsc::channel();
    let blocker = pool
        .spawn(move |_| {
            rx.recv_timeout(Duration::from_secs(5))?;
            Ok(())
        })
        .unwrap();
    let t = bank
        .begin(
            1,
            asset(None),
            true,
            storage.clone(),
            Some(pool.clone()),
            true,
        )
        .unwrap();
    bank.release_preparation(1, t).unwrap();
    tx.send(()).unwrap();
    blocker.wait().unwrap();
    pool.spawn(|_| Ok(())).unwrap().wait().unwrap();
    assert_eq!(storage.calls.lock().unwrap().len(), 1);
    assert_eq!(bank.resident_bytes(), 0);
}
#[test]
fn bounded_handles_failed_probe_cleanup_and_clear_prevent_stale_reuse() {
    let storage = Storage::new();
    let mut bank = AudioResources::default();
    // A reservation counts against the same quota as a published handle.
    let old = prepare(&mut bank, storage.clone());
    for _ in 1..255 {
        prepare(&mut bank, storage.clone());
    }
    let reserve = |bank: &mut AudioResources, client| {
        bank.begin(client, asset(None), false, storage.clone(), None, false)
    };
    let last = reserve(&mut bank, 1).unwrap();
    assert!(reserve(&mut bank, 1).is_err());
    bank.release_preparation(1, last).unwrap();
    prepare(&mut bank, storage.clone());
    assert!(reserve(&mut bank, 1).is_err());
    for client in 2..=4 {
        for _ in 0..256 {
            let ticket = reserve(&mut bank, client).unwrap();
            ready(&mut bank, client, ticket);
            bank.release_preparation(client, ticket).unwrap();
        }
    }
    assert_eq!(bank.resource_count(), 1024);
    assert!(reserve(&mut bank, 5).is_err());
    bank.release(1, old).unwrap();
    let new = prepare(&mut bank, storage.clone());
    assert_ne!(old.id, new.id);
    bank.clear();
    assert!(bank.capture(1, new).is_err());
    assert_eq!(bank.resident_bytes(), 0);
    *storage.data.lock().unwrap() = b"broken".to_vec();
    let pool = TaskPool::new("resource-failure", 1, 8).unwrap();
    let t = bank
        .begin(1, asset(None), false, storage, Some(pool), true)
        .unwrap();
    let end = Instant::now() + Duration::from_secs(5);
    loop {
        let s = bank.preparation(1, t).unwrap();
        if s.phase != AudioPreparePhase::Pending {
            assert_eq!(s.phase, AudioPreparePhase::Failed);
            assert!(s.error.is_some());
            break;
        }
        assert!(Instant::now() < end);
        thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(bank.resource_count(), 0);
    assert_eq!(bank.resident_bytes(), 0);
    bank.release_preparation(1, t).unwrap();
}
#[test]
fn native_channel_admission_captures_resource_before_release_and_replays_original_samples() {
    let storage = Storage::new();
    let mut audio = ChannelAudio::default();
    let h = prepare(&mut audio.resources, storage.clone());
    let pool = TaskPool::new("resource-play", 1, 16).unwrap();
    audio.configure_preparation(pool, true);
    let t = audio
        .begin_preparation(
            1,
            AudioRequest::PlayResource {
                channel: 3,
                resource: h,
                parameters: AudioParameters {
                    start_frame: Some(7),
                    paused: true,
                    clamp_range: true,
                    ..Default::default()
                },
            },
            storage.clone(),
        )
        .unwrap();
    audio.resources.release(1, h).unwrap();
    *storage.data.lock().unwrap() = vec![];
    let end = Instant::now() + Duration::from_secs(5);
    loop {
        let s = audio.preparation(1, t).unwrap();
        if s.phase != AudioPreparePhase::Pending {
            assert_eq!(s.phase, AudioPreparePhase::Ready, "{:?}", s.error);
            break;
        }
        assert!(Instant::now() < end);
        thread::sleep(Duration::from_millis(1));
    }
    audio.release_preparation(1, t).unwrap();
    assert_eq!(
        audio.playback_info(1, 3).unwrap().unwrap().position_frames,
        7
    );
    audio
        .submit(
            1,
            AudioRequest::Resume {
                channel: 3,
                delay_ms: 0.,
                fade_ms: 0.,
            },
        )
        .unwrap();
    audio.render(1).unwrap();
    let out = audio.take_output();
    assert!((out[0][0] - 140. / 32768.).abs() < 1e-6);
    assert_eq!(storage.calls.lock().unwrap().len(), 1);
    audio.reset();
    let end = Instant::now() + Duration::from_secs(5);
    while audio.resources.resident_bytes() > 0 {
        assert!(Instant::now() < end);
        thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn compressed_resources_reopen_independent_decoders_after_worker_metadata_scan() {
    for bytes in [
        include_bytes!("fixtures/tone.ogg").as_slice(),
        include_bytes!("fixtures/tone.mp3").as_slice(),
        include_bytes!("fixtures/tone.flac").as_slice(),
    ] {
        let storage = Storage::new();
        *storage.data.lock().unwrap() = bytes.to_vec();
        let mut bank = AudioResources::default();
        let t = bank
            .begin(1, asset(None), true, storage.clone(), None, false)
            .unwrap();
        let h = ready(&mut bank, 1, t);
        bank.release_preparation(1, t).unwrap();
        let sound = bank.capture(1, h).unwrap();
        assert!(sound.info().source_frames.unwrap() > 0);
        let mut a = sound.open().unwrap();
        let mut b = sound.open().unwrap();
        assert_eq!(a.frame_count(), sound.info().source_frames);
        let mut first = [[0.; 2]; 32];
        let mut second = [[0.; 2]; 32];
        assert_eq!(a.read(&mut first).unwrap(), 32);
        assert_eq!(b.read(&mut second).unwrap(), 32);
        assert_eq!(first, second);
        assert_eq!(storage.calls.lock().unwrap().len(), 1);
    }
}

#[test]
fn transformed_resource_bakes_pcm_on_worker_and_retains_scoped_immutable_audio() {
    use crysirror_core::service::AudioResourceTransform::SiglusJitan;
    let storage = Storage::new();
    let pcm = (0..8000usize)
        .map(|i| (((i * 7919 + 12345) % 60001) as i32 - 30000) as i16)
        .flat_map(i16::to_le_bytes)
        .collect::<Vec<_>>();
    *storage.data.lock().unwrap() = crysirror_resource::WaveSpec {
        sample_rate: 8000,
        ..Default::default()
    }
    .encode(&pcm)
    .unwrap();
    let pool = TaskPool::new("transform-resource", 1, 8).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let blocker = pool
        .spawn(move |_| {
            rx.recv_timeout(Duration::from_secs(5))?;
            Ok(())
        })
        .unwrap();
    let mut bank = AudioResources::default();
    let t = bank
        .begin_transformed(
            1,
            asset(None),
            false,
            Some(SiglusJitan { percent: 200 }),
            storage.clone(),
            Some(pool.clone()),
            true,
        )
        .unwrap();
    assert_eq!(
        bank.preparation(1, t).unwrap().phase,
        AudioPreparePhase::Pending
    );
    assert_eq!(bank.resource_count(), 0);
    tx.send(()).unwrap();
    blocker.wait().unwrap();
    let h = ready(&mut bank, 1, t);
    bank.release_preparation(1, t).unwrap();
    assert!(bank.capture(2, h).is_err());
    let sound = bank.capture(1, h).unwrap();
    assert_eq!(sound.info().source_frames, Some(4130));
    assert_eq!(sound.info().source_rate, 8000);
    assert_eq!(sound.info().encoded_bytes, 46 + 4130 * 2);
    *storage.data.lock().unwrap() = vec![];
    let mut a = sound.open().unwrap();
    let mut b = sound.open().unwrap();
    let mut out = vec![[0.; 2]; 4130];
    assert_eq!(a.read(&mut out).unwrap(), 4130);
    let hash = out
        .iter()
        .flat_map(|s| ((s[0] * 32768.) as i16).to_le_bytes())
        .fold(0xcbf29ce484222325u64, |h, b| {
            (h ^ u64::from(b)).wrapping_mul(0x100000001b3)
        });
    assert_eq!(hash, 0x7422c527b9b4de3d);
    let mut first = [[0.; 2]; 1];
    b.read(&mut first).unwrap();
    assert_eq!(first[0], out[0]);
    assert!(out.iter().all(|s| s[0] == s[1]));
    assert!(
        storage
            .calls
            .lock()
            .unwrap()
            .iter()
            .all(|id| *id != thread::current().id())
    );
    bank.release(1, h).unwrap();
    bank.clear();
    assert!(bank.resident_bytes() > 0);
    drop(a);
    drop(b);
    drop(sound);
    assert_eq!(bank.resident_bytes(), 0);
}

#[test]
fn transform_identity_input_limit_and_canceled_worker_keep_resource_boundaries() {
    use crysirror_core::service::AudioResourceTransform::SiglusJitan;
    let storage = Storage::new();
    let mut bank = AudioResources::default();
    assert!(
        bank.begin_transformed(
            1,
            asset(None),
            true,
            Some(SiglusJitan { percent: 99 }),
            storage.clone(),
            None,
            false
        )
        .is_err()
    );
    assert_eq!(bank.resident_bytes(), 0);
    let t = bank
        .begin_transformed(
            1,
            asset(Some(61)),
            true,
            Some(SiglusJitan { percent: 100 }),
            storage.clone(),
            None,
            false,
        )
        .unwrap();
    let h = ready(&mut bank, 1, t);
    bank.release_preparation(1, t).unwrap();
    let original = bank.capture(1, h).unwrap();
    assert_eq!(original.info().encoded_bytes, wave().len() as u64);
    let mut first = [[0.; 2]; 2];
    original.open().unwrap().read(&mut first).unwrap();
    assert!((first[1][0] - 20. / 32768.).abs() < 1e-6);
    let t = bank
        .begin_transformed(
            1,
            asset(Some(61)),
            false,
            Some(SiglusJitan { percent: 200 }),
            storage.clone(),
            None,
            false,
        )
        .unwrap();
    let h2 = ready(&mut bank, 1, t);
    bank.release_preparation(1, t).unwrap();
    let transformed = bank.capture(1, h2).unwrap();
    assert_eq!(transformed.info().source_frames, Some(61));
    let mut out = [[1.; 2]; 62];
    assert_eq!(transformed.open().unwrap().read(&mut out).unwrap(), 61);
    assert!(out[..61].iter().flatten().all(|s| *s == 0.));
    drop(original);
    drop(transformed);
    bank.clear();
    assert_eq!(bank.resident_bytes(), 0);
    let pool = TaskPool::new("cancel-transform", 1, 8).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let blocker = pool
        .spawn(move |_| {
            rx.recv_timeout(Duration::from_secs(5))?;
            Ok(())
        })
        .unwrap();
    let count = storage.calls.lock().unwrap().len();
    let t = bank
        .begin_transformed(
            1,
            asset(None),
            false,
            Some(SiglusJitan { percent: 200 }),
            storage.clone(),
            Some(pool.clone()),
            true,
        )
        .unwrap();
    bank.release_preparation(1, t).unwrap();
    tx.send(()).unwrap();
    blocker.wait().unwrap();
    pool.spawn(|_| Ok(())).unwrap().wait().unwrap();
    assert_eq!(storage.calls.lock().unwrap().len(), count);
    assert_eq!(bank.resident_bytes(), 0);
    assert_eq!(bank.resource_count(), 0);
}

#[test]
fn large_untransformed_audio_streams_without_full_snapshot_read() {
    use crysirror_core::service::{AssetReader, AudioSampleRequest, AudioSampleState};
    use std::sync::atomic::{AtomicU64, Ordering};

    // Build a 320 KiB WAV (> 256 KiB streaming threshold): 160,000 mono i16 samples.
    let num_samples = 160_000u32;
    let data_bytes = num_samples * 2;
    let mut wav = b"RIFF".to_vec();
    wav.extend((36 + data_bytes).to_le_bytes());
    wav.extend(b"WAVEfmt ");
    wav.extend(16u32.to_le_bytes());
    wav.extend(1u16.to_le_bytes());
    wav.extend(1u16.to_le_bytes());
    wav.extend(48000u32.to_le_bytes());
    wav.extend(96000u32.to_le_bytes());
    wav.extend(2u16.to_le_bytes());
    wav.extend(16u16.to_le_bytes());
    wav.extend(b"data");
    wav.extend(data_bytes.to_le_bytes());
    for i in 0..num_samples {
        let s = ((i % 200) as i16) * 100;
        wav.extend(s.to_le_bytes());
    }
    let total_len = wav.len() as u64;

    struct CountingAsset {
        bytes: Arc<[u8]>,
        read_bytes: Arc<AtomicU64>,
    }
    impl AssetReader for CountingAsset {
        fn len(&self) -> crysirror_core::Result<u64> {
            Ok(self.bytes.len() as u64)
        }
        fn backing_extent(&self) -> Option<(u32, u64, u64)> {
            Some((42, 4096, self.bytes.len() as u64))
        }
        fn read_at(&self, offset: u64, output: &mut [u8]) -> crysirror_core::Result<usize> {
            let start = usize::try_from(offset).unwrap_or(self.bytes.len());
            if start >= self.bytes.len() {
                return Ok(0);
            }
            let n = output.len().min(self.bytes.len() - start);
            output[..n].copy_from_slice(&self.bytes[start..start + n]);
            self.read_bytes.fetch_add(n as u64, Ordering::Relaxed);
            Ok(n)
        }
    }
    struct StreamingStorage {
        bytes: Arc<[u8]>,
        read_bytes: Arc<AtomicU64>,
    }
    impl ClientStorage for StreamingStorage {
        fn read(&self, _: &VfsPath) -> crysirror_core::Result<Vec<u8>> {
            panic!("large audio preparation must use open_asset streaming, not full read()");
        }
        fn open_asset(&self, _: &VfsPath) -> crysirror_core::Result<Arc<dyn AssetReader>> {
            Ok(Arc::new(CountingAsset {
                bytes: self.bytes.clone(),
                read_bytes: self.read_bytes.clone(),
            }))
        }
        fn write_atomic(&self, _: &VfsPath, _: &[u8]) -> crysirror_core::Result<()> {
            Err(crysirror_core::Error::ReadOnly)
        }
        fn remove(&self, _: &VfsPath) -> crysirror_core::Result<()> {
            Err(crysirror_core::Error::ReadOnly)
        }
        fn list(&self, _: Mount, _: &str) -> crysirror_core::Result<Vec<String>> {
            Ok(vec![])
        }
    }

    let read_bytes = Arc::new(AtomicU64::new(0));
    let storage = Arc::new(StreamingStorage {
        bytes: Arc::from(wav),
        read_bytes: read_bytes.clone(),
    });
    let mut bank = AudioResources::default();
    let t = bank
        .begin(1, asset(None), false, storage, None, false)
        .unwrap();
    let h = ready(&mut bank, 1, t);
    bank.release_preparation(1, t).unwrap();

    // Preparation must read only header bytes, NOT the 320 KiB payload.
    let bytes_after_prepare = read_bytes.load(Ordering::Relaxed);
    assert!(
        bytes_after_prepare < 32 * 1024,
        "large audio preparation read {bytes_after_prepare} bytes of {total_len}-byte track"
    );

    let resource = bank.capture(1, h).unwrap();
    assert_eq!(resource.info().encoded_bytes, total_len);
    assert_eq!(resource.info().source_frames, Some(u64::from(num_samples)));
    assert_eq!(resource.backing_extent(), Some((42, 4096, total_len)));
    assert!(bank.resident_bytes() > 0);

    // Independent cursors seek and read exact samples cleanly, exposing
    // streaming prefetch spans via TrackedBackingSource + Instance.
    let mut a = resource.open().unwrap();
    let mut b = resource.open().unwrap();
    assert!(
        a.read_backing_prefetch_span(None)
            .is_some_and(|(id, off, len)| id == 42 && off >= 4096 && len > 0)
    );
    assert_eq!(
        a.read_backing_prefetch_span(Some((0, u64::from(num_samples)))),
        Some((42, 4096, 256 * 1024))
    );
    a.seek(1000).unwrap();
    let mut out_a = [[0.0f32; 2]; 2];
    let mut out_b = [[0.0f32; 2]; 2];
    assert_eq!(a.read(&mut out_a).unwrap(), 2);
    assert_eq!(b.read(&mut out_b).unwrap(), 2);
    assert!((out_a[0][0] - 0.0).abs() < 1e-6);
    assert!((out_a[1][0] - 100.0 / 32768.0).abs() < 1e-6);
    assert!((out_b[0][0] - 0.0).abs() < 1e-6);
    assert!((out_b[1][0] - 100.0 / 32768.0).abs() < 1e-6);

    // begin_samples also streams the requested slice without reading the full file.
    let pool = TaskPool::new("stream-samples", 1, 4).unwrap();
    let mut query = bank
        .begin_samples(
            1,
            h,
            AudioSampleRequest {
                start_frame: 50_000,
                max_bytes: 8,
            },
            &pool,
        )
        .unwrap();
    let receipt = loop {
        match query.poll().unwrap() {
            AudioSampleState::Pending => thread::sleep(Duration::from_millis(1)),
            AudioSampleState::Ready(r) => break r,
        }
    };
    assert_eq!(receipt.frames, 4);
    assert_eq!(
        i16::from_le_bytes([receipt.bytes[0], receipt.bytes[1]]),
        0
    );
    assert_eq!(
        i16::from_le_bytes([receipt.bytes[2], receipt.bytes[3]]),
        100
    );
    drop(receipt);
    drop(query);

    bank.release(1, h).unwrap();
    drop(a);
    drop(b);
    drop(resource);
    assert_eq!(bank.resident_bytes(), 0);
}

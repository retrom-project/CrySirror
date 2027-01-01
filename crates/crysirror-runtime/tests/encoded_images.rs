//! Shared archive-member byte decoding and exact integer transitions, without
//! any native VM, window, audio device or proprietary data.
use crysirror_core::{
    image_processing::{ImageInput, ImageJob, ImageProcessState, ImageResource},
    service::HostServices,
    state::ClientId,
};
use crysirror_image::{
    effects::ImageEffect,
    fixed_mix::{FixedMixAlpha, FixedMixRounding, FixedMixSpec},
    transition::ImageTransition,
    ImageSurface,
};
use crysirror_runtime::Runtime;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
fn finish(mut job: ImageJob) -> Result<Arc<dyn ImageResource>, String> {
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        match job.poll().unwrap() {
            ImageProcessState::Ready(image) => return Ok(image),
            ImageProcessState::Failed(error) => return Err(error),
            ImageProcessState::Pending => {
                assert!(Instant::now() < until);
                std::thread::yield_now();
            }
        }
    }
}
#[test]
fn encoded_bytes_use_shared_decoder_then_exact_pair_worker() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("assets")).unwrap();
    let file = dir.path().join("project.json");
    std::fs::write(&file,br#"{"schema":2,"name":"encoded","content_revision":"1","canvas":[8,8],"assets":"assets","clients":[{"name":"one","adapter":"crysirror-script-v1","game":"authored"}]}"#).unwrap();
    let mut runtime = Runtime::load(&file, &dir.path().join("state")).unwrap();
    let images = runtime.host.image_metadata(ClientId(1)).unwrap();
    let png = crysirror_image::encode_png(&ImageSurface {
        width: 2, height: 1, rgba: vec![20, 30, 40, 255, 50, 60, 70, 0],
    }).unwrap();
    std::fs::write(dir.path().join("assets/metadata.png"), &png).unwrap();
    assert!(!images.prepare_metadata("metadata.png").unwrap());
    let until = Instant::now() + Duration::from_secs(5);
    while !images.prepare_metadata("metadata.png").unwrap() {
        assert!(Instant::now() < until);
        std::thread::yield_now();
    }
    assert_eq!(images.size("metadata.png").unwrap(), [2, 1]);
    assert!(!images.opaque("metadata.png").unwrap());
    assert_eq!(images.fingerprint("metadata.png").unwrap(), *blake3::hash(&png).as_bytes());
    assert!(images.prepare_metadata("metadata.png").unwrap());
    let bytes: Arc<[u8]> =
        crysirror_image::encode_png(&ImageSurface::filled(1, 1, [255, 1, 100, 0]).unwrap())
            .unwrap()
            .into();
    let left = finish(
        images
            .begin_process(
                ImageInput::Encoded {
                    name: "archive/member.png".into(),
                    bytes: bytes.clone(),
                    size: [1, 1],
                },
                b"[]".as_slice().into(),
            )
            .unwrap(),
    )
    .unwrap();
    assert_eq!(left.rgba().as_ref(), [255, 1, 100, 0]);
    let changed = finish(
        images
            .begin_process(
                ImageInput::Encoded {
                    name: "member.png".into(),
                    bytes: bytes.clone(),
                    size: [2, 1],
                },
                b"[]".as_slice().into(),
            )
            .unwrap(),
    );
    assert!(changed.unwrap_err().contains("dimensions"));
    assert!(images
        .begin_process(
            ImageInput::Encoded {
                name: "../escape.png".into(),
                bytes,
                size: [1, 1]
            },
            b"[]".as_slice().into()
        )
        .is_err());
    let right = finish(
        images
            .begin_process(
                ImageInput::Solid {
                    size: [1, 1],
                    color: [1, 255, 100, 0],
                },
                b"[]".as_slice().into(),
            )
            .unwrap(),
    )
    .unwrap();
    let effect = ImageEffect::Transition {
        spec: ImageTransition {
            progress: 0.5,
            softness: 0.,
            blur: 0.,
            fixed_weighted: Some(FixedMixSpec {
                left_weight: 128,
                right_weight: 128,
                fractional_bits: 8,
                rounding: FixedMixRounding::SumThenShift,
                alpha: FixedMixAlpha::Opaque,
            }),
            rule_table: None,
        },
    };
    let mixed = finish(
        images
            .begin_process(
                ImageInput::Transition {
                    from: left.clone(),
                    to: right,
                    mask: None,
                },
                serde_json::to_vec(&[effect]).unwrap().into(),
            )
            .unwrap(),
    )
    .unwrap();
    assert_eq!(mixed.rgba().as_ref(), [128, 128, 100, 255]);
    assert_eq!(left.rgba().as_ref(), [255, 1, 100, 0]);
}

#[test]
fn image_metadata_size_probes_header_without_full_file_read_or_decode() {
    use crysirror_core::{
        path::{Mount, VfsPath},
        service::{AssetReader, ClientStorage},
    };
    use crysirror_runtime::{AdapterRegistry, Project};
    use std::{
        collections::BTreeMap,
        sync::atomic::{AtomicU64, Ordering},
    };

    // Build a > 20 KiB PNG with pseudo-random pixels so deflate payload is large.
    let (w, h) = (160u32, 120u32);
    let mut rgba = Vec::with_capacity((w * h * 4) as usize);
    let mut seed = 0x9E37_79B9u32;
    for _ in 0..(w * h * 4) {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        rgba.push((seed >> 24) as u8);
    }
    let png = crysirror_image::encode_png(&ImageSurface {
        width: w,
        height: h,
        rgba,
    })
    .unwrap();
    assert!(png.len() > 20_000, "test PNG should be > 20 KiB");

    // Build a magic-less uncompressed 32-bit TGA (64x32, > 8 KiB).
    let mut tga = vec![0u8; 18 + 64 * 32 * 4];
    tga[2] = 2;
    tga[12..14].copy_from_slice(&64u16.to_le_bytes());
    tga[14..16].copy_from_slice(&32u16.to_le_bytes());
    tga[16] = 32;

    struct CountingAsset {
        bytes: Arc<[u8]>,
        read_bytes: Arc<AtomicU64>,
    }
    impl AssetReader for CountingAsset {
        fn len(&self) -> crysirror_core::Result<u64> {
            Ok(self.bytes.len() as u64)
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
    struct CountingStorage {
        png: Arc<[u8]>,
        tga: Arc<[u8]>,
        read_bytes: Arc<AtomicU64>,
        full_reads: Arc<AtomicU64>,
    }
    impl ClientStorage for CountingStorage {
        fn read(&self, path: &VfsPath) -> crysirror_core::Result<Vec<u8>> {
            self.full_reads.fetch_add(1, Ordering::Relaxed);
            match path.relative() {
                "large.png" => Ok(self.png.to_vec()),
                "pic.tga" => Ok(self.tga.to_vec()),
                _ => Err(crysirror_core::Error::NotFound),
            }
        }
        fn open_asset(&self, path: &VfsPath) -> crysirror_core::Result<Arc<dyn AssetReader>> {
            let bytes = match path.relative() {
                "large.png" => self.png.clone(),
                "pic.tga" => self.tga.clone(),
                _ => return Err(crysirror_core::Error::NotFound),
            };
            Ok(Arc::new(CountingAsset {
                bytes,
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
    let full_reads = Arc::new(AtomicU64::new(0));
    let storage: Arc<dyn ClientStorage> = Arc::new(CountingStorage {
        png: Arc::from(png.as_slice()),
        tga: Arc::from(tga.as_slice()),
        read_bytes: read_bytes.clone(),
        full_reads: full_reads.clone(),
    });
    let project: Project = serde_json::from_str(
        r#"{"schema":2,"name":"header-size","content_revision":"1","canvas":[8,8],"assets":"assets","clients":[{"name":"one","adapter":"crysirror-script-v1","game":"authored"}]}"#,
    )
    .unwrap();
    let mut runtime = Runtime::with_storage(
        project,
        storage.clone(),
        BTreeMap::from([(ClientId(1), storage)]),
        AdapterRegistry::default(),
    )
    .unwrap();
    let images = runtime.host.image_metadata(ClientId(1)).unwrap();

    // PNG header-only probe: zero full read, <= 4096 bytes read.
    assert_eq!(images.size("large.png").unwrap(), [w, h]);
    assert_eq!(full_reads.load(Ordering::Relaxed), 0);
    assert!(read_bytes.load(Ordering::Relaxed) <= 4096);

    // Second size() call hits header_sizes cache with 0 extra bytes read.
    let before = read_bytes.load(Ordering::Relaxed);
    assert_eq!(images.size("large.png").unwrap(), [w, h]);
    assert_eq!(read_bytes.load(Ordering::Relaxed), before);

    // Magic-less TGA header-only probe: zero full read, <= 4096 additional bytes read.
    assert_eq!(images.size("pic.tga").unwrap(), [64, 32]);
    assert_eq!(full_reads.load(Ordering::Relaxed), 0);
    assert!(read_bytes.load(Ordering::Relaxed) - before <= 4096);

    // Full-fact queries (fingerprint/opaque) still compute exact facts on demand.
    assert_eq!(
        images.fingerprint("large.png").unwrap(),
        *blake3::hash(&png).as_bytes()
    );
    assert_eq!(full_reads.load(Ordering::Relaxed), 1);
}

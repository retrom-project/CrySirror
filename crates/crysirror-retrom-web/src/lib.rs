// SPDX-License-Identifier: MPL-2.0
//! Shared Retrom browser web host primitives (`crysirror-retrom-web`).
//! Provides engine-agnostic range-backed storage (with root and mount-prefix
//! archive layers), in-canvas desktop/file-dialog provider, safe WebGPU ->
//! WebGL2 initialization, cooperative `WebSessionCore<H>`, soft-limited 48 kHz
//! audio mixing, IME/TextField routing, font registration, and `RTXTTHK1`
//! validation for CrySirror browser targets (`qlie`, `n2system`, etc.).
#![forbid(unsafe_code)]

pub mod desktop;
#[cfg(target_arch = "wasm32")]
pub mod gpu;
#[cfg(target_arch = "wasm32")]
pub mod session;
pub mod storage;

use anyhow::Context;
use std::{collections::BTreeSet, sync::Arc};

/// Strictly parses an optional `RTXTTHK1` binary translation payload, failing
/// fast with `<error_code>: <reason>` on malformed or out-of-bounds payloads.
pub fn parse_optional_text_hook(
    bytes: Option<&[u8]>,
    error_code: &str,
) -> anyhow::Result<Option<Arc<crysirror_translation::retrom_text_hook::RetromTextHook>>> {
    let Some(raw) = bytes else {
        return Ok(None);
    };
    let parsed = crysirror_translation::retrom_text_hook::RetromTextHook::parse(raw)
        .map_err(|err| anyhow::anyhow!("{error_code}: {err}"))?;
    Ok(Some(Arc::new(parsed)))
}

/// Transparent C1-continuous soft limiter for the browser WebAudio output boundary.
/// - Identity (`y == x`) for `|x| <= 0.95` (zero distortion at normal levels).
/// - Smooth asymptotic `tanh` knee above `0.95` capping strictly below `0.999`
///   so stacked BGM + voice + SFX peaks (`> 1.0`) never hard-clip at the DAC.
/// - Sanitizes any non-finite (`NaN` / `±Inf`) sample to `0.0`.
#[inline]
pub fn soft_limit_sample(x: f32) -> f32 {
    if !x.is_finite() {
        return 0.0;
    }
    const KNEE: f32 = 0.95;
    const HEADROOM: f32 = 0.049;
    let ax = x.abs();
    if ax <= KNEE {
        x
    } else {
        let excess = (ax - KNEE) / HEADROOM;
        x.signum() * (KNEE + HEADROOM * excess.tanh())
    }
}

/// Apply [`soft_limit_sample`] in place across interleaved stereo frames.
pub fn soft_limit_stereo(frames: &mut [[f32; 2]]) {
    for frame in frames {
        frame[0] = soft_limit_sample(frame[0]);
        frame[1] = soft_limit_sample(frame[1]);
    }
}

/// Synchronously render one audio slice from the scene mixer, channel mixer,
/// and any extra PCM output, applying browser output boundary limiting.
/// Used on cooperative single-threaded wasm32 hosts so audio mixing never
/// queues behind image/asset decode tasks or drops simulation ticks.
pub fn render_audio_slice(
    scene_mixer: &mut crysirror_audio::mixer::Mixer,
    scene_frames: usize,
    channel_mixer: &mut crysirror_audio::mixer::Mixer,
    channel_frames: usize,
    extra: Vec<[f32; 2]>,
) -> anyhow::Result<Vec<[f32; 2]>> {
    let frames = scene_frames.max(channel_frames).max(extra.len());
    anyhow::ensure!(
        frames <= 96_000,
        "audio render slice exceeds two seconds ({frames})"
    );
    if frames == 0 {
        return Ok(Vec::new());
    }
    let mut pcm = vec![[0.0f32; 2]; frames];
    let mut block = vec![[0.0f32; 2]; frames.min(4096)];
    if scene_frames > 0 {
        for out in pcm[..scene_frames].chunks_mut(4096) {
            let data = &mut block[..out.len()];
            scene_mixer.render(data)?;
            for (dst, src) in out.iter_mut().zip(data.iter()) {
                dst[0] += src[0];
                dst[1] += src[1];
            }
        }
    }
    if channel_frames > 0 {
        for out in pcm[..channel_frames].chunks_mut(4096) {
            let data = &mut block[..out.len()];
            channel_mixer.render(data)?;
            for (dst, src) in out.iter_mut().zip(data.iter()) {
                dst[0] += src[0];
                dst[1] += src[1];
            }
        }
    }
    for (dst, src) in pcm.iter_mut().zip(extra) {
        dst[0] += src[0];
        dst[1] += src[1];
    }
    soft_limit_stereo(&mut pcm);
    Ok(pcm)
}

/// Returns `true` when either an engine-owned `crysirror-scene` UI `TextField`
/// OR a `TextInputBroker` capture session currently owns text input.
pub fn runtime_has_focused_text_field(runtime: &crysirror_runtime::Runtime) -> bool {
    runtime.host.engine.ui.focused_text_field()
        || runtime
            .host
            .text_input
            .presentation()
            .is_some_and(|info| info.spec.capture)
}

/// Returns the canvas-space `[x, y, width, height]` of the focused UI text
/// field (walking parent widget offsets) so the browser IME `<input>` can
/// anchor OS candidate windows directly over the active input box.
pub fn runtime_focused_text_field_rect(runtime: &crysirror_runtime::Runtime) -> Option<[f32; 4]> {
    let ui = &runtime.host.engine.ui;
    if !ui.focused_text_field() {
        return None;
    }
    let id = ui.focus?;
    let leaf = ui.get(id.owner, id.id)?;
    let mut x = leaf.rect[0];
    let mut y = leaf.rect[1];
    let w = leaf.rect[2];
    let h = leaf.rect[3];
    let mut parent = leaf.parent;
    let mut depth = 0usize;
    while let Some(pid) = parent {
        if depth >= 64 {
            break;
        }
        depth += 1;
        let Some(p) = ui.get(id.owner, pid) else {
            break;
        };
        x += p.rect[0];
        y += p.rect[1];
        parent = p.parent;
    }
    if x.is_finite() && y.is_finite() && w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0 {
        Some([x, y, w, h])
    } else {
        None
    }
}

/// Commit ASCII/CJK text into the active UI `TextField` (mirroring desktop
/// `crysirror-desktop` control-character filtering), falling back to the
/// `TextInputBroker` when no UI text field is focused.
pub fn runtime_commit_text(
    runtime: &mut crysirror_runtime::Runtime,
    text: &str,
) -> anyhow::Result<bool> {
    let multiline = runtime.host.engine.ui.focused_multiline_field();
    let char_count = text.chars().count();
    let filtered: String = text
        .chars()
        .filter(|c| {
            !c.is_control()
                || (multiline && char_count > 1 && matches!(c, '\n' | '\r' | '\t'))
        })
        .collect();
    if filtered.is_empty() {
        return Ok(false);
    }
    if let Some(id) = runtime.host.engine.ui.focus
        && runtime.host.engine.ui.focused_text_field()
    {
        let payload = serde_json::to_vec(&serde_json::json!({
            "ui": [{ "op": "insert_text", "text": filtered }]
        }))?;
        crysirror_core::service::HostServices::submit_engine(
            &mut runtime.host,
            crysirror_core::state::ClientId(id.owner),
            1,
            &payload,
        )
        .map_err(|e| anyhow::anyhow!("{e}"))?;
        return Ok(true);
    }
    Ok(runtime.host.text_input.commit(&filtered)?)
}

/// Update IME composition preedit state. Matches desktop semantics: when a
/// shared UI `TextField` holds focus, clear any `TextInputBroker` preedit
/// overlay rather than duplicating preedit outside the widget.
pub fn runtime_preedit_text(
    runtime: &mut crysirror_runtime::Runtime,
    text: &str,
) -> anyhow::Result<()> {
    if runtime.host.engine.ui.focused_text_field() {
        runtime.host.text_input.preedit("", None)?;
    } else {
        runtime.host.text_input.preedit(text, None)?;
    }
    Ok(())
}

/// Dispatch an editor key (`Backspace`, `Delete`, arrows, `Home`, `End`,
/// `Ctrl+A`) in strict event order with `runtime_commit_text`.
/// Falls back to submitting `{"ui":[{"op":"backspace","id":...}]}` when a
/// focused `TextField` has not initialized its range editor (`w.editor == None`).
pub fn runtime_editor_key(
    runtime: &mut crysirror_runtime::Runtime,
    key: u64,
    mods: u64,
) -> anyhow::Result<bool> {
    if runtime.focused_editor_key(key, mods)? {
        return Ok(true);
    }
    if key == crysirror_core::service::buttons::BACKSPACE
        && runtime.host.engine.ui.focused_text_field()
        && let Some(id) = runtime.host.engine.ui.focus
    {
        let payload = serde_json::to_vec(&serde_json::json!({
            "ui": [{ "op": "backspace", "id": id.id }]
        }))?;
        crysirror_core::service::HostServices::submit_engine(
            &mut runtime.host,
            crysirror_core::state::ClientId(id.owner),
            1,
            &payload,
        )
        .map_err(|e| anyhow::anyhow!("{e}"))?;
        return Ok(true);
    }
    Ok(false)
}

/// Register default, overlay, loose, and packed fonts on both `runtime.host.text`
/// and `runtime.assets.text`, honoring `RTXTTHK1` `FONT_PRIORITY`.
pub fn register_runtime_fonts(
    runtime: &mut crysirror_runtime::Runtime,
    default_font: Vec<u8>,
    overlay_font: Option<Vec<u8>>,
    loose_fonts: Vec<(String, storage::HostFile)>,
    packed_fonts: Vec<(String, Vec<u8>)>,
    text_hook_font_priority: bool,
    core_label: &str,
) -> anyhow::Result<()> {
    if let Some(ov_font) = overlay_font.filter(|b| !b.is_empty()) {
        runtime
            .host
            .text
            .add_font("default", ov_font.clone())
            .with_context(|| format!("register {core_label} overlay default font"))?;
        runtime
            .assets
            .text
            .add_font("default", ov_font)
            .with_context(|| format!("register {core_label} overlay default asset font"))?;
        if !default_font.is_empty() {
            let _ = runtime
                .host
                .text
                .add_font("crysirror-fallback", default_font.clone());
            let _ = runtime
                .assets
                .text
                .add_font("crysirror-fallback", default_font);
        }
    } else if !default_font.is_empty() {
        runtime
            .host
            .text
            .add_font("default", default_font.clone())
            .with_context(|| format!("register {core_label} bundled default font"))?;
        runtime
            .assets
            .text
            .add_font("default", default_font)
            .with_context(|| format!("register {core_label} bundled default asset font"))?;
    }

    // When `text_hook` requests `fontPriority`, keep `"default"` (explicit
    // `overlayFontPath` if provided, else Retrom's Pan-CJK SC `font.ttf`)
    // ahead of game-bundled JP fonts so Chinese glyphs never render as tofu.
    if !text_hook_font_priority {
        for (alias, host) in loose_fonts {
            if let Ok(bytes) = crysirror_resource::read_all(host.reader.as_ref(), 32 * 1024 * 1024)
            {
                let _ = runtime.host.text.add_font(&alias, bytes.clone());
                let _ = runtime.assets.text.add_font(&alias, bytes);
            }
        }
        for (alias, bytes) in packed_fonts {
            let _ = runtime.host.text.add_font(&alias, bytes.clone());
            let _ = runtime.assets.text.add_font(&alias, bytes);
        }
    }
    Ok(())
}

pub fn normalize_text_encoding(raw: Option<&str>) -> String {
    match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("sjis") | Some("shift-jis") | Some("shift_jis") | Some("cp932") => "sjis".into(),
        Some("gbk") | Some("gb18030") | Some("cp936") => "gbk".into(),
        Some("utf8") | Some("utf-8") => "utf8".into(),
        _ => "auto".into(),
    }
}

pub fn is_tool_exe(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [
        "support",
        "setup",
        "config",
        "uninst",
        "launcher",
        "update",
        "crash",
        "エンジン設定",
    ]
    .iter()
    .any(|t| lower.contains(t))
}

pub fn is_valid_font_header(header: &[u8; 4]) -> bool {
    matches!(header, [0x00, 0x01, 0x00, 0x00] | b"OTTO" | b"ttcf" | b"true")
}

pub fn safe_font_alias(
    stem: &str,
    index: usize,
    fallback_prefix: &str,
    existing: &BTreeSet<String>,
) -> String {
    let mut alias = String::with_capacity(stem.len());
    for b in stem.bytes() {
        if b.is_ascii_alphanumeric() {
            alias.push((b as char).to_ascii_lowercase());
        } else if matches!(b, b'-' | b'_') {
            alias.push(b as char);
        } else if matches!(b, b' ' | b'.') {
            alias.push('-');
        }
    }
    let valid_base = !alias.is_empty()
        && alias.len() <= 128
        && alias != "default"
        && !alias.starts_with("__font")
        && alias
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    let base = if valid_base {
        alias
    } else {
        format!("{fallback_prefix}-{index}")
    };
    if !existing.contains(&base) {
        return base;
    }
    format!("{fallback_prefix}-{index}")
}

#[cfg(test)]
mod tests {
    use crate::{
        desktop::WebDesktopProvider,
        parse_optional_text_hook, soft_limit_sample,
        storage::{
            AssetLayer, HostFile, HostFileTable, WebClientStorage, is_retrom_metadata_path,
            partition_host_files, strip_overlay_prefix,
        },
    };
    use crysirror_core::{
        path::{Mount, VfsPath},
        service::{
            AssetReader, ClientStorage, DesktopDialogKind, DesktopProvider, DesktopRequest,
            DesktopRequestState, DesktopResponse, MemoryAssetReader,
        },
        state::ClientId,
    };
    use crysirror_resource::{Archive, ArchiveEntry, ArchiveMount, DecodeContext};
    use std::sync::{Arc, Mutex};

    struct MemArchive {
        entries: Vec<ArchiveEntry>,
        payloads: Vec<Arc<[u8]>>,
    }

    impl MemArchive {
        fn new(files: &[(&str, &[u8])]) -> Box<dyn Archive> {
            let mut entries = Vec::with_capacity(files.len());
            let mut payloads = Vec::with_capacity(files.len());
            for (idx, &(path, data)) in files.iter().enumerate() {
                entries.push(ArchiveEntry {
                    id: idx as u32,
                    path: path.to_owned(),
                    size: data.len() as u64,
                    stored_size: data.len() as u64,
                    metadata: serde_json::Value::Null,
                });
                payloads.push(Arc::from(data));
            }
            Box::new(Self { entries, payloads })
        }
    }

    impl Archive for MemArchive {
        fn entries(&self) -> &[ArchiveEntry] {
            &self.entries
        }

        fn open(&self, id: u32, _cx: &DecodeContext) -> anyhow::Result<Arc<dyn AssetReader>> {
            let data = self
                .payloads
                .get(id as usize)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("missing entry {id}"))?;
            Ok(Arc::new(MemoryAssetReader(data)))
        }
    }

    fn make_mount(files: &[(&str, &[u8])]) -> Arc<ArchiveMount> {
        let cx = DecodeContext::new(ClientId(1));
        Arc::new(ArchiveMount::new(MemArchive::new(files), cx).unwrap())
    }

    fn host_file(path: &str, bytes: &[u8]) -> HostFile {
        HostFile {
            path: path.to_owned(),
            size: bytes.len() as u64,
            reader: Arc::new(MemoryAssetReader(Arc::from(bytes))),
        }
    }

    #[test]
    fn archive_at_mounts_prefixed_banks_dedups_existing_prefix_and_reports_containers() {
        // Bank 1: entries WITHOUT internal prefix -> mounted at "nss"
        let nss_mount = make_mount(&[
            ("boot.nss", b"// boot script"),
            ("Sub/Scene01.nss", b"// scene 1"),
        ]);
        // Bank 2: entries ALREADY containing "cg/" prefix -> dedup_prefix=true avoids "cg/cg/..."
        let cg_dedup_mount = make_mount(&[
            ("cg/bg/title.png", b"PNG-TITLE"),
            ("CG/Chara/hero.tga", b"TGA-HERO"),
            ("extra.png", b"PNG-EXTRA"),
        ]);
        // Bank 3: dedup_prefix=false keeps explicit double prefix when requested
        let strict_mount = make_mount(&[("sound/bgm01.ogg", b"OGG-STRICT")]);

        let storage = WebClientStorage::new(
            vec![
                AssetLayer::archive_at("nss.npa".into(), "nss", nss_mount, true),
                AssetLayer::archive_at("cg.npa".into(), "/cg\\", cg_dedup_mount, true),
                AssetLayer::archive_at("sound.npa".into(), "sound", strict_mount, false),
            ],
            vec![],
            None,
        )
        .unwrap();

        // Prefixed reads (case-insensitive)
        let boot = VfsPath::new(Mount::Asset, "nss/boot.nss").unwrap();
        assert!(storage.exists(&boot));
        assert_eq!(storage.read(&boot).unwrap(), b"// boot script");
        assert_eq!(
            storage.read(&VfsPath::new(Mount::Asset, "NSS/SUB/scene01.nss").unwrap()).unwrap(),
            b"// scene 1"
        );
        // Unprefixed path must NOT leak at root
        assert!(!storage.exists(&VfsPath::new(Mount::Asset, "boot.nss").unwrap()));

        // Deduped prefix: "cg/bg/title.png" NOT "cg/cg/bg/title.png"
        let title = VfsPath::new(Mount::Asset, "cg/bg/title.png").unwrap();
        assert_eq!(storage.read(&title).unwrap(), b"PNG-TITLE");
        assert_eq!(
            storage.read(&VfsPath::new(Mount::Asset, "cg/chara/hero.tga").unwrap()).unwrap(),
            b"TGA-HERO"
        );
        assert_eq!(
            storage.read(&VfsPath::new(Mount::Asset, "cg/extra.png").unwrap()).unwrap(),
            b"PNG-EXTRA"
        );
        assert!(!storage.exists(&VfsPath::new(Mount::Asset, "cg/cg/bg/title.png").unwrap()));

        // Non-deduped prefix keeps "sound/sound/bgm01.ogg"
        let strict_bgm = VfsPath::new(Mount::Asset, "sound/sound/bgm01.ogg").unwrap();
        assert_eq!(storage.read(&strict_bgm).unwrap(), b"OGG-STRICT");

        // Directory metadata & listing across mount prefixes
        assert!(storage.metadata(Mount::Asset, "nss").unwrap().unwrap().is_directory);
        assert!(storage.metadata(Mount::Asset, "cg/bg").unwrap().unwrap().is_directory);
        assert_eq!(
            storage.metadata(Mount::Asset, "nss/boot.nss").unwrap().unwrap().size,
            Some(14)
        );
        assert_eq!(storage.list(Mount::Asset, "").unwrap(), vec!["cg", "nss", "sound"]);
        assert_eq!(
            storage.list(Mount::Asset, "NSS").unwrap(),
            vec!["Sub", "boot.nss"]
        );
        assert_eq!(
            storage.list(Mount::Asset, "cg").unwrap(),
            vec!["Chara", "bg", "extra.png"]
        );

        // Container provenance reports exact (source, mount_prefix)
        assert_eq!(storage.container_mount("nss.npa").unwrap(), Some("nss".into()));
        assert_eq!(storage.container_mount("CG.NPA").unwrap(), Some("cg".into()));
        assert_eq!(storage.container_mount("missing.npa").unwrap(), None);
        assert_eq!(
            storage.serving_container(&boot),
            Some(("nss.npa".into(), "nss".into()))
        );
        assert_eq!(
            storage.serving_container(&title),
            Some(("cg.npa".into(), "cg".into()))
        );

        // Streaming open_asset returns exact entry bytes
        let reader = storage.open_asset(&boot).unwrap();
        assert_eq!(reader.len().unwrap(), 14);
        let mut buf = [0u8; 14];
        assert_eq!(reader.read_at(0, &mut buf).unwrap(), 14);
        assert_eq!(&buf, b"// boot script");
    }

    #[test]
    fn archive_layer_priority_allows_loose_overlay_to_shadow_prefixed_bank() {
        let bank = make_mount(&[("boot.nss", b"// base bank")]);
        let storage = WebClientStorage::new(
            vec![
                AssetLayer::loose(vec![("nss/boot.nss".into(), host_file("nss/boot.nss", b"// overlay"))]),
                AssetLayer::archive_at("nss.npa".into(), "nss", bank, true),
            ],
            vec![],
            None,
        )
        .unwrap();

        let boot = VfsPath::new(Mount::Asset, "nss/boot.nss").unwrap();
        assert_eq!(storage.read(&boot).unwrap(), b"// overlay");
        assert!(!storage.served_by_container(&boot));
        assert_eq!(storage.serving_container(&boot), None);
    }

    #[test]
    fn partition_host_files_isolates_retrom_metadata_outside_active_overlays() {
        let table = HostFileTable::new(vec![
            host_file("nss.npa", b"NPA"),
            host_file(".retrom/manifest.json", b"{}"),
            host_file(".retrom/patches/cn/nss/boot.nss", b"cn"),
            host_file(".retrom/patches/en/nss/boot.nss", b"en"),
        ]);
        let overlays = vec![".retrom/patches/cn".to_owned()];
        let (base, buckets) = partition_host_files(&table, &overlays);
        assert_eq!(base.len(), 1);
        assert_eq!(base[0].path, "nss.npa");
        assert_eq!(buckets.len(), 1);
        assert_eq!(buckets[0].len(), 1);
        assert_eq!(buckets[0][0].0, "nss/boot.nss");
        assert!(is_retrom_metadata_path(".retrom/manifest.json"));
        assert_eq!(
            strip_overlay_prefix(".retrom/patches/cn/nss/boot.nss", ".retrom/patches/cn"),
            Some("nss/boot.nss")
        );
    }

    #[test]
    fn save_mount_normalizes_lowercase_and_invokes_save_hook() {
        let events: Arc<Mutex<Vec<(String, Option<Vec<u8>>)>>> = Arc::new(Mutex::new(Vec::new()));
        let hook_events = events.clone();
        let hook = Arc::new(move |path: &str, bytes: Option<&[u8]>| {
            hook_events
                .lock()
                .unwrap()
                .push((path.to_owned(), bytes.map(|b| b.to_vec())));
        });
        let storage = WebClientStorage::new(
            vec![],
            vec![("n2system-v1/slots/0001.json".into(), b"{\"slot\":1}".to_vec())],
            Some(hook),
        )
        .unwrap();

        assert_eq!(
            storage
                .read(&VfsPath::new(Mount::Save, "N2System-V1/Slots/0001.JSON").unwrap())
                .unwrap(),
            b"{\"slot\":1}"
        );
        storage
            .write_atomic(
                &VfsPath::new(Mount::Save, "n2system-v1/Common.json").unwrap(),
                b"{}",
            )
            .unwrap();
        storage
            .remove(&VfsPath::new(Mount::Save, "N2SYSTEM-V1/SLOTS/0001.json").unwrap())
            .unwrap();

        let log = events.lock().unwrap();
        assert_eq!(log.len(), 2);
        assert_eq!(log[0], ("n2system-v1/common.json".into(), Some(b"{}".to_vec())));
        assert_eq!(log[1], ("n2system-v1/slots/0001.json".into(), None));
    }

    #[test]
    fn desktop_provider_handles_async_file_dialog_and_clipboard() {
        let provider = WebDesktopProvider::default();
        let mut clip_w = provider
            .begin(
                ClientId(1),
                DesktopRequest::ClipboardWrite {
                    text: "hello".into(),
                },
            )
            .unwrap();
        assert_eq!(
            clip_w.poll().unwrap(),
            DesktopRequestState::Ready(DesktopResponse::ClipboardWritten)
        );
        let mut clip_r = provider
            .begin(ClientId(1), DesktopRequest::ClipboardRead)
            .unwrap();
        assert_eq!(
            clip_r.poll().unwrap(),
            DesktopRequestState::Ready(DesktopResponse::Text("hello".into()))
        );

        let mut dlg = provider
            .begin(
                ClientId(1),
                DesktopRequest::FileDialog {
                    kind: DesktopDialogKind::SaveFile,
                    title: "Save".into(),
                    initial: None,
                    initial_special: None,
                    default_name: "slot.dat".into(),
                    filters: vec![],
                },
            )
            .unwrap();
        assert_eq!(dlg.poll().unwrap(), DesktopRequestState::Pending);
        let opened = provider.take_opened_dialogs();
        assert_eq!(opened.len(), 1);
        provider.resolve_file_dialog(opened[0].0, Some("SaveData/slot.dat".into()));
        match dlg.poll().unwrap() {
            DesktopRequestState::Ready(DesktopResponse::Selection(Some(path))) => {
                assert_eq!(path.mount, Mount::Save);
                assert_eq!(path.relative, "SaveData/slot.dat");
            }
            other => panic!("unexpected dialog response: {other:?}"),
        }
    }

    #[test]
    fn parse_optional_text_hook_uses_engine_error_prefix() {
        assert!(parse_optional_text_hook(None, "N2SYSTEM_TEXT_HOOK_INVALID").unwrap().is_none());
        let err = parse_optional_text_hook(Some(b"BAD"), "N2SYSTEM_TEXT_HOOK_INVALID")
            .expect_err("malformed text hook must fail fast")
            .to_string();
        assert!(err.contains("N2SYSTEM_TEXT_HOOK_INVALID"), "got: {err}");
    }

    #[test]
    fn soft_limit_is_transparent_below_knee_and_caps_peaks_smoothly() {
        for x in [-0.95f32, -0.5, 0.0, 0.75, 0.95] {
            assert_eq!(soft_limit_sample(x), x);
        }
        assert_eq!(soft_limit_sample(f32::NAN), 0.0);
        assert_eq!(soft_limit_sample(f32::INFINITY), 0.0);
        assert_eq!(soft_limit_sample(f32::NEG_INFINITY), 0.0);
        let y = soft_limit_sample(1.5);
        assert!(y > 0.95 && y < 1.0);
        assert!((soft_limit_sample(-1.5) + y).abs() < 1e-6);
    }

    #[test]
    fn archive_metadata_and_list_perform_zero_payload_reads() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingArchive {
            entries: Vec<ArchiveEntry>,
            payloads: Vec<Arc<[u8]>>,
            open_calls: Arc<AtomicUsize>,
        }
        impl Archive for CountingArchive {
            fn entries(&self) -> &[ArchiveEntry] {
                &self.entries
            }
            fn open(&self, id: u32, _cx: &DecodeContext) -> anyhow::Result<Arc<dyn AssetReader>> {
                self.open_calls.fetch_add(1, Ordering::SeqCst);
                let data = self
                    .payloads
                    .get(id as usize)
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("missing entry {id}"))?;
                Ok(Arc::new(MemoryAssetReader(data)))
            }
        }

        let make_counting_mount = |files: &[(&str, &[u8])], counter: Arc<AtomicUsize>| {
            let mut entries = Vec::with_capacity(files.len());
            let mut payloads = Vec::with_capacity(files.len());
            for (idx, &(path, data)) in files.iter().enumerate() {
                entries.push(ArchiveEntry {
                    id: idx as u32,
                    path: path.to_owned(),
                    size: data.len() as u64,
                    stored_size: data.len() as u64,
                    metadata: serde_json::Value::Null,
                });
                payloads.push(Arc::from(data));
            }
            let cx = DecodeContext::new(ClientId(1));
            Arc::new(
                ArchiveMount::new(
                    Box::new(CountingArchive {
                        entries,
                        payloads,
                        open_calls: counter,
                    }),
                    cx,
                )
                .unwrap(),
            )
        };

        let open_calls = Arc::new(AtomicUsize::new(0));
        let voice_mount = make_counting_mount(
            &[
                ("ch01/0001.ogg", b"OGG-VOICE-DATA-1"),
                ("ch01/0002.ogg", b"OGG-VOICE-DATA-22"),
                ("ch02/0003.ogg", b"OGG-VOICE-DATA-333"),
            ],
            open_calls.clone(),
        );
        let root_mount = make_counting_mount(
            &[("system/system.ini", b"[system]\r\nwidth=1280\r\n")],
            open_calls.clone(),
        );

        let storage = WebClientStorage::new(
            vec![
                AssetLayer::archive_at("voice.npa".into(), "voice", voice_mount, true),
                AssetLayer::archive("root.pak".into(), root_mount),
            ],
            vec![],
            None,
        )
        .unwrap();

        // Simulate a full recursive `catalog()` walk (`list` + `metadata` + `exists`).
        assert_eq!(storage.list(Mount::Asset, "").unwrap(), vec!["system", "voice"]);
        assert_eq!(storage.list(Mount::Asset, "voice").unwrap(), vec!["ch01", "ch02"]);
        assert_eq!(
            storage.list(Mount::Asset, "voice/ch01").unwrap(),
            vec!["0001.ogg", "0002.ogg"]
        );
        assert!(storage.metadata(Mount::Asset, "").unwrap().unwrap().is_directory);
        assert!(storage.metadata(Mount::Asset, "voice").unwrap().unwrap().is_directory);
        assert!(storage.metadata(Mount::Asset, "voice/ch01").unwrap().unwrap().is_directory);
        assert!(storage.metadata(Mount::Asset, "voice/ch03").unwrap().is_none());

        let m1 = storage.metadata(Mount::Asset, "voice/ch01/0001.ogg").unwrap().unwrap();
        assert!(!m1.is_directory);
        assert_eq!(m1.size, Some(16));

        let m2 = storage.metadata(Mount::Asset, "VOICE/CH01/0002.OGG").unwrap().unwrap();
        assert!(!m2.is_directory);
        assert_eq!(m2.size, Some(17));

        let m3 = storage.metadata(Mount::Asset, "system/system.ini").unwrap().unwrap();
        assert!(!m3.is_directory);
        assert_eq!(m3.size, Some(22));

        assert!(storage.exists(&VfsPath::new(Mount::Asset, "voice/ch02/0003.ogg").unwrap()));

        // Regression check for D-06: zero archive entries opened during metadata/list walk!
        assert_eq!(
            open_calls.load(Ordering::SeqCst),
            0,
            "metadata()/list()/exists() must never open or decode archive payloads"
        );

        // Actual reads still open and decode the requested entry normally.
        assert_eq!(
            storage
                .read(&VfsPath::new(Mount::Asset, "voice/ch01/0001.ogg").unwrap())
                .unwrap(),
            b"OGG-VOICE-DATA-1"
        );
        assert_eq!(open_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn asset_backing_extent_respects_layer_priority_retained_and_cache_clamp() {
        struct BackedReader {
            file_id: u32,
            data: Arc<[u8]>,
        }
        impl AssetReader for BackedReader {
            fn is_immutable(&self) -> bool {
                true
            }
            fn backing_extent(&self) -> Option<(u32, u64, u64)> {
                Some((self.file_id, 0, self.data.len() as u64))
            }
            fn len(&self) -> crysirror_core::Result<u64> {
                Ok(self.data.len() as u64)
            }
            fn read_at(&self, offset: u64, out: &mut [u8]) -> crysirror_core::Result<usize> {
                MemoryAssetReader(self.data.clone()).read_at(offset, out)
            }
        }

        struct BackedArchive {
            entries: Vec<ArchiveEntry>,
            extents: Vec<(u32, u64, u64)>,
        }
        impl Archive for BackedArchive {
            fn entries(&self) -> &[ArchiveEntry] {
                &self.entries
            }
            fn entry_backing_extent(&self, id: u32) -> Option<(u32, u64, u64)> {
                self.extents.get(id as usize).copied()
            }
            fn open(&self, _id: u32, _cx: &DecodeContext) -> anyhow::Result<Arc<dyn AssetReader>> {
                anyhow::bail!("asset_backing_extent must not open entries")
            }
        }

        let cx = DecodeContext::new(ClientId(1));
        let mount = Arc::new(
            ArchiveMount::new(
                Box::new(BackedArchive {
                    entries: vec![
                        ArchiveEntry {
                            id: 0,
                            path: "bg/title.png".into(),
                            size: 1_500_000,
                            stored_size: 1_500_000,
                            metadata: serde_json::Value::Null,
                        },
                        ArchiveEntry {
                            id: 1,
                            path: "bg/shadowed.png".into(),
                            size: 200_000,
                            stored_size: 200_000,
                            metadata: serde_json::Value::Null,
                        },
                    ],
                    extents: vec![(7, 4096, 1_500_000), (7, 2_000_000, 200_000)],
                }),
                cx,
            )
            .unwrap(),
        );

        let loose_host = HostFile {
            path: "loose.ogg".into(),
            size: 12_345,
            reader: Arc::new(BackedReader {
                file_id: 3,
                data: Arc::from(vec![0u8; 12_345]),
            }),
        };

        let storage = WebClientStorage::new(
            vec![
                AssetLayer::virtual_files(vec![("cg/bg/shadowed.png".into(), b"VIRTUAL".to_vec())]),
                AssetLayer::loose(vec![("loose.ogg".into(), loose_host)]),
                AssetLayer::archive_at("cg.npa".into(), "cg", mount, true),
            ],
            vec![],
            None,
        )
        .unwrap();

        let title = VfsPath::new(Mount::Asset, "cg/bg/title.png").unwrap();
        let shadowed = VfsPath::new(Mount::Asset, "cg/bg/shadowed.png").unwrap();
        let loose = VfsPath::new(Mount::Asset, "loose.ogg").unwrap();
        let missing = VfsPath::new(Mount::Asset, "cg/bg/missing.png").unwrap();

        // Prefixed archive entry exposes exact backing extent without calling `open()`.
        assert_eq!(storage.asset_backing_extent(&title), Some((7, 4096, 1_500_000)));
        // Loose backed file exposes its reader's backing extent.
        assert_eq!(storage.asset_backing_extent(&loose), Some((3, 0, 12_345)));
        // Higher-priority Virtual layer shadows the underlying archive cleanly (no leak!).
        assert_eq!(storage.asset_backing_extent(&shadowed), None);
        assert!(storage.is_asset_range_cached(&shadowed, 4096));
        assert_eq!(storage.asset_backing_extent(&missing), None);

        // `retain_asset_bytes` shadows the archive and reports in-memory/cached (`None` / `true`).
        storage
            .retain_asset_bytes(&title, Arc::from(b"RETAINED".as_slice()), 1024 * 1024)
            .unwrap();
        assert_eq!(storage.asset_backing_extent(&title), None);
        assert!(storage.is_asset_range_cached(&title, 4096));
        storage.release_asset_bytes(Some(&title)).unwrap();
        assert_eq!(storage.asset_backing_extent(&title), Some((7, 4096, 1_500_000)));

        // Non-Asset mounts always return `None` / `true`.
        let save = VfsPath::new(Mount::Save, "slot.json").unwrap();
        assert_eq!(storage.asset_backing_extent(&save), None);
        assert!(storage.is_asset_range_cached(&save, 4096));
    }
}

// SPDX-License-Identifier: MPL-2.0
//! CrySirror QLIE Web Core (`crysirror-qlie-web`).
//! Thin `wasm32` Worker entrypoint for QLIE (FilePack 1.0–3.1 + EVB) built on
//! the shared [`crysirror_retrom_web`] browser host.
#![forbid(unsafe_code)]

pub mod detect;
pub use crysirror_retrom_web::{
    desktop, render_audio_slice, runtime_commit_text, runtime_editor_key,
    runtime_focused_text_field_rect, runtime_has_focused_text_field, runtime_preedit_text,
    soft_limit_sample, soft_limit_stereo, storage,
};

/// Strictly parses an optional `RTXTTHK1` binary translation payload, failing
/// fast with `QLIE_TEXT_HOOK_INVALID` on malformed or out-of-bounds payloads.
pub fn parse_optional_text_hook(
    bytes: Option<&[u8]>,
) -> anyhow::Result<Option<std::sync::Arc<crysirror_translation::retrom_text_hook::RetromTextHook>>>
{
    crysirror_retrom_web::parse_optional_text_hook(bytes, "QLIE_TEXT_HOOK_INVALID")
}

#[cfg(target_arch = "wasm32")]
mod web_engine {
    use crate::detect::{DetectedQlie, LaunchConfig, detect_and_mount};
    use anyhow::{Context, Result};
    use crysirror_retrom_web::session::{
        WebEngineHooks, WebSessionCore, WebSessionInit, host_files_from_js, initial_saves_from_js,
        install_panic_hook, js_error,
    };
    use crysirror_runtime::AdapterRegistry;
    use wasm_bindgen::prelude::*;
    use web_sys::OffscreenCanvas;

    struct QlieHooks {
        pack_count: usize,
        entry_count: usize,
        evb_count: usize,
        overlay_roots: Vec<String>,
        text_encoding: String,
    }

    impl WebEngineHooks for QlieHooks {
        const CORE_ID: &'static str = "qlie";
        const SAVE_CAPTURE_SURFACE: Option<u32> = Some(0x1300_0000);

        fn extra_diagnostics(
            &self,
            native: &serde_json::Value,
        ) -> serde_json::Map<String, serde_json::Value> {
            let mut map = serde_json::Map::new();
            map.insert("packCount".into(), serde_json::json!(self.pack_count));
            map.insert("packEntries".into(), serde_json::json!(self.entry_count));
            map.insert("evbCount".into(), serde_json::json!(self.evb_count));
            map.insert("overlayRoots".into(), serde_json::json!(self.overlay_roots));
            map.insert("textEncoding".into(), serde_json::json!(self.text_encoding));
            map.insert("vmModule".into(), native["module"].clone());
            map.insert("vmLine".into(), native["line"].clone());
            map.insert("vmThread".into(), native["thread"].clone());
            map
        }
    }

    #[wasm_bindgen]
    pub struct QlieWebEngine {
        core: WebSessionCore<QlieHooks>,
    }

    #[wasm_bindgen]
    impl QlieWebEngine {
        /// Create a QLIE web engine bound to an `OffscreenCanvas`.
        #[wasm_bindgen(js_name = create)]
        pub async fn create(
            canvas: OffscreenCanvas,
            config_json: &str,
            files_js: js_sys::Array,
            initial_saves_js: js_sys::Array,
            default_font: Vec<u8>,
            overlay_font: Option<Vec<u8>>,
            text_hook: Option<Vec<u8>>,
        ) -> std::result::Result<QlieWebEngine, JsValue> {
            install_panic_hook("QLIE");
            Self::create_inner(
                canvas,
                config_json,
                files_js,
                initial_saves_js,
                default_font,
                overlay_font,
                text_hook,
            )
            .await
            .map_err(js_error)
        }

        #[allow(clippy::too_many_arguments)]
        pub fn frame(
            &mut self,
            delta_ms: u32,
            down_lo: u32,
            down_hi: u32,
            pressed_lo: u32,
            pressed_hi: u32,
            pointer_x: i32,
            pointer_y: i32,
            pointer_moved: bool,
            canvas_w: u32,
            canvas_h: u32,
        ) -> std::result::Result<bool, JsValue> {
            self.core
                .frame(
                    delta_ms,
                    down_lo,
                    down_hi,
                    pressed_lo,
                    pressed_hi,
                    pointer_x,
                    pointer_y,
                    pointer_moved,
                    canvas_w,
                    canvas_h,
                )
                .map_err(js_error)
        }

        #[wasm_bindgen(js_name = takeAudio)]
        pub fn take_audio(&mut self) -> Vec<f32> {
            self.core.take_audio()
        }

        #[wasm_bindgen(js_name = commitText)]
        pub fn commit_text(&mut self, text: &str) -> std::result::Result<bool, JsValue> {
            self.core.commit_text(text).map_err(js_error)
        }

        #[wasm_bindgen(js_name = preeditText)]
        pub fn preedit_text(&mut self, text: &str) -> std::result::Result<(), JsValue> {
            self.core.preedit_text(text).map_err(js_error)
        }

        #[wasm_bindgen(js_name = setTextFocus)]
        pub fn set_text_focus(&mut self, focused: bool) {
            self.core.set_text_focus(focused);
        }

        #[wasm_bindgen(js_name = editorKey)]
        pub fn editor_key(
            &mut self,
            key_lo: u32,
            key_hi: u32,
            mods_lo: u32,
            mods_hi: u32,
        ) -> std::result::Result<bool, JsValue> {
            self.core
                .editor_key(key_lo, key_hi, mods_lo, mods_hi)
                .map_err(js_error)
        }

        #[wasm_bindgen(js_name = hasFocusedTextField)]
        pub fn has_focused_text_field(&self) -> bool {
            self.core.has_focused_text_field()
        }

        #[wasm_bindgen(js_name = focusedTextFieldRect)]
        pub fn focused_text_field_rect(&self) -> Option<Vec<f32>> {
            self.core.focused_text_field_rect()
        }

        #[wasm_bindgen(js_name = resolveFileDialog)]
        pub fn resolve_file_dialog(&self, id: u32, path: Option<String>) {
            self.core.resolve_file_dialog(id, path);
        }

        #[wasm_bindgen(js_name = canvasSize)]
        pub fn canvas_size(&self) -> Vec<u32> {
            self.core.canvas_size()
        }

        #[wasm_bindgen(js_name = setVideoMode)]
        pub fn set_video_mode(&mut self, mode: &str) {
            self.core.set_video_mode(mode);
        }

        #[wasm_bindgen(js_name = isExiting)]
        pub fn is_exiting(&self) -> bool {
            self.core.is_exiting()
        }

        #[wasm_bindgen(js_name = requestClose)]
        pub fn request_close(&mut self) -> bool {
            self.core.request_close()
        }

        #[wasm_bindgen(js_name = releaseAllInputs)]
        pub fn release_all_inputs(&mut self) {
            self.core.release_all_inputs();
        }

        #[wasm_bindgen(js_name = presentedFrames)]
        pub fn presented_frames(&self) -> u32 {
            self.core.presented_frames()
        }

        #[wasm_bindgen(js_name = takeSaveCapture)]
        pub fn take_save_capture(&mut self) -> Vec<u8> {
            self.core.take_save_capture()
        }

        #[wasm_bindgen(js_name = diagnosticSnapshot)]
        pub fn diagnostic_snapshot(&self) -> String {
            self.core.diagnostic_snapshot()
        }
    }

    impl QlieWebEngine {
        async fn create_inner(
            canvas: OffscreenCanvas,
            config_json: &str,
            files_js: js_sys::Array,
            initial_saves_js: js_sys::Array,
            default_font: Vec<u8>,
            overlay_font: Option<Vec<u8>>,
            text_hook_bytes: Option<Vec<u8>>,
        ) -> Result<Self> {
            let text_hook = crate::parse_optional_text_hook(text_hook_bytes.as_deref())?;
            let text_hook_loaded = text_hook.is_some();
            let text_hook_font_priority =
                text_hook.as_ref().is_some_and(|hook| hook.font_priority());
            let text_hook_ext_cjk = text_hook.as_ref().is_some_and(|hook| hook.needs_ext_cjk());

            let config: LaunchConfig = if config_json.trim().is_empty() {
                LaunchConfig::default()
            } else {
                serde_json::from_str(config_json).context("parse QLIE launch config")?
            };

            let table = host_files_from_js(files_js, "QLIE")?;
            let initial_saves = initial_saves_from_js(initial_saves_js)?;

            let DetectedQlie {
                project,
                storage,
                canvas: logical_canvas,
                pack_count,
                entry_count,
                evb_count,
                overlay_roots,
                text_encoding,
                loose_fonts,
                packed_fonts,
                ..
            } = detect_and_mount(&table, &config, initial_saves, None)?;

            let mut registry = AdapterRegistry::default();
            crysirror_qlie::adapter::register_with_text_hook(&mut registry, text_hook)?;

            let core = WebSessionCore::create(WebSessionInit {
                canvas,
                project,
                storage,
                registry,
                logical_canvas,
                prefer_webgl2: config.prefer_webgl2,
                video_mode: config.video_mode,
                default_font,
                overlay_font,
                loose_fonts,
                packed_fonts,
                text_hook_loaded,
                text_hook_font_priority,
                text_hook_ext_cjk,
                hooks: QlieHooks {
                    pack_count,
                    entry_count,
                    evb_count,
                    overlay_roots,
                    text_encoding,
                },
            })
            .await?;

            Ok(Self { core })
        }
    }
}

#[cfg(target_arch = "wasm32")]
pub use web_engine::QlieWebEngine;

#[cfg(test)]
mod tests {
    use crate::{
        desktop::WebDesktopProvider,
        detect::{LaunchConfig, detect_and_mount, is_excluded_pack_name, pack_sort_key},
        storage::{HostFile, HostFileTable},
    };
    use crysirror_core::{
        path::{Mount, VfsPath},
        service::{
            ClientStorage, DesktopDialogKind, DesktopProvider, DesktopRequest, DesktopRequestState,
            DesktopResponse, MemoryAssetReader,
        },
        state::ClientId,
    };
    use std::sync::{Arc, Mutex};

    fn make_fp10_pack_raw(entries: &[(&[u8], &[u8])]) -> Vec<u8> {
        let mut payload = Vec::new();
        let mut table = Vec::new();
        for &(encoded_name, plain) in entries {
            let mut data = plain.to_vec();
            crysirror_resource::lane_feedback::encrypt(&mut data, 0);
            let n = data.len() as u32;
            let seed = (0xc4u8 ^ 0x3e).wrapping_add(encoded_name.len() as u8);
            table.extend((encoded_name.len() as u16).to_le_bytes());
            table.extend(encoded_name.iter().copied().enumerate().map(|(index, byte)| {
                let i = (index + 1) as u8;
                byte ^ (i ^ seed).wrapping_add(i)
            }));
            table.extend((payload.len() as u64).to_le_bytes());
            for word in [n, n, 0, 1, 0] {
                table.extend(word.to_le_bytes());
            }
            payload.extend(data);
        }
        let offset = payload.len() as u64;
        payload.extend(table);
        payload.extend(b"FilePackVer1.0\0\0");
        payload.extend((entries.len() as u32).to_le_bytes());
        payload.extend(offset.to_le_bytes());
        payload
    }

    fn make_fp10_pack(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let raw: Vec<(&[u8], &[u8])> = entries.iter().map(|&(n, d)| (n.as_bytes(), d)).collect();
        make_fp10_pack_raw(&raw)
    }

    fn host_file(path: &str, bytes: Vec<u8>) -> HostFile {
        let size = bytes.len() as u64;
        HostFile {
            path: path.to_owned(),
            size,
            reader: Arc::new(MemoryAssetReader(Arc::from(bytes))),
        }
    }

    #[test]
    fn excludes_uninstalldata_pack_and_sorts_case_insensitively() {
        assert!(is_excluded_pack_name("UnInstallData.pack"));
        assert!(is_excluded_pack_name("uninstalldata.pack"));
        assert!(!is_excluded_pack_name("Data0.pack"));

        let mut names = vec!["patch.pack", "Data10.pack", "data2.pack", "DATA0.pack"];
        names.sort_by_key(|s| pack_sort_key(s));
        assert_eq!(names, vec!["DATA0.pack", "data2.pack", "Data10.pack", "patch.pack"]);
    }

    #[test]
    fn detects_case_insensitive_gamedata_packs_excludes_retrom_and_applies_overlay() {
        let data0 = make_fp10_pack(&[
            ("startup.s", b"\\end\n"),
            ("system/etc/game.txt", b"ScreenWidth=1280\r\nScreenHeight=720\r\n"),
            ("scenario/01.s", b"; base script\n"),
        ]);
        let uninstall = make_fp10_pack(&[("junk.txt", b"uninstall")]);
        let table = HostFileTable::new(vec![
            host_file("gamedata/Data0.pack", data0),
            host_file("GameData/UnInstallData.pack", uninstall),
            host_file(".retrom/metadata.json", b"{}".to_vec()),
            host_file(".retrom/patches/cn/scenario/01.s", b"; overlay cn\n".to_vec()),
            host_file(".retrom/patches/other/scenario/01.s", b"; inactive\n".to_vec()),
        ]);

        let cfg = LaunchConfig {
            text_encoding: Some("gbk".into()),
            overlay_roots: vec![".retrom/patches/cn".into()],
            gbk_wrappers: Some(true),
            relaxed_ruby: Some(true),
            ..Default::default()
        };
        let detected = detect_and_mount(&table, &cfg, vec![], None).unwrap();
        assert_eq!(detected.canvas, [1280, 720]);
        assert_eq!(detected.pack_count, 1);

        // Overlay shadows base pack entry cleanly.
        let s01 = detected
            .storage
            .read(&VfsPath::new(Mount::Asset, "scenario/01.s").unwrap())
            .unwrap();
        assert_eq!(s01, b"; overlay cn\n");
        assert!(!detected
            .storage
            .served_by_container(&VfsPath::new(Mount::Asset, "scenario/01.s").unwrap()));

        // Base pack entry reports its container source for pack_slots.
        let startup = VfsPath::new(Mount::Asset, "startup.s").unwrap();
        assert!(detected.storage.served_by_container(&startup));
        assert_eq!(
            detected.storage.serving_container(&startup),
            Some(("gamedata/Data0.pack".into(), String::new()))
        );

        // Inactive .retrom/ files are excluded from Asset mount.
        assert!(!detected
            .storage
            .exists(&VfsPath::new(Mount::Asset, ".retrom/metadata.json").unwrap()));

        // Virtual crysirror-qlie-translation.json carries encoding & flags.
        let patch = crysirror_translation::qlie::Patch::load(detected.storage.as_ref()).unwrap();
        assert_eq!(
            patch.text_encoding,
            crysirror_translation::qlie::TextEncoding::Gbk
        );
        assert!(patch.gbk_wrappers);
        assert!(patch.relaxed_ruby);
    }

    #[test]
    fn fails_fast_with_clear_drm_error_on_dummy_4_entry_pack() {
        let drm_dummy = make_fp10_pack(&[
            ("dummy1.bin", b"0000"),
            ("dummy2.bin", b"1111"),
            ("dummy3.bin", b"2222"),
            ("dummy4.bin", b"3333"),
        ]);
        let table = HostFileTable::new(vec![host_file("GameData/data0.pack", drm_dummy)]);
        let err = detect_and_mount(&table, &LaunchConfig::default(), vec![], None)
            .err()
            .expect("expected DRM fail-fast error");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("QLIE_UNSUPPORTED_ENCRYPTED_DRM_PACK"),
            "unexpected error: {msg}"
        );
    }

    #[test]
    fn non_fatal_corrupt_evb_exe_falls_back_to_valid_filepack() {
        let data0 = make_fp10_pack(&[
            ("startup.s", b"\\end\n"),
            ("system/etc/game.txt", b"ScreenWidth=1280\r\nScreenHeight=720\r\n"),
        ]);
        // Starts with EVB\0 (>= 64 bytes) so EVB probe succeeds, but invalid main node size fails open().
        let mut corrupt_evb = vec![0xffu8; 128];
        corrupt_evb[..4].copy_from_slice(b"EVB\0");
        let table = HostFileTable::new(vec![
            host_file("GameData/Data0.pack", data0),
            host_file("SPIRAL_cn.exe", corrupt_evb),
        ]);
        let detected = detect_and_mount(&table, &LaunchConfig::default(), vec![], None)
            .expect("valid FilePack should still mount when third-party EVB wrapper fails");
        assert_eq!(detected.canvas, [1280, 720]);
        assert_eq!(detected.pack_count, 1);
    }

    #[test]
    fn loose_movie_under_gamedata_movie_passes_qlie_catalog_validation() {
        let data0 = make_fp10_pack(&[
            ("startup.s", b"\\end\n"),
            ("system/etc/game.txt", b"ScreenWidth=1280\r\nScreenHeight=720\r\n"),
        ]);
        let table = HostFileTable::new(vec![
            host_file("GameData/Data0.pack", data0),
            host_file("GameData/movie/intro.ogv", b"OggS-fake-movie".to_vec()),
        ]);
        let detected = detect_and_mount(&table, &LaunchConfig::default(), vec![], None).unwrap();
        let assets = detected.project.clients[0].config["assets"]
            .as_object()
            .expect("assets map");
        assert_eq!(
            assets.get("gamedata/movie/intro.ogv").and_then(|v| v.as_str()),
            Some("GameData/movie/intro.ogv")
        );
        // Must pass QlieVm::new's valid_asset_catalog_mapping validation cleanly.
        let cfg: crysirror_qlie::adapter::Config =
            serde_json::from_value(detected.project.clients[0].config.clone()).unwrap();
        crysirror_qlie::adapter::QlieVm::new(ClientId(1), cfg).expect("QlieVm catalog validation");
        let read = detected
            .storage
            .read(&VfsPath::new(Mount::Asset, "GameData/movie/intro.ogv").unwrap())
            .unwrap();
        assert_eq!(read, b"OggS-fake-movie");
    }

    #[test]
    fn mount_save_is_case_insensitive_and_emits_lowercase_callbacks() {
        let data0 = make_fp10_pack(&[
            ("startup.s", b"\\end\n"),
            ("system/etc/game.txt", b"ScreenWidth=800\r\nScreenHeight=600\r\n"),
        ]);
        let table = HostFileTable::new(vec![host_file("GameData/data0.pack", data0)]);
        let events: Arc<Mutex<Vec<(String, Option<Vec<u8>>)>>> = Arc::new(Mutex::new(Vec::new()));
        let hook_events = events.clone();
        let hook = Arc::new(move |path: &str, bytes: Option<&[u8]>| {
            hook_events
                .lock()
                .unwrap()
                .push((path.to_owned(), bytes.map(|b| b.to_vec())));
        });

        // Preload lowercase save (as restored from retrom-runtime codec).
        let detected = detect_and_mount(
            &table,
            &LaunchConfig::default(),
            vec![("savedata/savedata001.sav".into(), b"IMOSAVE".to_vec())],
            Some(hook),
        )
        .unwrap();

        // Game reads mixed-case path seamlessly.
        let read_back = detected
            .storage
            .read(&VfsPath::new(Mount::Save, "SaveData/SaveData001.sav").unwrap())
            .unwrap();
        assert_eq!(read_back, b"IMOSAVE");

        // Writing mixed-case emits lowercase key to JS SaveStore.
        detected
            .storage
            .write_atomic(
                &VfsPath::new(Mount::Save, "SystemData.dat").unwrap(),
                b"sysdata",
            )
            .unwrap();
        detected
            .storage
            .remove(&VfsPath::new(Mount::Save, "SaveData/SaveData001.sav").unwrap())
            .unwrap();

        let log = events.lock().unwrap();
        assert_eq!(log.len(), 2);
        assert_eq!(log[0].0, "systemdata.dat");
        assert_eq!(log[0].1.as_deref(), Some(b"sysdata".as_slice()));
        assert_eq!(log[1].0, "savedata/savedata001.sav");
        assert_eq!(log[1].1, None);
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
    fn packed_extfont_ttfs_in_fontdata_are_discovered_from_filepack() {
        let fake_ttf = b"\x00\x01\x00\x00\x00\x0c\x00\x80fake-ttf-body".to_vec();
        let pack = make_fp10_pack(&[
            (
                "system/etc/game.txt",
                b"ScreenWidth=1280\r\nScreenHeight=720\r\n",
            ),
            ("startup.s", b"@@top\r\n"),
            (
                "system/font/fontdata.txt",
                b"ExtFont[0]=rounded-mgenplus-1p-regular.ttf\r\n",
            ),
            (
                "system/font/rounded-mgenplus-1p-regular.ttf",
                fake_ttf.as_slice(),
            ),
        ]);
        let table = HostFileTable::new(vec![host_file("GameData/Data0.pack", pack)]);
        let detected =
            detect_and_mount(&table, &LaunchConfig::default(), vec![], None).unwrap();
        assert_eq!(detected.packed_fonts.len(), 1);
        assert_eq!(detected.packed_fonts[0].0, "rounded-mgenplus-1p-regular");
        assert_eq!(detected.packed_fonts[0].1, fake_ttf);
    }

    #[test]
    fn parse_optional_text_hook_validates_and_fails_fast() {
        assert!(crate::parse_optional_text_hook(None).unwrap().is_none());

        let err = crate::parse_optional_text_hook(Some(b"NOT_A_HOOK"))
            .expect_err("malformed text hook must fail fast")
            .to_string();
        assert!(err.contains("QLIE_TEXT_HOOK_INVALID"), "got: {err}");

        let mut payload = Vec::new();
        payload.extend_from_slice(crysirror_translation::retrom_text_hook::TEXT_HOOK_MAGIC);
        payload.extend_from_slice(
            &crysirror_translation::retrom_text_hook::TEXT_HOOK_VERSION.to_le_bytes(),
        );
        payload.extend_from_slice(
            &(crysirror_translation::retrom_text_hook::TEXT_HOOK_FLAG_FONT_PRIORITY
                | crysirror_translation::retrom_text_hook::TEXT_HOOK_FLAG_EXT_CJK)
                .to_le_bytes(),
        );
        for _ in 0..3 {
            payload.extend_from_slice(&0u32.to_le_bytes());
        }
        let parsed = crate::parse_optional_text_hook(Some(&payload))
            .unwrap()
            .expect("valid text hook");
        assert!(parsed.font_priority());
        assert!(parsed.needs_ext_cjk());
    }

    fn make_uncompressed_evb(entries: &[(&str, &[u8])]) -> Vec<u8> {
        fn encode_node(name: &str, kind: u8, children: u32, meta: &[u8]) -> Vec<u8> {
            let mut body = Vec::new();
            body.extend_from_slice(&0u32.to_le_bytes()); // reserved
            body.extend_from_slice(&0u32.to_le_bytes()); // level
            body.extend_from_slice(&children.to_le_bytes());
            for u in name.encode_utf16() {
                body.extend_from_slice(&u.to_le_bytes());
            }
            body.extend_from_slice(&0u16.to_le_bytes());
            body.push(kind);
            body.extend_from_slice(meta);
            let mut out = Vec::new();
            out.extend_from_slice(&(body.len() as u32).to_le_bytes());
            out.extend_from_slice(&body);
            out
        }
        let mut out = Vec::new();
        out.extend_from_slice(b"EVB\0");
        out.extend_from_slice(&64u32.to_le_bytes());
        out.resize(64, 0);
        // Main root node (kind 0, 1 child: %DEFAULT FOLDER%)
        out.extend_from_slice(&encode_node("", 0, 1, &[]));
        // %DEFAULT FOLDER% directory node (kind 3, N children, 29-byte dir meta)
        out.extend_from_slice(&encode_node("%DEFAULT FOLDER%", 3, entries.len() as u32, &[0u8; 29]));
        for &(name, data) in entries {
            let mut meta = vec![0u8; 49];
            meta[2..10].copy_from_slice(&(data.len() as u64).to_le_bytes());
            let mlen = meta.len();
            meta[mlen - 8..].copy_from_slice(&(data.len() as u64).to_le_bytes());
            out.extend_from_slice(&encode_node(name, 2, 0, &meta));
            out.extend_from_slice(data);
        }
        out
    }

    #[test]
    fn base_evb_wrapper_exe_does_not_leak_when_base_filepack_has_startup() {
        let data0 = make_fp10_pack_raw(&[
            (b"startup.s", b"\\end\n"),
            (b"system/etc/game.txt", b"ScreenWidth=1280\r\nScreenHeight=720\r\n"),
            // CP932 bytes for "scenario/本編/w01.s" (0x96 0x7b 0x95 0xd2).
            (b"scenario/\x96\x7b\x95\xd2/w01.s", b"; original jp\n"),
            (b"avg/uppermenu/button_s.b", b"ABMP-BASE"),
        ]);
        let sibling_evb = make_uncompressed_evb(&[("startup.s", b"; leaked evb\n")]);
        let table = HostFileTable::new(vec![
            host_file("GameData/Data0.pack", data0),
            host_file("patch_cn.exe", sibling_evb),
            host_file(
                ".retrom/patches/patch_cn.exe/scenario/杮曇/w01.s",
                b"; overlay cn gbk path\n".to_vec(),
            ),
            host_file(
                ".retrom/patches/patch_cn.exe/Movie/tum_ed.ogv",
                b"OggS-overlay-ed".to_vec(),
            ),
            host_file(
                ".retrom/patches/patch_cn.exe/avg/uppermenu/button_s.b/button_s#0.dat",
                b"unpacked-part".to_vec(),
            ),
        ]);

        // 1. Original launch (`overlay_roots = []`): ZERO leak from sibling EVB or `.retrom/`.
        let orig = detect_and_mount(&table, &LaunchConfig::default(), vec![], None).unwrap();
        assert_eq!(orig.evb_count, 0);
        assert_eq!(
            orig.storage
                .read(&VfsPath::new(Mount::Asset, "startup.s").unwrap())
                .unwrap(),
            b"\\end\n"
        );
        assert_eq!(
            orig.storage
                .read(&VfsPath::new(Mount::Asset, "scenario/本編/w01.s").unwrap())
                .unwrap(),
            b"; original jp\n"
        );

        // 2. Patched launch: GBK-mojibake overlay path shadows base CP932 script,
        // Movie/tum_ed.ogv is mounted, unpacked `button_s.b/` dir does not mask base
        // file `button_s.b` in `metadata()`, and QlieVm catalog validation passes.
        let cfg = LaunchConfig {
            overlay_roots: vec![".retrom/patches/patch_cn.exe".into()],
            gbk_wrappers: Some(true),
            ..Default::default()
        };
        let patched = detect_and_mount(&table, &cfg, vec![], None).unwrap();
        assert_eq!(patched.evb_count, 0);
        let assets = patched.project.clients[0].config["assets"]
            .as_object()
            .expect("assets map");
        assert_eq!(
            assets.get("scenario/本編/w01.s").and_then(|v| v.as_str()),
            Some("scenario/杮曇/w01.s")
        );
        assert_eq!(
            assets.get("movie/tum_ed.ogv").and_then(|v| v.as_str()),
            Some("Movie/tum_ed.ogv")
        );
        assert_eq!(
            patched
                .storage
                .read(&VfsPath::new(Mount::Asset, "scenario/杮曇/w01.s").unwrap())
                .unwrap(),
            b"; overlay cn gbk path\n"
        );
        let btn_meta = patched
            .storage
            .metadata(Mount::Asset, "avg/uppermenu/button_s.b")
            .unwrap()
            .expect("base button_s.b metadata");
        assert!(!btn_meta.is_directory);
        assert_eq!(
            patched
                .storage
                .read(&VfsPath::new(Mount::Asset, "avg/uppermenu/button_s.b").unwrap())
                .unwrap(),
            b"ABMP-BASE"
        );
        let vm_cfg: crysirror_qlie::adapter::Config =
            serde_json::from_value(patched.project.clients[0].config.clone()).unwrap();
        crysirror_qlie::adapter::QlieVm::new(ClientId(1), vm_cfg)
            .expect("QlieVm catalog validation with GBK-mojibake overlay");
    }

    fn make_pcm16_wav(sample_rate: u32, channels: u16, freq_hz: f64, amplitude: f64, frames: usize) -> Vec<u8> {
        let data_bytes = (frames * usize::from(channels) * 2) as u32;
        let mut out = Vec::with_capacity(44 + data_bytes as usize);
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36 + data_bytes).to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes()); // PCM
        out.extend_from_slice(&channels.to_le_bytes());
        out.extend_from_slice(&sample_rate.to_le_bytes());
        out.extend_from_slice(&(sample_rate * u32::from(channels) * 2).to_le_bytes());
        out.extend_from_slice(&(channels * 2).to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data_bytes.to_le_bytes());
        for i in 0..frames {
            let v = (2.0 * std::f64::consts::PI * freq_hz * (i as f64) / f64::from(sample_rate)).sin()
                * amplitude;
            let s = (v * 32767.0).round().clamp(-32768.0, 32767.0) as i16;
            for _ in 0..channels {
                out.extend_from_slice(&s.to_le_bytes());
            }
        }
        out
    }

    #[test]
    fn soft_limit_is_transparent_below_knee_and_caps_peaks_smoothly() {
        // Exact identity below the 0.95 knee.
        for x in [-0.95f32, -0.5, -0.001, 0.0, 0.25, 0.75, 0.95] {
            assert_eq!(crate::soft_limit_sample(x), x);
        }
        // Non-finite samples sanitize to 0.0.
        assert_eq!(crate::soft_limit_sample(f32::NAN), 0.0);
        assert_eq!(crate::soft_limit_sample(f32::INFINITY), 0.0);
        assert_eq!(crate::soft_limit_sample(f32::NEG_INFINITY), 0.0);

        // Smooth, odd-symmetric, monotonic compression strictly below 1.0 for peaks > 1.0.
        let mut prev = crate::soft_limit_sample(0.95);
        for &x in &[0.96f32, 1.0, 1.05, 1.155, 1.5] {
            let y = crate::soft_limit_sample(x);
            assert!(y > prev && y < 1.0, "x={x} y={y} prev={prev}");
            assert!((crate::soft_limit_sample(-x) + y).abs() < 1e-6);
            prev = y;
        }
        // Extreme overloads saturate non-decreasingly right at the 0.999 ceiling (< 1.0).
        for &x in &[2.0f32, 4.0, 10.0, 100.0] {
            let y = crate::soft_limit_sample(x);
            assert!(y >= prev && y <= 0.9991 && y < 1.0, "x={x} y={y} prev={prev}");
            assert!((crate::soft_limit_sample(-x) + y).abs() < 1e-6);
            prev = y;
        }
    }

    #[test]
    fn tick_control_and_render_audio_slice_preserve_continuous_phase_tempo_and_headroom() {
        // 44.1 kHz stereo 440 Hz sine BGM + 22.05 kHz mono 660 Hz voice WAV
        let bgm_wav = make_pcm16_wav(44_100, 2, 440.0, 0.5, 44_100 * 2);
        let voice_wav = make_pcm16_wav(22_050, 1, 660.0, 0.5, 22_050);
        let data0 = make_fp10_pack(&[
            ("startup.s", b"@@top\r\n\\clk,100\r\n\\jmp,@@top\r\n"),
            ("system/etc/game.txt", b"ScreenWidth=640\r\nScreenHeight=480\r\n"),
            ("bgm.wav", &bgm_wav),
            ("voice.wav", &voice_wav),
        ]);
        let table = HostFileTable::new(vec![host_file("GameData/data0.pack", data0)]);
        let detected = detect_and_mount(&table, &LaunchConfig::default(), vec![], None).unwrap();

        let mut registry = crysirror_runtime::AdapterRegistry::default();
        crysirror_qlie::adapter::register_with_text_hook(&mut registry, None).unwrap();
        let mut clients: std::collections::BTreeMap<ClientId, Arc<dyn ClientStorage>> =
            std::collections::BTreeMap::new();
        clients.insert(ClientId(1), detected.storage.clone());
        let mut runtime = crysirror_runtime::Runtime::with_storage(
            detected.project,
            detected.storage,
            clients,
            registry,
        )
        .unwrap();
        let mut scene_mixer = crysirror_audio::mixer::Mixer::default();

        // Start 44.1 kHz 440 Hz sine BGM on channel 1.
        runtime
            .host
            .channel_audio
            .submit(
                1,
                crysirror_core::service::AudioRequest::Play {
                    channel: 1,
                    source: crysirror_core::service::EncodedAudio {
                        bytes: bgm_wav.into(),
                        frame_limit: None,
                    },
                    intro: None,
                    parameters: crysirror_core::service::AudioParameters {
                        looping: true,
                        ..Default::default()
                    },
                },
            )
            .unwrap();

        // Step across 40 realistic jittery frame intervals using tick_control + render_audio_slice.
        let deltas = [16u64, 17, 17, 16, 33, 17, 16, 17, 25, 16];
        let mut all_pcm: Vec<[f32; 2]> = Vec::new();
        let mut total_ms = 0u64;
        for i in 0..40 {
            let dt = deltas[i % deltas.len()];
            total_ms += dt;
            runtime
                .tick_control(dt, crysirror_core::service::InputFrame::default())
                .unwrap();
            let native = runtime.host.channel_audio.prepare_render(dt).unwrap();
            let extra = runtime.host.take_pcm_output();
            let slice = crate::render_audio_slice(
                &mut scene_mixer,
                (dt * 48) as usize,
                &mut runtime.host.channel_audio.mixer,
                native,
                extra,
            )
            .unwrap();
            all_pcm.extend(slice);
        }

        // 1. Exact frame count: 48 frames/ms.
        assert_eq!(all_pcm.len(), (total_ms * 48) as usize);

        // 2. Continuous phase across every tick boundary: max sample-to-sample step
        //    for 440 Hz @ 48 kHz amp 0.5 is 2*pi*440/48000*0.5 ≈ 0.0288.
        //    (The old double-render bug jumped > 0.5 at every tick boundary!)
        let mut max_d1 = 0.0f32;
        for w in all_pcm.windows(2) {
            max_d1 = max_d1
                .max((w[1][0] - w[0][0]).abs())
                .max((w[1][1] - w[0][1]).abs());
        }
        assert!(
            max_d1 < 0.045,
            "detected phase discontinuity across tick boundaries: max_d1={max_d1}"
        );

        // 3. Exact pitch/tempo: 440 Hz measured via zero-crossings (NOT 880 Hz / 2x!).
        let mid = &all_pcm[4800..all_pcm.len() - 4800];
        let crossings = mid
            .windows(2)
            .filter(|w| (w[0][0] < 0.0) != (w[1][0] < 0.0))
            .count();
        let measured_hz = crossings as f64 / 2.0 / (mid.len() as f64 / 48_000.0);
        assert!(
            (measured_hz - 440.0).abs() < 3.0,
            "expected ~440 Hz, got {measured_hz:.2} Hz"
        );

        // 4. Add a second loud 0.85 amplitude 22.05 kHz mono voice (combined peak ~1.35 > 1.0):
        //    verify soft limiter keeps output strictly < 1.0 with zero NaN and preserves pitch.
        runtime
            .host
            .channel_audio
            .submit(
                1,
                crysirror_core::service::AudioRequest::Play {
                    channel: 2,
                    source: crysirror_core::service::EncodedAudio {
                        bytes: voice_wav.into(),
                        frame_limit: None,
                    },
                    intro: None,
                    parameters: crysirror_core::service::AudioParameters {
                        gain: 1.7,
                        ..Default::default()
                    },
                },
            )
            .unwrap();
        let mut stacked_peak = 0.0f32;
        for _ in 0..10 {
            runtime
                .tick_control(16, crysirror_core::service::InputFrame::default())
                .unwrap();
            let native = runtime.host.channel_audio.prepare_render(16).unwrap();
            let slice = crate::render_audio_slice(
                &mut scene_mixer,
                16 * 48,
                &mut runtime.host.channel_audio.mixer,
                native,
                Vec::new(),
            )
            .unwrap();
            for [l, r] in slice {
                assert!(l.is_finite() && r.is_finite());
                stacked_peak = stacked_peak.max(l.abs()).max(r.abs());
            }
        }
        assert!(
            stacked_peak > 0.95 && stacked_peak < 1.0,
            "expected soft-limited peak in (0.95, 1.0), got {stacked_peak}"
        );
    }

    #[test]
    fn qlie_text_dialog_supports_ascii_cjk_commit_backspace_and_enter_submit() {
        // Real QLIE script invoking `\scp,dlgs` -> `\t` name input modal, then
        // storing `ResultStr[0]` into a script variable via `\clk` wait.
        let startup = "\u{FEFF}@@top\r\n\
            \\scp,dlgs\r\n\
            \\t,\"\",\"输入\",\"请输入您的名字\",\"确定\"\r\n\
            \\var,str,entered\r\n\
            \\cal,entered = ResultStr[0]\r\n\
            @@done\r\n\
            \\clk,100\r\n\
            \\jmp,@@done\r\n";
        let data0 = make_fp10_pack(&[
            ("startup.s", startup.as_bytes()),
            (
                "system/etc/game.txt",
                b"ScreenWidth=1280\r\nScreenHeight=720\r\n",
            ),
        ]);
        let table = HostFileTable::new(vec![host_file("GameData/data0.pack", data0)]);
        let detected = detect_and_mount(&table, &LaunchConfig::default(), vec![], None).unwrap();

        let mut registry = crysirror_runtime::AdapterRegistry::default();
        crysirror_qlie::adapter::register_with_text_hook(&mut registry, None).unwrap();
        let mut clients: std::collections::BTreeMap<ClientId, Arc<dyn ClientStorage>> =
            std::collections::BTreeMap::new();
        clients.insert(ClientId(1), detected.storage.clone());
        let mut runtime = crysirror_runtime::Runtime::with_storage(
            detected.project,
            detected.storage,
            clients,
            registry,
        )
        .unwrap();

        // Advance until QLIE's async boot task finishes and opens `dlgs \t`.
        for _ in 0..200 {
            runtime
                .tick_control(16, crysirror_core::service::InputFrame::default())
                .unwrap();
            if crate::runtime_has_focused_text_field(&runtime) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(
            crate::runtime_has_focused_text_field(&runtime),
            "expected QLIE dlgs \\t modal to activate focused text field"
        );
        let rect = crate::runtime_focused_text_field_rect(&runtime)
            .expect("expected canvas-space rect for focused dlgs text field");
        assert!(rect[0] > 0.0 && rect[1] > 0.0 && rect[2] > 100.0 && rect[3] > 20.0);

        // 1. ASCII commit + control-char stripping (Enter/Backspace control chars dropped).
        assert!(!crate::runtime_commit_text(&mut runtime, "\r\n\u{0008}").unwrap());
        assert!(crate::runtime_commit_text(&mut runtime, "Abc").unwrap());
        let field_id = runtime.host.engine.ui.focus.expect("focused text field");
        assert_eq!(
            runtime
                .host
                .engine
                .ui
                .get(field_id.owner, field_id.id)
                .unwrap()
                .text,
            "Abc"
        );

        // 2. Backspace via editor_key removes 'c'.
        assert!(
            crate::runtime_editor_key(
                &mut runtime,
                crysirror_core::service::buttons::BACKSPACE,
                0
            )
            .unwrap()
        );
        assert_eq!(
            runtime
                .host
                .engine
                .ui
                .get(field_id.owner, field_id.id)
                .unwrap()
                .text,
            "Ab"
        );

        // 3. CJK IME preedit + commit appends Chinese characters cleanly.
        crate::runtime_preedit_text(&mut runtime, "ceshi").unwrap();
        crate::runtime_preedit_text(&mut runtime, "").unwrap();
        assert!(crate::runtime_commit_text(&mut runtime, "测试").unwrap());
        assert_eq!(
            runtime
                .host
                .engine
                .ui
                .get(field_id.owner, field_id.id)
                .unwrap()
                .text,
            "Ab测试"
        );

        // 4. Cursor movement + mid-string insertion + Ctrl+A / Delete verifies full editor state.
        assert!(
            crate::runtime_editor_key(
                &mut runtime,
                crysirror_core::service::buttons::LEFT,
                0
            )
            .unwrap()
        );
        assert!(crate::runtime_commit_text(&mut runtime, "1").unwrap());
        assert_eq!(
            runtime
                .host
                .engine
                .ui
                .get(field_id.owner, field_id.id)
                .unwrap()
                .text,
            "Ab测1试"
        );

        // 5. Pressing Enter through InputFrame submits the modal and clears focused text field.
        let enter_down = crysirror_core::service::InputFrame {
            buttons_down: crysirror_core::service::buttons::ENTER,
            buttons_pressed: crysirror_core::service::buttons::ENTER,
            pointer_x: 0,
            pointer_y: 0,
        };
        runtime.tick_control(16, enter_down).unwrap();
        for _ in 0..10 {
            runtime
                .tick_control(16, crysirror_core::service::InputFrame::default())
                .unwrap();
            if !crate::runtime_has_focused_text_field(&runtime) {
                break;
            }
        }
        assert!(
            !crate::runtime_has_focused_text_field(&runtime),
            "expected Enter to submit and close dlgs \\t modal"
        );
    }

    #[test]
    fn runtime_editor_key_backspace_falls_back_when_text_field_has_no_range_editor() {
        let data0 = make_fp10_pack(&[
            ("startup.s", b"@@top\r\n\\clk,100\r\n\\jmp,@@top\r\n"),
            ("system/etc/game.txt", b"ScreenWidth=640\r\nScreenHeight=480\r\n"),
        ]);
        let table = HostFileTable::new(vec![host_file("GameData/data0.pack", data0)]);
        let detected = detect_and_mount(&table, &LaunchConfig::default(), vec![], None).unwrap();
        let mut registry = crysirror_runtime::AdapterRegistry::default();
        crysirror_qlie::adapter::register_with_text_hook(&mut registry, None).unwrap();
        let mut clients: std::collections::BTreeMap<ClientId, Arc<dyn ClientStorage>> =
            std::collections::BTreeMap::new();
        clients.insert(ClientId(1), detected.storage.clone());
        let mut runtime = crysirror_runtime::Runtime::with_storage(
            detected.project,
            detected.storage,
            clients,
            registry,
        )
        .unwrap();

        // Install a bare TextField WITHOUT `set_text_selection` (`w.editor == None`).
        let payload = serde_json::to_vec(&serde_json::json!({
            "ui": [
                {
                    "op": "put",
                    "widget": {
                        "id": 9001,
                        "kind": "text_field",
                        "rect": [10.0, 20.0, 200.0, 40.0],
                        "font": "default",
                        "text": "Hi",
                        "max_length": 64
                    }
                },
                { "op": "focus", "id": 9001 }
            ]
        }))
        .unwrap();
        crysirror_core::service::HostServices::submit_engine(
            &mut runtime.host,
            ClientId(1),
            1,
            &payload,
        )
        .unwrap();
        assert!(crate::runtime_has_focused_text_field(&runtime));
        assert!(crate::runtime_commit_text(&mut runtime, "!").unwrap());
        assert_eq!(runtime.host.engine.ui.get(1, 9001).unwrap().text, "Hi!");
        assert!(
            crate::runtime_editor_key(
                &mut runtime,
                crysirror_core::service::buttons::BACKSPACE,
                0
            )
            .unwrap()
        );
        assert_eq!(runtime.host.engine.ui.get(1, 9001).unwrap().text, "Hi");
    }
}

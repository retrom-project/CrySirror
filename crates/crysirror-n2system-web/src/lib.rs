// SPDX-License-Identifier: MPL-2.0
//! CrySirror N2System Web Core (`crysirror-n2system-web`).
//! Thin `wasm32` Worker entrypoint for N2System (`NPA\x01`, `NPK2`, `NPA-SG`,
//! `PAK`, unpacked `nss/`) built on the shared [`crysirror_retrom_web`] browser host.
#![forbid(unsafe_code)]

pub mod detect;
pub use crysirror_retrom_web::{
    desktop, render_audio_slice, runtime_commit_text, runtime_editor_key,
    runtime_focused_text_field_rect, runtime_has_focused_text_field, runtime_preedit_text,
    soft_limit_sample, soft_limit_stereo, storage,
};

/// Strictly parses an optional `RTXTTHK1` binary translation payload, failing
/// fast with `N2SYSTEM_TEXT_HOOK_INVALID` on malformed or out-of-bounds payloads.
pub fn parse_optional_text_hook(
    bytes: Option<&[u8]>,
) -> anyhow::Result<Option<std::sync::Arc<crysirror_translation::retrom_text_hook::RetromTextHook>>>
{
    crysirror_retrom_web::parse_optional_text_hook(bytes, "N2SYSTEM_TEXT_HOOK_INVALID")
}

#[cfg(target_arch = "wasm32")]
mod web_engine {
    use crate::detect::{DetectedN2System, LaunchConfig, detect_and_mount};
    use anyhow::{Context, Result};
    use crysirror_retrom_web::session::{
        WebEngineHooks, WebSessionCore, WebSessionInit, host_files_from_js, initial_saves_from_js,
        install_panic_hook, js_error,
    };
    use crysirror_runtime::AdapterRegistry;
    use wasm_bindgen::prelude::*;
    use web_sys::OffscreenCanvas;

    struct N2SystemHooks {
        archive_count: usize,
        entry_count: usize,
        entry_script: String,
        script_root: String,
        overlay_roots: Vec<String>,
        text_encoding: String,
        font_priority: bool,
        key_source: &'static str,
    }

    impl WebEngineHooks for N2SystemHooks {
        const CORE_ID: &'static str = "n2system";
        // Capture full-resolution pre-interrupt gameplay snapshots (`surface: 0`
        // from `Save(slot > 0)`'s `begin_prefix_capture`) so uploaded Retrom
        // platform save screenshots show gameplay rather than the Save UI or
        // transient QuickSave toast overlays.
        const SAVE_CAPTURE_SURFACE: Option<u32> = Some(0);

        fn extra_diagnostics(
            &self,
            native: &serde_json::Value,
        ) -> serde_json::Map<String, serde_json::Value> {
            let mut map = serde_json::Map::new();
            map.insert("archiveCount".into(), serde_json::json!(self.archive_count));
            map.insert("archiveEntries".into(), serde_json::json!(self.entry_count));
            map.insert("entryScript".into(), serde_json::json!(self.entry_script));
            map.insert("scriptRoot".into(), serde_json::json!(self.script_root));
            map.insert("overlayRoots".into(), serde_json::json!(self.overlay_roots));
            map.insert("textEncoding".into(), serde_json::json!(self.text_encoding));
            map.insert("fontPriority".into(), serde_json::json!(self.font_priority));
            map.insert("keySource".into(), serde_json::json!(self.key_source));
            map.insert("vmPrepared".into(), native["prepared"].clone());
            map.insert("vmThreads".into(), native["threads"].clone());
            map.insert("vmEntities".into(), native["entities"].clone());
            map.insert(
                "vmExecutedInstructions".into(),
                native["executed_instructions"].clone(),
            );
            map.insert("vmError".into(), native["error"].clone());
            map
        }
    }

    #[wasm_bindgen]
    pub struct N2SystemWebEngine {
        core: WebSessionCore<N2SystemHooks>,
    }

    #[wasm_bindgen]
    impl N2SystemWebEngine {
        /// Create an N2System web engine bound to an `OffscreenCanvas`.
        #[wasm_bindgen(js_name = create)]
        pub async fn create(
            canvas: OffscreenCanvas,
            config_json: &str,
            files_js: js_sys::Array,
            initial_saves_js: js_sys::Array,
            default_font: Vec<u8>,
            overlay_font: Option<Vec<u8>>,
            text_hook: Option<Vec<u8>>,
        ) -> std::result::Result<N2SystemWebEngine, JsValue> {
            install_panic_hook("N2System");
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

    impl N2SystemWebEngine {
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
            let has_overlay_font = overlay_font.as_ref().is_some_and(|b| !b.is_empty());

            let config: LaunchConfig = if config_json.trim().is_empty() {
                LaunchConfig::default()
            } else {
                serde_json::from_str(config_json).context("parse N2System launch config")?
            };

            let table = host_files_from_js(files_js, "N2System")?;
            let initial_saves = initial_saves_from_js(initial_saves_js)?;

            let DetectedN2System {
                project,
                storage,
                canvas: logical_canvas,
                archive_count,
                entry_count,
                entry_script,
                script_root,
                overlay_roots,
                text_encoding,
                font_priority,
                key_source,
                loose_fonts,
                packed_fonts,
            } = detect_and_mount(
                &table,
                &config,
                initial_saves,
                None,
                has_overlay_font,
                text_hook_font_priority,
            )?;

            let mut registry = AdapterRegistry::default();
            crysirror_n2system::adapter::register_with_text_hook(&mut registry, text_hook)?;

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
                text_hook_font_priority: font_priority,
                text_hook_ext_cjk,
                hooks: N2SystemHooks {
                    archive_count,
                    entry_count,
                    entry_script,
                    script_root,
                    overlay_roots,
                    text_encoding,
                    font_priority,
                    key_source,
                },
            })
            .await?;

            Ok(Self { core })
        }
    }
}

#[cfg(target_arch = "wasm32")]
pub use web_engine::N2SystemWebEngine;

#[cfg(test)]
mod tests {
    use crate::detect::{
        LaunchConfig, detect_and_mount, infer_bank_prefix, ntfs_archive_sort_key,
    };
    use crysirror_core::{
        path::{Mount, VfsPath},
        service::{ClientStorage, InputFrame, MemoryAssetReader},
        state::ClientId,
    };
    use crysirror_retrom_web::storage::{HostFile, HostFileTable};
    use std::sync::Arc;

    fn host_file(path: &str, bytes: Vec<u8>) -> HostFile {
        let size = bytes.len() as u64;
        HostFile {
            path: path.to_owned(),
            size,
            reader: Arc::new(MemoryAssetReader(Arc::from(bytes))),
        }
    }

    fn make_npa(
        entries: &[(&[u8], &[u8])],
        k1: u32,
        k2: u32,
        enc: Option<(u8, &[u8; 256])>,
    ) -> Vec<u8> {
        let nk = k1.wrapping_mul(k2);
        let mut table = Vec::new();
        let mut payloads = Vec::new();
        let inv_e = enc.map(|(_, e_table)| {
            let mut inv = [0u8; 256];
            for (i, &v) in e_table.iter().enumerate() {
                inv[v as usize] = i as u8;
            }
            inv
        });

        for (i, &(name, plain)) in entries.iter().enumerate() {
            let mut body = plain.to_vec();
            if let (Some((dk_byte, _)), Some(inv)) = (enc, inv_e) {
                let name_sum: u32 = name.iter().map(|&b| u32::from(b)).sum();
                let k = (u32::from(dk_byte)
                    .wrapping_sub(name_sum)
                    .wrapping_mul(name.len() as u32)
                    .wrapping_add(nk)
                    .wrapping_mul(plain.len() as u32)
                    & 0xff) as u8;
                for (p, b) in body.iter_mut().take(0x1000 + name.len()).enumerate() {
                    *b = inv[b.wrapping_add(k).wrapping_add(p as u8) as usize];
                }
            }
            let enc_name: Vec<u8> = name
                .iter()
                .enumerate()
                .map(|(j, &b)| {
                    let key = (j as u32)
                        .wrapping_mul(0xfc)
                        .wrapping_sub(nk >> 24)
                        .wrapping_sub(nk >> 16)
                        .wrapping_sub(nk >> 8)
                        .wrapping_sub(nk & 255)
                        .wrapping_sub((i >> 24) as u32)
                        .wrapping_sub((i >> 16) as u32)
                        .wrapping_sub((i >> 8) as u32)
                        .wrapping_sub(i as u32);
                    b.wrapping_sub(key as u8)
                })
                .collect();
            table.extend_from_slice(&(enc_name.len() as u32).to_le_bytes());
            table.extend_from_slice(&enc_name);
            table.push(2);
            table.extend_from_slice(&(i as u32).to_le_bytes());
            table.extend_from_slice(&(payloads.len() as u32).to_le_bytes());
            table.extend_from_slice(&(body.len() as u32).to_le_bytes());
            table.extend_from_slice(&(plain.len() as u32).to_le_bytes());
            payloads.extend_from_slice(&body);
        }

        let mut out = Vec::new();
        out.extend_from_slice(b"NPA\x01\0\0\0");
        out.extend_from_slice(&k1.to_le_bytes());
        out.extend_from_slice(&k2.to_le_bytes());
        out.push(0); // uncompressed
        out.push(u8::from(enc.is_some()));
        out.extend_from_slice(&(entries.len() as u32).to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&(entries.len() as u32).to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&(table.len() as u32).to_le_bytes());
        out.extend_from_slice(&table);
        out.extend_from_slice(&payloads);
        out
    }

    fn build_synthetic_pe(rounds: u8, do_not: bool, data_key: u32) -> (Vec<u8>, [u8; 256]) {
        let mut f_table = [0u8; 256];
        for (i, slot) in f_table.iter_mut().enumerate() {
            *slot = (i as u8).wrapping_mul(5).wrapping_add(11);
        }
        let mut d_table = [0u8; 256];
        for (i, &v) in f_table.iter().enumerate() {
            d_table[v as usize] = i as u8;
        }
        let mut e_table = [0u8; 256];
        for x in 0..256usize {
            let mut v = x as u8;
            for _ in 0..rounds {
                v = d_table[v as usize];
            }
            if do_not {
                v = !v;
            }
            e_table[x] = v;
        }

        let image_base = 0x0040_0000u32;
        let data_va = image_base + 0x2000;
        let bss_va = image_base + 0x3000;

        let mut pe = vec![0u8; 0x1400];
        pe[0..4].copy_from_slice(b"MZ\x90\x00");
        pe[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes());
        pe[0x80..0x84].copy_from_slice(b"PE\0\0");
        pe[0x84..0x86].copy_from_slice(&0x14cu16.to_le_bytes());
        pe[0x86..0x88].copy_from_slice(&2u16.to_le_bytes());
        pe[0x94..0x96].copy_from_slice(&0xe0u16.to_le_bytes());
        let opt = 0x80 + 24;
        pe[opt + 28..opt + 32].copy_from_slice(&image_base.to_le_bytes());
        let sec = opt + 0xe0;
        pe[sec..sec + 5].copy_from_slice(b".text");
        pe[sec + 8..sec + 12].copy_from_slice(&0x800u32.to_le_bytes());
        pe[sec + 12..sec + 16].copy_from_slice(&0x1000u32.to_le_bytes());
        pe[sec + 16..sec + 20].copy_from_slice(&0x800u32.to_le_bytes());
        pe[sec + 20..sec + 24].copy_from_slice(&0x400u32.to_le_bytes());
        let sec2 = sec + 40;
        pe[sec2..sec2 + 5].copy_from_slice(b".data");
        pe[sec2 + 8..sec2 + 12].copy_from_slice(&0x400u32.to_le_bytes());
        pe[sec2 + 12..sec2 + 16].copy_from_slice(&0x2000u32.to_le_bytes());
        pe[sec2 + 16..sec2 + 20].copy_from_slice(&0x400u32.to_le_bytes());
        pe[sec2 + 20..sec2 + 24].copy_from_slice(&0xc00u32.to_le_bytes());
        pe[0xc00..0xd00].copy_from_slice(&f_table);

        let mut t = Vec::new();
        t.extend_from_slice(b"\x0f\xb6\x91");
        t.extend_from_slice(&data_va.to_le_bytes());
        t.extend_from_slice(&[0x90; 8]);
        t.extend_from_slice(b"\x3d\x00\x01\x00\x00");
        t.extend_from_slice(&[0x90; 4]);
        t.extend_from_slice(b"\x88\x88");
        t.extend_from_slice(&bss_va.to_le_bytes());
        t.extend_from_slice(b"\x0f\xb6\x14\x38");
        for _ in 0..rounds {
            t.extend_from_slice(b"\x0f\xb6\x92");
            t.extend_from_slice(&bss_va.to_le_bytes());
        }
        if do_not {
            t.extend_from_slice(b"\xf6\xd2");
        }
        t.extend_from_slice(b"\x2a\xd3\x2a\xd0");
        let call_pos = t.len();
        let target_pos = 0x200usize;
        let rel = (target_pos as i32) - (call_pos as i32 + 5);
        t.push(0xe8);
        t.extend_from_slice(&rel.to_le_bytes());
        t.extend_from_slice(b"\x81\xc2\x00\x10\x00\x00");
        t.resize(target_pos, 0x90);
        t.push(0xba);
        t.extend_from_slice(&data_key.to_le_bytes());
        t.extend_from_slice(b"\x2b\xd0\x0f\xaf\xc2\xc3");
        pe[0x400..0x400 + t.len()].copy_from_slice(&t);
        (pe, e_table)
    }

    #[test]
    fn infers_bank_prefixes_and_ntfs_ascii_sort_order() {
        assert_eq!(infer_bank_prefix("cg.npa"), "cg");
        assert_eq!(infer_bank_prefix("cg-1.npa"), "cg");
        assert_eq!(infer_bank_prefix("cg-out.npa"), "cg");
        assert_eq!(infer_bank_prefix("cg-patch.npa"), "cg");
        assert_eq!(infer_bank_prefix("cg2.npa"), "cg");
        assert_eq!(infer_bank_prefix("nss-1.npa"), "nss");
        assert_eq!(infer_bank_prefix("system-1.npa"), "system");
        assert_eq!(infer_bank_prefix("voice2.npa"), "voice");
        assert_eq!(infer_bank_prefix("ex-out.npa"), "ex");

        let mut names = vec!["cg2.npa", "cg.npa", "cg-patch.npa", "cg-1.npa", "cg1.npa"];
        names.sort_by_key(|n| ntfs_archive_sort_key(n));
        assert_eq!(
            names,
            vec!["cg-1.npa", "cg-patch.npa", "cg.npa", "cg1.npa", "cg2.npa"]
        );
    }

    #[test]
    fn mounts_encrypted_multi_npa_via_tier1_pe_respects_ntfs_patch_overlay_and_boots_vm() {
        let (pe, e_table) = build_synthetic_pe(3, true, 0x1234_5678);
        let dk = 0x78u8;

        let mut ini_base = Vec::new();
        ini_base.extend_from_slice(&encoding_rs::SHIFT_JIS.encode("[スクリプト]\r\nstart=nss/0_boot.nss\r\n[ボイス]\r\npath=voice\r\n").0);
        let mut ini_patch = Vec::new();
        ini_patch.extend_from_slice(&encoding_rs::SHIFT_JIS.encode("[スクリプト]\r\nstart=nss/0_boot.nss\r\n[フォント]\r\nface=").0);
        ini_patch.extend_from_slice(&encoding_rs::GB18030.encode("黑体\r\n").0);

        let boot_base = b"chapter main {\r\n  CreateColor(\"BG\", 100, 0, 0, 800, 600, \"#000000\");\r\n  Wait(16);\r\n}\r\n";
        let boot_patch = b"chapter main {\r\n  CreateColor(\"BG\", 100, 0, 0, 1024, 576, \"#112233\");\r\n  Wait(16);\r\n}\r\n";
        let overlay_script = b"chapter main {\r\n  CreateColor(\"BG\", 100, 0, 0, 1024, 576, \"#223344\");\r\n  Wait(16);\r\n}\r\n";

        let nss_base = make_npa(&[(b"0_boot.nss", boot_base)], 11, 13, Some((dk, &e_table)));
        let nss_patch = make_npa(&[(b"0_boot.nss", boot_patch)], 17, 19, Some((dk, &e_table)));
        let sys_base = make_npa(&[(b"system.ini", &ini_base)], 23, 29, Some((dk, &e_table)));
        let sys_patch = make_npa(&[(b"system.ini", &ini_patch)], 31, 37, Some((dk, &e_table)));

        let table = HostFileTable::new(vec![
            host_file("game.exe", pe),
            host_file("nss.npa", nss_base),
            host_file("nss-1.npa", nss_patch),
            host_file("system.npa", sys_base),
            host_file("system-1.npa", sys_patch),
            host_file(".retrom/manifest.json", b"{}".to_vec()),
            host_file(".retrom/patches/cn/nss/0_boot.nss", overlay_script.to_vec()),
            host_file(".retrom/patches/inactive/nss/0_boot.nss", b"broken".to_vec()),
        ]);

        // 1. Base launch (no overlay): `nss-1.npa` shadows `nss.npa` -> 1024x576, `.retrom/` isolated!
        let base_det = detect_and_mount(&table, &LaunchConfig::default(), vec![], None, false, false)
            .expect("base detect_and_mount");
        assert_eq!(base_det.canvas, [1024, 576]);
        assert_eq!(base_det.archive_count, 4);
        assert_eq!(base_det.key_source, "pe_disasm");
        assert!(base_det.font_priority, "GBK system.ini font face should enable CJK font priority");
        assert_eq!(
            base_det
                .storage
                .read(&VfsPath::new(Mount::Asset, "nss/0_boot.nss").unwrap())
                .unwrap(),
            boot_patch
        );
        assert!(!base_det
            .storage
            .exists(&VfsPath::new(Mount::Asset, ".retrom/manifest.json").unwrap()));

        // 2. Patched launch: active overlay shadows `nss-1.npa` cleanly and boots real N2SystemVm!
        let cfg = LaunchConfig {
            text_encoding: Some("gbk".into()),
            overlay_roots: vec![".retrom/patches/cn".into()],
            ..Default::default()
        };
        let patched = detect_and_mount(&table, &cfg, vec![], None, false, false)
            .expect("overlay detect_and_mount");
        assert_eq!(
            patched
                .storage
                .read(&VfsPath::new(Mount::Asset, "nss/0_boot.nss").unwrap())
                .unwrap(),
            overlay_script
        );

        let mut registry = crysirror_runtime::AdapterRegistry::default();
        crysirror_n2system::adapter::register_with_text_hook(&mut registry, None).unwrap();
        let mut clients: std::collections::BTreeMap<ClientId, Arc<dyn ClientStorage>> =
            std::collections::BTreeMap::new();
        clients.insert(ClientId(1), patched.storage.clone());
        let mut runtime = crysirror_runtime::Runtime::with_storage(
            patched.project,
            patched.storage,
            clients,
            registry,
        )
        .expect("construct N2System Runtime");
        for _ in 0..10 {
            runtime.tick_control(16, InputFrame::default()).unwrap();
        }
    }

    #[test]
    fn rejects_first_gen_nitroplus_arcv_pk2_and_validates_text_hook_fail_fast() {
        let mut fake_pk2 = b"ARCV".to_vec();
        fake_pk2.resize(64, 0);
        let table = HostFileTable::new(vec![
            host_file("SCRIPT.PK2", fake_pk2.clone()),
            host_file("IMAGE.PK2", fake_pk2),
        ]);
        let err = detect_and_mount(&table, &LaunchConfig::default(), vec![], None, false, false)
            .err()
            .expect("ARCV PK2 must be rejected");
        assert!(
            format!("{err:#}").contains("N2SYSTEM_NO_PROJECT_FOUND"),
            "unexpected error: {err:#}"
        );

        assert!(crate::parse_optional_text_hook(None).unwrap().is_none());
        let hook_err = crate::parse_optional_text_hook(Some(b"INVALID"))
            .expect_err("malformed text hook must fail fast")
            .to_string();
        assert!(hook_err.contains("N2SYSTEM_TEXT_HOOK_INVALID"), "got: {hook_err}");
    }
}

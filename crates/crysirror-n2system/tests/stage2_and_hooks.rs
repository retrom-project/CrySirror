// SPDX-License-Identifier: MPL-2.0
//! End-to-end integration tests for N2System Wave 1A + 1B:
//! - ADR 0104 Stage 2 Save/Restore with interactive & runtime-generated entities
//! - Non-fatal `Save(0)` with non-CP932 global flags & multi-encoding `WriteFile`/`ReadFile`
//! - Tolerant font resolution & `font_priority`
//! - `RTXTTHK1` TextHook interception preserving N2System XML markup + diagnostics
//! - `pe_keys::infer_canvas_from_source` & `resource::resolve_with_voice`

use crysirror_n2system::{pe_keys, resource, source::Source};

#[test]
fn infer_canvas_and_resource_decoding_and_voice_resolution() {
    // 1. Canvas inference from 16:9 0_boot.nss style script (no width/height in system.ini)
    let boot = r#"
chapter main
{
    CreateWindow("title_win", 10000, 0, 0, 1024, 576, false);
    CreateColor("bg1", 150, 0, 0, 1024, 576, "BLACK");
    CreateColor("bg2", 150, 0, 0, 1024, 576, "WHITE");
    CreateColor("extra", 10, 0, 0, 1024, 768, "BLACK");
}
"#;
    let parsed = Source::parse(boot).expect("parse 0_boot");
    assert_eq!(pe_keys::infer_canvas_from_source(&parsed), Some([1024, 576]));

    // 2. Trailing \x00 / \x1a stripping vs genuine interior binary rejection
    let mut sjis_with_nul = encoding_rs::SHIFT_JIS
        .encode("chapter main { $a = 1; }\r\n")
        .0
        .into_owned();
    sjis_with_nul.extend_from_slice(&[0x00, 0x00, 0x1a]);
    let decoded = resource::decode(&sjis_with_nul, "auto").expect("strip trailing NUL/EOF");
    assert!(decoded.contains("chapter main"));

    let binary_blob = b"chapter main\0\0\x01\x02binary payload";
    assert!(
        resource::decode(binary_blob, "auto").is_err(),
        "interior NUL binary blob must be rejected"
    );

    // 3. Multi-encoding decode & encode round-trip (shift-jis, gbk, utf-8, auto)
    let cn_text = "你好，这是简体中文测试！";
    let gbk_bytes = encoding_rs::GB18030.encode(cn_text).0.into_owned();
    assert_eq!(resource::decode(&gbk_bytes, "auto").unwrap(), cn_text);
    assert_eq!(resource::decode(&gbk_bytes, "gbk").unwrap(), cn_text);
    let encoded_sjis_fallback = resource::encode(cn_text, "shift-jis").unwrap();
    assert_eq!(
        resource::decode(&encoded_sjis_fallback, "shift-jis").unwrap(),
        cn_text
    );
    let encoded_gbk = resource::encode(cn_text, "gbk").unwrap();
    assert_eq!(resource::decode(&encoded_gbk, "gbk").unwrap(), cn_text);

    // 4. Cross-codepage GBK<->SJIS, [ボイス] prefix, voice_path, and cg/<->ex/ resolution
    let mut catalog = resource::Catalog::default();
    let sjis_name = encoding_rs::SHIFT_JIS.encode("日本語").0.into_owned();
    let mojibake_gbk = encoding_rs::GB18030.decode(&sjis_name).0.into_owned();
    for entry in [
        "voice/ch01/v001.ogg".to_string(),
        "ex/special_bg.png".to_string(),
        format!("cg/{mojibake_gbk}.png"),
    ] {
        let key = resource::asset_key(&entry).unwrap();
        catalog.insert(key, entry);
    }

    assert_eq!(
        resource::resolve_with_voice(&catalog, "[ボイス]ch01/v001", Some("voice/")).unwrap(),
        "voice/ch01/v001.ogg"
    );
    assert_eq!(
        resource::resolve_with_voice(&catalog, "cg/special_bg.png", None).unwrap(),
        "ex/special_bg.png"
    );
    assert_eq!(
        resource::resolve_with_voice(&catalog, "cg/日本語.png", None).unwrap(),
        format!("cg/{mojibake_gbk}.png")
    );
}

#[cfg(feature = "runtime")]
mod runtime_tests {
    use anyhow::Result;
    use crysirror_core::{
        path::{Mount, VfsPath},
        service::{
            FontLoadSource, FontLoadSpec, FontLoadState, HostServices, InputFrame, buttons,
        },
        state::ClientId,
    };
    use crysirror_n2system::{register, register_with_text_hook, resource};
    use crysirror_runtime::{AdapterRegistry, Project, Runtime};
    use crysirror_translation::retrom_text_hook::{
        RetromTextHook, TEXT_HOOK_FLAG_EXT_CJK, TEXT_HOOK_FLAG_FONT_PRIORITY, TEXT_HOOK_MAGIC,
        TEXT_HOOK_VERSION,
    };
    use serde_json::{Value as Json, json};
    use std::{
        fs,
        path::{Path, PathBuf},
        sync::{
            Arc,
            atomic::{AtomicU64, Ordering},
        },
        time::{Duration, Instant},
    };

    static DIR_COUNTER: AtomicU64 = AtomicU64::new(1);

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(label: &str) -> Self {
            let id = DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "crysirror-n2system-{label}-{}-{id}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// Minimal precomputed TVP coverage face covering ASCII + all BMP characters
    /// passed in `extra_chars`, so tests need zero OS/system fonts.
    fn precomputed_font_fixture(extra_chars: &str) -> Arc<[u8]> {
        let mut codes: Vec<u16> = (0x20u16..=0x7Eu16).collect();
        for ch in extra_chars.chars() {
            let cp = ch as u32;
            if (1..=0xFFFF).contains(&cp) {
                codes.push(cp as u16);
            }
        }
        codes.sort_unstable();
        codes.dedup();
        let count = codes.len() as u32;
        let chars_off = 36u32;
        let records_off = chars_off + count * 2;
        let data_off = records_off + count * 20;
        let mut b = b"TVP pre-rendered font\x1a".to_vec();
        b.extend([1, 2]);
        b.extend(count.to_le_bytes());
        b.extend(chars_off.to_le_bytes());
        b.extend(records_off.to_le_bytes());
        for code in &codes {
            b.extend(code.to_le_bytes());
        }
        for _ in &codes {
            b.extend(data_off.to_le_bytes());
            for v in [2i16, 2, -1, 2, 3, 0, 4, 0] {
                b.extend(v.to_le_bytes());
            }
        }
        b.extend([32, 0x43]);
        b.into()
    }

    fn install_test_font(rt: &mut Runtime, logical_name: &str, extra_chars: &str) -> String {
        let lib = rt.host.font_library(ClientId(1)).expect("font library");
        let job = lib
            .begin(FontLoadSpec {
                name: logical_name.into(),
                source: FontLoadSource::PrecomputedBytes {
                    bytes: precomputed_font_fixture(extra_chars),
                    pixel_size: 24,
                },
                face_index: 0,
            })
            .expect("begin test font load");
        let deadline = Instant::now() + Duration::from_secs(5);
        let info = loop {
            match lib.status(job).expect("font status") {
                FontLoadState::Ready(info) => break info,
                FontLoadState::Failed(err) => panic!("test font load failed: {err:?}"),
                FontLoadState::Pending => {
                    assert!(Instant::now() < deadline, "test font load timed out");
                    std::thread::yield_now();
                }
            }
        };
        lib.release_job(job).expect("release font job");
        info.alias
    }

    fn write_tiny_png(path: &Path) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create png parent");
        }
        // Valid 4x4 opaque RGBA PNG
        let surface = crysirror_image::ImageSurface {
            width: 4,
            height: 4,
            rgba: vec![200u8; 4 * 4 * 4],
        };
        let png = crysirror_image::encode_png(&surface).expect("encode 4x4 png");
        fs::write(path, png).expect("write tiny png");
    }

    fn build_rtxtthk1(
        flags: u32,
        speakers: &[(&str, &str)],
        by_id: &[(&str, &str)],
        by_text: &[(&str, &str)],
    ) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(TEXT_HOOK_MAGIC);
        out.extend_from_slice(&TEXT_HOOK_VERSION.to_le_bytes());
        out.extend_from_slice(&flags.to_le_bytes());
        for section in [speakers, by_id, by_text] {
            out.extend_from_slice(&(section.len() as u32).to_le_bytes());
            for &(k, v) in section {
                out.extend_from_slice(&(k.len() as u32).to_le_bytes());
                out.extend_from_slice(k.as_bytes());
                out.extend_from_slice(&(v.len() as u32).to_le_bytes());
                out.extend_from_slice(v.as_bytes());
            }
        }
        out
    }

    fn make_project(config: Json) -> Project {
        serde_json::from_value(json!({
            "schema": 2,
            "name": "n2system-test",
            "content_revision": "1",
            "canvas": [800, 600],
            "assets": "assets",
            "clients": [{
                "name": "main",
                "adapter": "n2system",
                "game": "test-n2",
                "config": config
            }]
        }))
        .expect("project json")
    }

    fn settle_and_run(rt: &mut Runtime, max_frames: usize, confirm_dialogs: bool) -> Result<()> {
        rt.set_canvas_image_presenter(true);
        for frame in 0..max_frames {
            let mut input = InputFrame::default();
            if confirm_dialogs && frame % 4 == 2 {
                input.buttons_down = buttons::ENTER;
                input.buttons_pressed = buttons::ENTER;
            }
            rt.tick(16, input)?;
            rt.prepare_canvas_images(|request, _| {
                let [w, h] = request.size;
                Ok(Some(Arc::new(crysirror_core::service::MemoryAssetReader(
                    Arc::from(vec![180u8; (w * h * 4) as usize]),
                ))))
            })?;
            if rt.all_halted() {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        Ok(())
    }

    fn diagnostics_json(rt: &Runtime) -> Json {
        let bytes = rt
            .session_native_diagnostics()
            .expect("native diagnostics bytes");
        serde_json::from_slice(&bytes).expect("diagnostics json")
    }

    #[test]
    fn stage2_save_restore_round_trip_with_interactive_and_runtime_entities() {
        let temp = TempDir::new("stage2-save");
        let assets = temp.path().join("assets");
        let writable = temp.path().join("writable");
        fs::create_dir_all(assets.join("nss")).unwrap();
        write_tiny_png(&assets.join("cg/knob.png"));
        write_tiny_png(&assets.join("cg/bg.png"));

        let script = r#"
chapter main
{
    $state = 42;
    $msg = "before_save";
    #saved_once = 0;

    // Exercise Stage 2 interactive & runtime-generated entities + Wave 1B arities
    CreateColor("bg_col", 10, 0, 0, 800, 600, "BLACK");
    CreateTexture("bg_tex", 20, 0, 0, "cg/bg.png");
    CreateScrollbar("sb", 50, 10, 20, 10, 200, 0, VERTICAL, "cg/knob.png");
    SetScrollbar("sb", 50);
    Request("sb", Increment);

    CreateCamera("cam", 0, 0, 100);
    MoveCamera("cam", 0, 10, 20, 100, null, false);

    // 2-arg, swapped 5-arg, and standard 6-arg SetBlur (left active for Save(1))
    SetBlur("bg_tex", false);
    SetBlur("bg_tex", 3, true, 500, 30);
    SetBlur("bg_tex", true, 4, 500, 50, false);

    // Backlog + Shake + Shade (case-insensitive & typo) + Effects (Plain + Rain + Lens)
    CreateBacklog("bl", 60, 20, 20, 400, 200);
    SetBacklog("entry_one");
    SetBacklog("entry_two", "voice_01", "speaker_a");
    Shake("bg_tex", 500, 4, 4, 0, 0, 100, null, false);
    SetShade("bg_tex", MEIDUM);
    CreateEffect("fx_plain", 40, 0, 0, 64, 64, "Plain");
    CreateEffect("fx_rain", 41, 0, 0, 64, 64, "Rain");
    CreateEffect("fx_lens", 42, 0, 0, 64, 64, "Lens");
    WaitZoom("bg_tex");

    // SetAssoc + 1-arg VariableValue + cut/call_cut
    $arr = 0;
    SetAssoc($arr, "k1", 7);
    $vval = VariableValue($state);
    call_cut sub_mark;

    // Save slot 1 while ALL Stage 2 entities + captured bitmaps are live!
    Save(1);

    if (ReadFile("did_load_1.txt") != "1") {
        WriteFile("did_load_1.txt", "1");
        $state = 999;
        $msg = "mutated_after_save";
        Delete("cam");
        Delete("sb");
        Load(1);
    }

    // After Load(1) resumes here, $state, $msg, $vval, $cut_hit, and all Stage 2
    // entities are restored! Now verify persistent CreateSurface via Save(2) -> Load(2)!
    Delete("fx_plain");
    Delete("fx_lens");
    CreateSurface("surf", 30, 0, 0, 64, 64);
    Save(2);
    if (ReadFile("did_load_2.txt") != "1") {
        WriteFile("did_load_2.txt", "1");
        $state = 777;
        Delete("surf");
        Load(2);
    }
    WriteFile("verify_restore.txt", String("%d|%s|%d|%d", $state, $msg, $vval, $cut_hit));
}

cut sub_mark
{
    $cut_hit = 123;
}
"#;
        // Write with UTF-8 BOM so main.nss itself parses cleanly under encoding="shift-jis",
        // while Save(0) and WriteFile/ReadFile execute under the shift-jis profile.
        fs::write(assets.join("nss/main.nss"), format!("\u{FEFF}{script}")).unwrap();

        let mut registry = AdapterRegistry::default();
        register(&mut registry).unwrap();
        let project = make_project(json!({
            "entry": "main.nss",
            "script_root": "nss",
            "encoding": "utf-8",
            "canvas": [800, 600],
            "font": "default",
            "platform": 100
        }));
        let mut rt = Runtime::with_asset_root(project, &assets, &writable, registry).unwrap();
        install_test_font(&mut rt, "default", "");

        settle_and_run(&mut rt, 250, false).expect("stage2 save/load run");
        let diag = diagnostics_json(&rt);
        assert!(
            diag["error"].is_null(),
            "unexpected VM error: {}",
            diag["error"]
        );
        assert!(
            rt.all_halted(),
            "VM did not halt after Stage 2 Save(1)->Load(1); diag={diag}"
        );

        let storage = rt.host.storage(ClientId(1)).unwrap();
        // Verify canonical ADR 0104 slot 1 checkpoint contents
        let slot_path = VfsPath::new(Mount::Save, "n2system-v1/slots/0001.json").unwrap();
        let slot_bytes = crysirror_resource::read_all(
            storage.open_read(&slot_path).expect("slot 1 json").as_ref(),
            16 * 1024 * 1024,
        )
        .unwrap();
        let slot_json: Json = serde_json::from_slice(&slot_bytes).unwrap();
        assert_eq!(slot_json["format"], "n2system-slot");
        assert_eq!(slot_json["schema"], 1);
        assert_eq!(slot_json["slot"], 1);
        assert!(!slot_json["scrollbars"].as_object().unwrap().is_empty());
        assert!(!slot_json["cameras"].as_object().unwrap().is_empty());
        assert!(!slot_json["blurs"].as_object().unwrap().is_empty());
        assert!(!slot_json["backlogs"].as_object().unwrap().is_empty());
        assert!(!slot_json["shakes"].as_object().unwrap().is_empty());
        assert!(!slot_json["effects"].as_object().unwrap().is_empty());
        assert!(!slot_json["lenses"].as_object().unwrap().is_empty());
        assert!(!slot_json["particles"].as_object().unwrap().is_empty());
        assert!(!slot_json["shades"].as_object().unwrap().is_empty());

        // Verify slot 2 checkpoint persisted persistent render surfaces too
        let slot2_path = VfsPath::new(Mount::Save, "n2system-v1/slots/0002.json").unwrap();
        let slot2_bytes = crysirror_resource::read_all(
            storage.open_read(&slot2_path).expect("slot 2 json").as_ref(),
            16 * 1024 * 1024,
        )
        .unwrap();
        let slot2_json: Json = serde_json::from_slice(&slot2_bytes).unwrap();
        assert!(!slot2_json["surfaces"].as_object().unwrap().is_empty());

        // Also verify Save(1) captured & persisted a thumbnail under n2system-v1/0001/thum.npf
        assert!(
            storage
                .metadata(Mount::Save, "n2system-v1/0001/thum.npf")
                .unwrap()
                .is_some(),
            "Save(1) should persist save thumbnail n2system-v1/0001/thum.npf"
        );

        // Verify restored VM values written after Load(1) resumed
        let verify_path = VfsPath::new(Mount::Save, "verify_restore.txt").unwrap();
        let verify_bytes = crysirror_resource::read_all(
            storage.open_read(&verify_path).expect("verify_restore.txt").as_ref(),
            64 * 1024,
        )
        .unwrap();
        let verify_text = resource::decode(&verify_bytes, "auto").unwrap();
        assert_eq!(verify_text.trim(), "42|before_save|42|123");
    }

    #[test]
    fn non_fatal_common_save_and_multi_encoding_storage_round_trip() {
        let temp = TempDir::new("common-save-cn");
        let assets = temp.path().join("assets");
        let writable = temp.path().join("writable");
        fs::create_dir_all(assets.join("nss")).unwrap();

        let script = r#"
chapter main
{
    if (#persisted_cn == "") {
        // First Save(0) with CP932-encodable flag creates native common/val.npf
        #ascii_flag = "ok";
        Save(0);
        // Second Save(0) adds a non-CP932 Simplified Chinese flag: must persist
        // canonical n2system-v1/common.json without failing and remove stale val.npf
        #persisted_cn = "简体中文全局标志";
        Save(0);
        // 2-arg WriteFile with Chinese text even under shift-jis encoding profile
        WriteFile("note.txt", "两参数写入简体中文");
        $read_back = ReadFile("note.txt");
        WriteFile("echo.txt", $read_back);
    } else {
        WriteFile("reloaded.txt", #persisted_cn);
    }
}
"#;
        // Write with UTF-8 BOM so main.nss itself parses cleanly under encoding="shift-jis",
        // while Save(0) and WriteFile/ReadFile execute under the shift-jis profile.
        fs::write(assets.join("nss/main.nss"), format!("\u{FEFF}{script}")).unwrap();

        // Session 1: write non-CP932 global flag via Save(0) under shift-jis profile
        {
            let mut registry = AdapterRegistry::default();
            register(&mut registry).unwrap();
            let project = make_project(json!({
                "entry": "main.nss",
                "script_root": "nss",
                "encoding": "shift-jis",
                "canvas": [800, 600],
                "font": "default",
                "platform": 100
            }));
            let mut rt = Runtime::with_asset_root(project, &assets, &writable, registry).unwrap();
            install_test_font(&mut rt, "default", "");

            let storage = rt.host.storage(ClientId(1)).unwrap();
            settle_and_run(&mut rt, 200, false).expect("session 1");
            let diag = diagnostics_json(&rt);
            assert!(diag["error"].is_null(), "Save(0) must not fail on CN flags: {diag}");
            assert!(rt.all_halted());

            assert!(
                storage.metadata(Mount::Save, "n2system-v1/common.json").unwrap().is_some(),
                "canonical common.json must exist"
            );
            assert!(
                storage.metadata(Mount::Save, "common/val.npf").unwrap().is_none(),
                "stale common/val.npf must be removed when CP932 NPF encoding fails"
            );

            let echo_path = VfsPath::new(Mount::Save, "echo.txt").unwrap();
            let echo_bytes = crysirror_resource::read_all(
                storage.open_read(&echo_path).unwrap().as_ref(),
                64 * 1024,
            )
            .unwrap();
            assert_eq!(
                resource::decode(&echo_bytes, "auto").unwrap().trim(),
                "两参数写入简体中文"
            );
        }

        // Session 2: fresh Runtime restores #persisted_cn cleanly from n2system-v1/common.json
        {
            let mut registry = AdapterRegistry::default();
            register(&mut registry).unwrap();
            let project = make_project(json!({
                "entry": "main.nss",
                "script_root": "nss",
                "encoding": "auto",
                "canvas": [800, 600],
                "font": "default",
                "platform": 100
            }));
            let mut rt = Runtime::with_asset_root(project, &assets, &writable, registry).unwrap();
            install_test_font(&mut rt, "default", "");

            settle_and_run(&mut rt, 200, false).expect("session 2");
            let diag = diagnostics_json(&rt);
            assert!(diag["error"].is_null(), "session 2 error: {diag}");
            assert!(rt.all_halted());

            let storage = rt.host.storage(ClientId(1)).unwrap();
            let reloaded_path = VfsPath::new(Mount::Save, "reloaded.txt").unwrap();
            let reloaded_bytes = crysirror_resource::read_all(
                storage.open_read(&reloaded_path).unwrap().as_ref(),
                64 * 1024,
            )
            .unwrap();
            assert_eq!(
                resource::decode(&reloaded_bytes, "auto").unwrap().trim(),
                "简体中文全局标志"
            );
        }
    }

    #[test]
    fn tolerant_font_resolution_and_font_priority() {
        let temp = TempDir::new("font-fallback");
        let assets = temp.path().join("assets");
        let writable = temp.path().join("writable");
        fs::create_dir_all(assets.join("nss")).unwrap();

        let script = r#"
chapter main
{
    // Uninstalled JP/CN/Windows font names and vertical '@' prefix must not bail
    SetFont("Uninstalled Windows Gothic", 24, #FFFFFF, #000000, 500, AROUND);
    SetFont("@黑体", 24, #FFFFFF, #000000, 700, NONE);
    SetFont("game_jp", 24, #FFFFFF, #000000, 500, AROUND);
    LoadFont("fc_main", "ＭＳ ゴシック", 24, #FFFFFF, #000000, "NORMAL", "AROUND", "ABC");
    CreateText("txt", 10, 0, 0, 200, 40, "Hello");
    WriteFile("font_ok.txt", "ok");
}
"#;
        // Write with UTF-8 BOM so main.nss itself parses cleanly under encoding="shift-jis",
        // while Save(0) and WriteFile/ReadFile execute under the shift-jis profile.
        fs::write(assets.join("nss/main.nss"), format!("\u{FEFF}{script}")).unwrap();

        let mut registry = AdapterRegistry::default();
        register(&mut registry).unwrap();
        let project = make_project(json!({
            "entry": "main.nss",
            "script_root": "nss",
            "encoding": "utf-8",
            "canvas": [800, 600],
            "font": "default",
            "font_priority": true,
            "platform": 100
        }));
        let mut rt = Runtime::with_asset_root(project, &assets, &writable, registry).unwrap();
        install_test_font(&mut rt, "default", "");
        install_test_font(&mut rt, "game_jp", "");

        settle_and_run(&mut rt, 200, false).expect("font fallback run");
        let diag = diagnostics_json(&rt);
        assert!(diag["error"].is_null(), "font fallback failed: {diag}");
        assert_eq!(diag["font_priority"], json!(true));
        assert!(rt.all_halted());

        let storage = rt.host.storage(ClientId(1)).unwrap();
        assert!(storage.metadata(Mount::Save, "font_ok.txt").unwrap().is_some());
    }

    #[test]
    fn rtxtthk1_text_hook_end_to_end_preserves_markup_and_reports_diagnostics() {
        let temp = TempDir::new("text-hook-e2e");
        let assets = temp.path().join("assets");
        let writable = temp.path().join("writable");
        fs::create_dir_all(assets.join("nss")).unwrap();

        let hook_bytes = build_rtxtthk1(
            TEXT_HOOK_FLAG_FONT_PRIORITY | TEXT_HOOK_FLAG_EXT_CJK,
            &[("岡部", "冈部")],
            &[("nss/main.nss#text001", "这是按区块ID翻译的中文对话。")],
            &[
                ("金属の空", "金属般的天空"),
                ("メニュー項目", "菜单项目"),
                ("確認タイトル", "确认标题"),
                ("終了しますか？", "确定要退出吗？"),
                ("バックログ行", "历史记录行"),
            ],
        );
        let hook = Arc::new(RetromTextHook::parse(&hook_bytes).expect("parse RTXTTHK1"));

        let script = r#"
chapter main
{
    SetFont("ＭＳ ゴシック", 24, #FFFFFF, #000000, 500, AROUND);
    CreateText("txt_item", 10, 0, 0, 300, 40, "メニュー項目");
    CreateBacklog("bl", 20, 0, 0, 400, 200);
    SetBacklog("バックログ行");

    CreateWindow("box1", 30, 0, 0, 600, 120, false);
    LoadText("main", "box1", "text001", 600, 120, 0, 0);
    Request("@text001", Enter);
    WaitText("@text001", 500);
    Delete("@text001");

    LoadText("main", "box1", "text002", 600, 120, 0, 0);
    Request("@text002", Enter);
    WaitText("@text002", 500);
    Delete("@text002");

    Message("確認タイトル", "終了しますか？", OKCANCEL);
    WriteFile("hook_done.txt", "done");

<PRE box1>
[text001]
<VOICE name="okabe" src="v01">オリジナルの日本語テキスト。<K>
</PRE>

<PRE box1>
[text002]
<FONT size=24><RUBY text=メタリック>金属</RUBY>の<SPAN>空</SPAN></FONT><WAIT time=10><P>
</PRE>
}
"#;
        // Write with UTF-8 BOM so main.nss itself parses cleanly under encoding="shift-jis",
        // while Save(0) and WriteFile/ReadFile execute under the shift-jis profile.
        fs::write(assets.join("nss/main.nss"), format!("\u{FEFF}{script}")).unwrap();

        let mut registry = AdapterRegistry::default();
        register_with_text_hook(&mut registry, Some(hook)).unwrap();
        let project = make_project(json!({
            "entry": "main.nss",
            "script_root": "nss",
            "encoding": "utf-8",
            "canvas": [800, 600],
            "font": "default",
            "platform": 100
        }));
        let mut rt = Runtime::with_asset_root(project, &assets, &writable, registry).unwrap();
        install_test_font(
            &mut rt,
            "default",
            "岡部冈部这是按区块ID翻译的中文对话。金属の空金属般的天空メニュー項目菜单项目確認タイトル确认标题終了しますか？确定要退出吗？バックログ行历史记录行メタリックオリジナルの日本語テキスト。",
        );

        settle_and_run(&mut rt, 250, true).expect("text hook run");
        let diag = diagnostics_json(&rt);
        assert!(diag["error"].is_null(), "text hook run error: {diag}");
        assert_eq!(diag["text_hook_loaded"], json!(true));
        assert_eq!(diag["text_hook_active"], json!(true));
        assert_eq!(diag["font_priority"], json!(true));
        assert_eq!(diag["ext_cjk"], json!(true));
        let hits = diag["text_hook_hits"].as_u64().unwrap_or(0);
        assert!(
            hits >= 6,
            "expected >=6 text hook hits across CreateText/SetBacklog/LoadText(by_id+by_text)/Message(title+body), got {hits} (diag={diag})"
        );
        assert!(
            rt.all_halted(),
            "VM should finish after confirming Message dialog; diag={diag}, dialog_open={}, hook_done={}",
            rt.host.engine.ui.dialogs.get(ClientId(1).0).is_some(),
            rt.host.storage(ClientId(1)).unwrap().metadata(Mount::Save, "hook_done.txt").unwrap().is_some(),
        );

        let storage = rt.host.storage(ClientId(1)).unwrap();
        assert!(storage.metadata(Mount::Save, "hook_done.txt").unwrap().is_some());
    }

    #[test]
    fn wave2_missing_include_shortcut_bezier_setpan_numbered_bank_and_preload() {
        let temp = TempDir::new("wave2-fixes");
        let assets = temp.path().join("assets");
        let writable = temp.path().join("writable");
        fs::create_dir_all(assets.join("nss")).unwrap();
        write_tiny_png(&assets.join("cg/bg.png"));

        let boot_script = r#"
#include "nss/function_debug.nss"
#include "nss/function_rm.nss"

chapter main
{
    // D-02: unmapped shortcut key 'P' and 'ESC' alias must not crash; KickShortcut('P') works
    SetShortcut("P", "nss/short_p.nss");
    SetShortcut("ESC", "nss/short_p.nss");

    // Numbered bank fallback: cg2/bg.png -> cg/bg.png
    CreateTexture("hero", 10, 0, 0, "cg2/bg.png");

    // D-03: BezierMove without any prior Move/motion track must not fail with motion track missing
    BezierMove("hero", 32, (0, 0){10, 10}{20, 20}(30, 30), null, true);

    // SetPan in native N2System milli-pan [-1000, 1000] + clamped out-of-range
    SetPan("missing_snd", 0, -1000, null);
    SetPan("missing_snd", 0, 1000, null);
    SetPan("missing_snd", 0, 2500, null);

    // LoadFile cache hints & missing CreateMovie/CreateSound degrade non-fatally like CreateTexture
    LoadFile("cg/does_not_exist.png", true);
    LoadFile("cg/bg.png", true);
    UnloadFile("cg/bg.png");
    CreateMovie("missing_mv", 10, 0, 0, false, false, "dx/missing_overlay.ngs");
    CreateSound("missing_bgm", BGM, "sound/bgm/does_not_exist");

    // Named chapter target syntax (`call_chapter path->chapter_name`)
    call_chapter nss/short_p.nss->sub_chapter;

    WriteFile("wave2_ok.txt", String("ok|%d", $sub_chapter_ran));
}
"#;
        let short_script = r#"
chapter main
{
    $short_ran = 1;
}
chapter sub_chapter
{
    $sub_chapter_ran = 77;
}
"#;
        fs::write(assets.join("nss/main.nss"), format!("\u{FEFF}{boot_script}")).unwrap();
        fs::write(assets.join("nss/short_p.nss"), format!("\u{FEFF}{short_script}")).unwrap();

        let mut registry = AdapterRegistry::default();
        register(&mut registry).unwrap();
        let project = make_project(json!({
            "entry": "main.nss",
            "script_root": "nss",
            "encoding": "utf-8",
            "canvas": [800, 600],
            "font": "default",
            "platform": 100
        }));
        let mut rt = Runtime::with_asset_root(project, &assets, &writable, registry).unwrap();
        install_test_font(&mut rt, "default", "");

        settle_and_run(&mut rt, 250, false).expect("wave2 run");
        let diag = diagnostics_json(&rt);
        assert!(diag["error"].is_null(), "unexpected VM error: {diag}");
        assert!(rt.all_halted(), "VM did not halt cleanly; diag={diag}");

        let storage = rt.host.storage(ClientId(1)).unwrap();
        let ok_path = VfsPath::new(Mount::Save, "wave2_ok.txt").unwrap();
        let ok_bytes = crysirror_resource::read_all(
            storage.open_read(&ok_path).unwrap().as_ref(),
            1024,
        )
        .unwrap();
        assert_eq!(resource::decode(&ok_bytes, "auto").unwrap().trim(), "ok|77");
    }

    #[test]
    fn wave2_game_wide_gbk_encoding_decodes_hybrid_boot_modal_without_mojibake() {
        let temp = TempDir::new("wave2-gbk-auto");
        let assets = temp.path().join("assets");
        let writable = temp.path().join("writable");
        fs::create_dir_all(assets.join("nss")).unwrap();

        // Simulate real CN-patched N2System boot script: Japanese SJIS comments + GBK Message() prompt,
        // paired with a GBK scenario script so game-wide detection locks to "gbk".
        let jp_comments = "// システム初期化とウィンドウ設定を確認する起動スクリプト\r\n"
            .repeat(12);
        let (jp_sjis, _, _) = encoding_rs::SHIFT_JIS.encode(&jp_comments);
        let (cn_body, _, _) = encoding_rs::GB18030.encode(
            "chapter main {\r\n\tMessage(\"要进入全屏模式吗？\", \"按Ｆ键可以切换。\", YESNO);\r\n\tWriteFile(\"modal_ok.txt\", \"ok\");\r\n}\r\n",
        );
        let mut boot_bytes = Vec::new();
        boot_bytes.extend_from_slice(&jp_sjis);
        boot_bytes.extend_from_slice(&cn_body);
        fs::write(assets.join("nss/0_boot.nss"), &boot_bytes).unwrap();

        let (scenario_gbk, _, _) = encoding_rs::GB18030.encode(
            "chapter main {\r\n// 这是中文简体剧情对话脚本，确认全游戏统一使用GBK编码。\r\n\t$s = \"欢迎来到学园，这是全新的开始，今天天气真好啊！\";\r\n}\r\n",
        );
        fs::write(assets.join("nss/a0001.nss"), &scenario_gbk).unwrap();

        let mut registry = AdapterRegistry::default();
        register(&mut registry).unwrap();
        let project = make_project(json!({
            "entry": "0_boot.nss",
            "script_root": "nss",
            "encoding": "auto",
            "canvas": [1024, 576],
            "font": "default",
            "platform": 100
        }));
        let mut rt = Runtime::with_asset_root(project, &assets, &writable, registry).unwrap();
        install_test_font(&mut rt, "default", "要进入全屏模式吗？按Ｆ键可以切换。");

        // Advance until the Message() modal opens and inspect its exact text
        let mut saw_dialog = None;
        for _ in 0..200 {
            rt.tick(16, InputFrame::default()).unwrap();
            if let Some(d) = rt.host.engine.ui.dialogs.get(ClientId(1).0) {
                saw_dialog = Some((d.title.clone(), d.message.clone()));
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let diag = diagnostics_json(&rt);
        assert_eq!(diag["encoding"], json!("gbk"), "expected game-wide gbk lock: {diag}");
        assert_eq!(diag["font_priority"], json!(true), "gbk games must prefer default CJK font: {diag}");
        assert_eq!(
            saw_dialog,
            Some(("要进入全屏模式吗？".into(), "按Ｆ键可以切换。".into())),
            "hybrid SJIS/GBK boot Message() must decode cleanly as GBK without SJIS mojibake"
        );
    }

    #[test]
    fn wave3_d08_d09_d10_d11_entity_query_choice_capture_and_audio_defaults() {
        let temp = TempDir::new("wave3-regressions");
        let assets = temp.path().join("assets");
        let writable = temp.path().join("writable");
        fs::create_dir_all(assets.join("nss")).unwrap();
        fs::create_dir_all(assets.join("sound/bgm")).unwrap();
        write_tiny_png(&assets.join("cg/hit.png"));
        write_tiny_png(&assets.join("cg/usual.png"));
        write_tiny_png(&assets.join("cg/over.png"));
        write_tiny_png(&assets.join("cg/click.png"));

        // Write a tiny valid 44.1kHz stereo 16-bit PCM WAV with strong audible sine wave (~0.5 peak)
        let sample_rate: u32 = 44100;
        let num_frames: u32 = 22050;
        let data_bytes = num_frames * 4;
        let mut wav = Vec::with_capacity(44 + data_bytes as usize);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_bytes).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
        wav.extend_from_slice(&2u16.to_le_bytes()); // stereo
        wav.extend_from_slice(&sample_rate.to_le_bytes());
        wav.extend_from_slice(&(sample_rate * 4).to_le_bytes());
        wav.extend_from_slice(&4u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_bytes.to_le_bytes());
        for i in 0..num_frames {
            let t = i as f32 * 440.0 * std::f32::consts::TAU / sample_rate as f32;
            let s = (t.sin() * 16000.0) as i16;
            wav.extend_from_slice(&s.to_le_bytes());
            wav.extend_from_slice(&s.to_le_bytes());
        }
        fs::write(assets.join("sound/bgm/theme.wav"), &wav).unwrap();

        let script = r#"
#include "nss/optional_missing_debug.nss"

chapter main
{
    // D-11: Fresh-boot engine defaults & _default constants (ConfigFormat pattern)
    $init_bgm_on = #SYSTEM_sound_bgm;
    $init_bgm_vol = #SYSTEM_sound_volume_bgm;
    #SYSTEM_sound_volume_bgm = #SYSTEM_sound_volume_bgm_default;
    #SYSTEM_sound_volume_se = #SYSTEM_sound_volume_se_default;
    #SYSTEM_sound_volume_voice = #SYSTEM_sound_volume_voice_default;

    CreateSound("bgm", BGM, "sound/bgm/theme");
    Request("bgm", Play);

    // Unresolved optional helper must NOT re-trigger Step::Load on optional_missing_debug.nss
    OptionalMissingHelper();

    // Zero-extent container window (Django MakeSoundWindow pattern)
    CreateWindow("sound_root", 9991, -10, -10, 0, 0, false);

    // D-10: SCREEN capture + persistent CreateSurface coexisting with CreateEffect("Plain")
    // served strictly through prepare_canvas_images (NO prepare_scoped_frame_captures!)
    CreateColor("bg", 10, 0, 0, 800, 600, "BLUE");
    CreateTexture("snap", 20, 0, 0, SCREEN);
    CreateSurface("mid_surf", 500, 800, 0, false);
    CreateEffect("mid_ef", 499, 0, 0, 800, 600, "Plain");
    SetSurface("mid_ef", "mid_surf");
    Request("mid_ef", Passive);
    Draw();
    SetSurface("mid_ef", null);
    Delete("mid_ef");

    // D-09 Choice A: Multi-child MouseUsual (erased hit @ z=0 + visible img @ z=1000)
    // + Demonbane Fade("*/*/*", 0, 0) + Fade("*/MouseUsual/*", 0, 1000)
    CreateChoice("btn_start");
    SetAlias("btn_start", "btn_start");
    CreateTexture("btn_start/MouseUsual/hit", 0, 100, 100, "cg/hit.png");
    Request("btn_start/MouseUsual/hit", Erase);
    CreateTexture("btn_start/MouseUsual/img", 1000, 100, 100, "cg/usual.png");
    CreateTexture("btn_start/MouseOver/img", 1000, 100, 100, "cg/over.png");
    CreateTexture("btn_start/MouseClick/img", 1000, 100, 100, "cg/click.png");

    // D-09 Choice B: Single erased hitbox (CHAOS;HEAD / Django / Muramasa pattern)
    CreateChoice("btn_erased");
    SetAlias("btn_erased", "btn_erased");
    CreateTexture("btn_erased/MouseUsual/hit", 200, 300, 100, "cg/hit.png");
    Request("btn_erased/MouseUsual/hit", Erase);
    CreateTexture("btn_erased/MouseOver/img", 200, 300, 100, "cg/over.png");

    Fade("btn_*/*/*", 0, 0, null, true);
    Fade("btn_start/MouseUsual/img", 0, 1000, null, true);

    // D-08: Trailing '/' in SetNextFocus + '<@alias>' with closing '>'
    SetNextFocus("btn_start/MouseUsual/img/", "btn_erased/MouseUsual/hit/", RIGHT);
    Fade("<@btn_start>/MouseUsual/img", 0, 1000, null, true);

    $clicked = 0;
    select {
        case btn_start: { $clicked = 1; }
        case btn_erased: { $clicked = 2; }
    }

    Save(1);
    WriteFile("wave3_result.txt", $init_bgm_on + "|" + $init_bgm_vol + "|" + #SYSTEM_sound_volume_bgm + "|" + $clicked);
}
"#;
        fs::write(assets.join("nss/main.nss"), format!("\u{FEFF}{script}")).unwrap();

        let mut registry = AdapterRegistry::default();
        register(&mut registry).unwrap();
        let project = make_project(json!({
            "entry": "main.nss",
            "script_root": "nss",
            "encoding": "utf-8",
            "canvas": [800, 600],
            "font": "default",
            "platform": 100
        }));
        let mut rt = Runtime::with_asset_root(project, &assets, &writable, registry).unwrap();
        install_test_font(&mut rt, "default", "ok");
        rt.set_canvas_image_presenter(true);

        let tick_canvas_only = |rt: &mut Runtime, input: InputFrame| -> Result<f32> {
            rt.tick(16, input)?;
            rt.prepare_canvas_images(|request, _| {
                let [w, h] = request.size;
                Ok(Some(Arc::new(crysirror_core::service::MemoryAssetReader(
                    Arc::from(vec![180u8; (w * h * 4) as usize]),
                ))))
            })?;
            let mut pcm = vec![[0.0f32; 2]; 768];
            rt.host.channel_audio.mixer.render(&mut pcm)?;
            Ok(pcm.iter().fold(0.0f32, |m, f| m.max(f[0].abs()).max(f[1].abs())))
        };

        // 1. Run until both choice widgets appear (NO pointer move yet!)
        let mut max_peak = 0.0f32;
        let mut widgets = Vec::new();
        for _ in 0..300 {
            max_peak = max_peak.max(tick_canvas_only(&mut rt, InputFrame::default()).unwrap());
            widgets.clear();
            for id in 1..200u32 {
                if let Some(w) = rt.host.engine.ui.get(ClientId(1).0, id) {
                    widgets.push((id, w.rect, w.z, w.visible, w.enabled));
                }
            }
            if widgets.len() >= 2 {
                // Let select enter & settle without moving pointer
                for _ in 0..10 {
                    max_peak = max_peak.max(tick_canvas_only(&mut rt, InputFrame::default()).unwrap());
                }
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(widgets.len(), 2, "both multi-child and erased-hit choices must register widgets");
        assert!(widgets.iter().all(|(_, _, _, vis, en)| *vis && *en), "both widgets must be visible & enabled: {widgets:?}");
        assert!(widgets.iter().any(|(_, _, z, _, _)| *z == 1000), "multi-child MouseUsual must inherit max z=1000 from sibling img: {widgets:?}");

        // 2. Verify NO spurious initial auto-focus (MouseUsual stays at opacity=255) & NO uiRev churn!
        let rev0 = rt.host.engine.ui.revision();
        for _ in 0..10 {
            max_peak = max_peak.max(tick_canvas_only(&mut rt, InputFrame::default()).unwrap());
        }
        assert_eq!(rev0, rt.host.engine.ui.revision(), "idle refresh_choices must not churn uiRev");

        // Verify btn_start/MouseUsual/img is visible and MouseOver was NOT spuriously activated
        let mut saw_usual_opaque = false;
        for id in 1..200u32 {
            if let Ok(bytes) = rt.host.query_engine(ClientId(1), crysirror_core::service::EngineQuery::Layer(id))
                && let Ok(spec) = serde_json::from_slice::<crysirror_scene::layer::LayerSpec>(&bytes)
                && matches!(&spec.paint, crysirror_scene::layer::Paint::Image { asset, .. } if asset.contains("usual.png"))
                && spec.visible && spec.opacity == 255
            {
                // Ensure its parent MouseUsual group was not faded to 0 by spurious focus
                if let Some(pid) = spec.parent
                    && let Ok(pbytes) = rt.host.query_engine(ClientId(1), crysirror_core::service::EngineQuery::Layer(pid))
                    && let Ok(pspec) = serde_json::from_slice::<crysirror_scene::layer::LayerSpec>(&pbytes)
                    && pspec.visible && pspec.opacity == 255
                {
                    saw_usual_opaque = true;
                }
            }
        }
        assert!(saw_usual_opaque, "btn_start MouseUsual must remain opaque at rest without pointer hover");

        // 3. Hover btn_start (100, 100) and verify MouseOver/img fades to opaque (> 0)
        for _ in 0..20 {
            let inp = InputFrame { pointer_x: 100, pointer_y: 100, ..Default::default() };
            max_peak = max_peak.max(tick_canvas_only(&mut rt, inp).unwrap());
        }
        let mut over_opacity = 0u8;
        for id in 1..200u32 {
            if let Ok(bytes) = rt.host.query_engine(ClientId(1), crysirror_core::service::EngineQuery::Layer(id))
                && let Ok(spec) = serde_json::from_slice::<crysirror_scene::layer::LayerSpec>(&bytes)
                && matches!(&spec.paint, crysirror_scene::layer::Paint::Image { asset, .. } if asset.contains("over.png"))
            {
                over_opacity = over_opacity.max(spec.opacity);
            }
        }
        assert!(over_opacity > 200, "hovering choice must reveal Fade-zeroed MouseOver/img (got opacity={over_opacity})");

        // 4. Click erased-hitbox choice btn_erased (300, 100) and let script save & finish
        for i in 0..4 {
            let mut inp = InputFrame { pointer_x: 300, pointer_y: 100, ..Default::default() };
            if i == 1 {
                inp.buttons_down = buttons::MOUSE_LEFT;
                inp.buttons_pressed = buttons::MOUSE_LEFT;
            }
            max_peak = max_peak.max(tick_canvas_only(&mut rt, inp).unwrap());
        }
        for _ in 0..250 {
            max_peak = max_peak.max(tick_canvas_only(&mut rt, InputFrame::default()).unwrap());
            if rt.all_halted() {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let diag = diagnostics_json(&rt);
        assert!(diag["error"].is_null(), "unexpected VM error: {diag}");
        assert!(rt.all_halted(), "VM did not halt cleanly: {diag}");
        assert!(max_peak > 0.1, "expected audible PCM peak > 0.1 from default BGM mix group (got {max_peak})");

        let storage = rt.host.storage(ClientId(1)).unwrap();
        let res_bytes = crysirror_resource::read_all(
            storage.open_read(&VfsPath::new(Mount::Save, "wave3_result.txt").unwrap()).unwrap().as_ref(),
            1024,
        ).unwrap();
        assert_eq!(resource::decode(&res_bytes, "auto").unwrap().trim(), "true|1000|1000|2");
        assert!(
            storage.open_read(&VfsPath::new(Mount::Save, "n2system-v1/0001/thum.npf").unwrap()).is_ok(),
            "Save(1) thumbnail must succeed through prepare_canvas_images without prepare_scoped_frame_captures"
        );
    }

    #[test]
    fn wave4_d12_to_d19_and_v01_to_v06_regressions() {
        let temp = TempDir::new("wave4-regressions");
        let assets = temp.path().join("assets");
        let writable = temp.path().join("writable");
        fs::create_dir_all(assets.join("nss")).unwrap();
        write_tiny_png(&assets.join("cg/bg.png"));
        // Distinct RGB channels so stencil plane is an RGBA matte (scalar_coverage != Some(true))
        {
            let mut rgba = Vec::with_capacity(4 * 4 * 4);
            for _ in 0..16 {
                rgba.extend_from_slice(&[255, 128, 64, 255]);
            }
            let surface = crysirror_image::ImageSurface {
                width: 4,
                height: 4,
                rgba,
            };
            fs::write(
                assets.join("cg/mask.png"),
                crysirror_image::encode_png(&surface).unwrap(),
            )
            .unwrap();
        }
        write_tiny_png(&assets.join("cg/icon_00.png"));
        write_tiny_png(&assets.join("cg/icon_01.png"));

        let main_script = r##"
chapter main
{
    SetShortcut("M", "nss/sys_menu.nss");

    // D-14: ClearScore(LOCAL) must preserve SYSTEM_* variables while clearing normal vars
    $SYSTEM_text_waitkey = 1;
    $local_tmp = 99;
    ClearScore(LOCAL);
    $after_sys = $SYSTEM_text_waitkey;
    $after_tmp = $local_tmp;

    // D-13: false + number must perform numeric addition, and #SYSTEM_play_time starts at 0
    $init_pt = #SYSTEM_play_time;
    $pt = false;
    $pt += 78;
    $hours = $pt / 3600;

    // V-01: Quoted "#FFFFFF" must NOT pollute flags["FFFFFF"] = 0 and turn unquoted #FFFFFF black!
    $quoted_white = "#FFFFFF";
    SetFont("default", 24, #FFFFFF, #000000, 500, AROUND);

    // V-05 / U-01: CreateText uses proportional top ruby headroom (`font_size / 2`).
    CreateText("txt_v05", 20, 10, 10, 200, 40, "Hello");

    // V-04: Normal texture uses Blend::StoredByte; SetSurface & rgba CreateMask downgrade safely
    CreateTexture("tex_v04", 10, 0, 0, "cg/bg.png");
    CreateSurface("surf_v04", 100, 100, 0, false);
    CreateColor("surf_child", 11, 0, 0, 100, 100, "RED");
    SetSurface("surf_child", "surf_v04");
    CreateMask("mask_v04", 12, 0, 0, "cg/mask.png", false);
    CreateTexture("mask_v04/tex_masked", 13, 0, 0, "cg/bg.png");

    // D-15: Case-insensitive CreateProcess + graceful degradation on missing process routine
    $proc_ran = 0;
    CreateProcess("proc1", 10, 0, 0, "CaseProc");
    Request("proc1", Start);
    CreateProcess("proc_missing", 10, 0, 0, "NoSuchRoutine");

    // D-18: Backlog with GBK-decoded 0x81 0x40 (丂) normalizes to fullwidth space
    SetBacklog("丂LogLine");

    // V-01 + D-14 + D-18 + V-06: LoadText snapshots #FFFFFF style; WaitText before Enter does
    // not deadlock; Wait-cursor icon spawns on <K> and cleans up after advance.
    CreateWindow("box1", 30, 0, 0, 600, 120, false);
    LoadText("main", "box1", "t01", 600, 120, 0, 0);
    WaitText("@t01", 500);
    SetFont("default", 24, #000000, #000000, 500, AROUND);
    $SYSTEM_text_icon_line = "cg/icon_%02d.png#2";
    Request("@t01", Enter);
    WaitText("@t01", null);

    WriteFile("wave4_result.txt", $pt + "|" + $init_pt + "|" + $after_sys + "|" + $after_tmp + "|" + $proc_ran);

<PRE box1>
[t01]
丂Test<K>
</PRE>
}

function caseproc()
{
    $proc_ran = 1;
}
"##;
        let menu_script = r#"
chapter main
{
    // D-16 + D-19: VIDEO capture & interrupt layering above 500_000_000
    CreateTexture("vid_cap", 10, 0, 0, "VIDEO");

    // D-17: Wildcard Fade("bk*", 0, 0) must NOT hide Backlog entity
    CreateBacklog("bk_log", 10010, 0, 0, 400, 200);
    Fade("bk*", 0, 0, null, true);

    // D-15: Full-screen choice hitbox must NOT swallow MOUSE_RIGHT close check
    CreateChoice("me_cancel");
    CreateColor("me_cancel/MouseUsual/hit", 50, 0, 0, 800, 600, "BLACK");
    Request("me_cancel/MouseUsual/hit", Erase);

    // V-03: Save(1) thumbnail scales to #SYSTEM_save_thumbnail_{width,height}
    #SYSTEM_save_thumbnail_width = 160;
    #SYSTEM_save_thumbnail_height = 90;
    Save(1);

    $menu_loop = true;
    while ($menu_loop) {
        if ($SYSTEM_r_button_down) {
            $menu_loop = false;
        }
        Wait(16);
    }
}
"#;
        fs::write(assets.join("nss/main.nss"), format!("\u{FEFF}{main_script}")).unwrap();
        fs::write(assets.join("nss/sys_menu.nss"), format!("\u{FEFF}{menu_script}")).unwrap();

        let mut registry = AdapterRegistry::default();
        register(&mut registry).unwrap();
        let project = make_project(json!({
            "entry": "main.nss",
            "script_root": "nss",
            "encoding": "utf-8",
            "canvas": [800, 600],
            "font": "default",
            "platform": 100
        }));
        let mut rt = Runtime::with_asset_root(project, &assets, &writable, registry).unwrap();
        install_test_font(&mut rt, "default", "HelloTestLogLine　丂");
        rt.set_canvas_image_presenter(true);

        let tick_once = |rt: &mut Runtime, input: InputFrame| -> Result<()> {
            rt.tick(16, input)?;
            rt.prepare_canvas_images(|request, _| {
                let [w, h] = request.size;
                Ok(Some(Arc::new(crysirror_core::service::MemoryAssetReader(
                    Arc::from(vec![160u8; (w * h * 4) as usize]),
                ))))
            })?;
            Ok(())
        };

        // 1. Run until dialogue hits <K> and spawns WAIT_ICON_LAYER_ID (u32::MAX - 7)
        let mut saw_wait_icon = false;
        for _ in 0..200 {
            tick_once(&mut rt, InputFrame::default()).unwrap();
            if rt.host.engine.layers.get(ClientId(1), u32::MAX - 7).is_some() {
                saw_wait_icon = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(saw_wait_icon, "V-06: wait-cursor icon must spawn when dialogue pauses on <K>");

        // Check V-01 (white dialogue glyphs), D-18 (0 丂, has 　), V-04 (StoredByte vs downgraded), V-05 (margin y < 10)
        let mut saw_white_dialogue = false;
        let mut saw_fullwidth_space = false;
        let mut saw_4e02 = false;
        let mut saw_v05_tight_top = false;
        let mut saw_stored_byte_bg = false;
        let mut saw_downgraded_surf = false;
        let mut saw_downgraded_masked = false;
        for id in 1..400u32 {
            let Some(l) = rt.host.engine.layers.get(ClientId(1), id) else {
                continue;
            };
            match &l.paint {
                crysirror_scene::layer::Paint::GlyphRun { glyphs, .. } => {
                    if glyphs.iter().any(|g| g.character == '\u{4e02}') {
                        saw_4e02 = true;
                    }
                    if glyphs.iter().any(|g| g.character == '\u{3000}') {
                        saw_fullwidth_space = true;
                    }
                    if glyphs.iter().any(|g| g.character == 'T' && g.color == Some([255, 255, 255, 255])) {
                        saw_white_dialogue = true;
                    }
                    if glyphs.iter().any(|g| g.character == 'H')
                        && glyphs.first().is_some_and(|g| g.baseline[1] >= 12.0 && g.baseline[1] <= 16.0)
                    {
                        saw_v05_tight_top = true;
                    }
                }
                crysirror_scene::layer::Paint::Image { asset, .. } if asset.contains("bg.png") => {
                    if l.order[0] == 10
                        && matches!(
                            l.blend,
                            crysirror_scene::layer::Blend::StoredByte {
                                force_source_opaque: false,
                                force_output_opaque: false,
                                ..
                            }
                        )
                        && serde_json::to_value(l.blend).unwrap()["stored_byte"]["mode"] == json!("normal")
                    {
                        saw_stored_byte_bg = true;
                    }
                    if l.order[0] == 13 && !matches!(l.blend, crysirror_scene::layer::Blend::StoredByte { .. }) {
                        saw_downgraded_masked = true;
                    }
                }
                crysirror_scene::layer::Paint::Solid { color } if *color == [255, 0, 0, 255] => {
                    if !matches!(l.blend, crysirror_scene::layer::Blend::StoredByte { .. }) {
                        saw_downgraded_surf = true;
                    }
                }
                _ => {}
            }
        }
        assert!(saw_white_dialogue, "V-01: dialogue glyph must keep snapshotted #FFFFFF white (not black)");
        assert!(saw_fullwidth_space && !saw_4e02, "D-18: 丂 must normalize to U+3000 in dialogue");
        assert!(saw_v05_tight_top, "V-05/U-01: size-12 CreateText must use proportional size/2 top margin (6px), not hardcoded 15px");
        assert!(saw_stored_byte_bg, "V-04: normal CreateTexture must emit Blend::StoredByte Normal");
        assert!(saw_downgraded_surf, "V-04: SetSurface routed layer must downgrade off StoredByte");
        assert!(saw_downgraded_masked, "V-04: rgba CreateMask child must downgrade off StoredByte");

        // 2. Press MOUSE_RIGHT to open sys_menu.nss interrupt (D-15)
        tick_once(
            &mut rt,
            InputFrame {
                pointer_x: 400,
                pointer_y: 300,
                buttons_down: buttons::MOUSE_RIGHT,
                buttons_pressed: buttons::MOUSE_RIGHT,
            },
        )
        .unwrap();
        for _ in 0..80 {
            tick_once(&mut rt, InputFrame { pointer_x: 400, pointer_y: 300, ..Default::default() }).unwrap();
            std::thread::sleep(Duration::from_millis(2));
        }
        let diag_menu = diagnostics_json(&rt);
        assert!(diag_menu["error"].is_null(), "menu error: {diag_menu}");
        assert!(
            diag_menu["active_threads"].to_string().contains("sys_menu"),
            "D-15: right-click must open sys_menu.nss: {diag_menu}"
        );

        // Verify D-16 + D-17 + D-18: Backlog inside interrupt has order >= 500_000_000, secondary 1, opacity 255, 0 丂
        let mut saw_interrupt_backlog = false;
        for id in 1..600u32 {
            if let Some(l) = rt.host.engine.layers.get(ClientId(1), id)
                && l.order[0] >= 500_000_000
                && l.order[1] == 1
                && l.opacity == 255
                && let crysirror_scene::layer::Paint::GlyphRun { glyphs, .. } = &l.paint
                && !glyphs.is_empty()
            {
                assert!(
                    glyphs.iter().all(|g| g.character != '\u{4e02}'),
                    "D-18: backlog must normalize 丂 -> U+3000"
                );
                saw_interrupt_backlog = true;
            }
        }
        assert!(saw_interrupt_backlog, "D-16 + D-17: interrupt backlog must stay opaque at order >= 500_000_000");

        // Verify V-03: Save(1) thumbnail scaled to 160x90
        let storage = rt.host.storage(ClientId(1)).unwrap();
        let thumb_bytes = crysirror_resource::read_all(
            storage
                .open_read(&VfsPath::new(Mount::Save, "n2system-v1/0001/thum.npf").unwrap())
                .expect("V-03: Save(1) thum.npf missing")
                .as_ref(),
            1024 * 1024,
        )
        .unwrap();
        let thumb_img = crysirror_image::DecoderRegistry::default()
            .decode("thum.npf", &thumb_bytes)
            .unwrap();
        assert_eq!([thumb_img.width, thumb_img.height], [160, 90], "V-03: thum.npf must scale to 160x90");

        // 3. Press MOUSE_RIGHT while hovering full-screen me_cancel choice to close sys_menu.nss (D-15)
        tick_once(
            &mut rt,
            InputFrame {
                pointer_x: 400,
                pointer_y: 300,
                buttons_down: buttons::MOUSE_RIGHT,
                buttons_pressed: buttons::MOUSE_RIGHT,
            },
        )
        .unwrap();
        for _ in 0..80 {
            tick_once(&mut rt, InputFrame { pointer_x: 400, pointer_y: 300, ..Default::default() }).unwrap();
            if !diagnostics_json(&rt)["active_threads"].to_string().contains("sys_menu") {
                break;
            }
        }
        assert!(
            !diagnostics_json(&rt)["active_threads"].to_string().contains("sys_menu"),
            "D-15: right-click over full-screen choice hitbox must close sys_menu.nss"
        );

        // 4. Press ENTER to advance past <K> and page end -> finish script & verify wait icon cleaned up
        for f in 0..120 {
            let mut inp = InputFrame::default();
            if f % 10 == 0 {
                inp.buttons_down = buttons::ENTER;
                inp.buttons_pressed = buttons::ENTER;
            }
            tick_once(&mut rt, inp).unwrap();
            if rt.all_halted() {
                break;
            }
        }
        let diag_end = diagnostics_json(&rt);
        assert!(diag_end["error"].is_null(), "unexpected error at end: {diag_end}");
        assert!(rt.all_halted(), "VM must halt cleanly after advancing <K>: {diag_end}");
        assert!(
            rt.host.engine.layers.get(ClientId(1), u32::MAX - 7).is_none(),
            "V-06: wait-cursor icon must be destroyed after advancing"
        );
        let res_bytes = crysirror_resource::read_all(
            storage
                .open_read(&VfsPath::new(Mount::Save, "wave4_result.txt").unwrap())
                .unwrap()
                .as_ref(),
            1024,
        )
        .unwrap();
        assert_eq!(resource::decode(&res_bytes, "auto").unwrap().trim(), "78|0|1|0|1");
    }

    #[test]
    fn wave5_d20_d21_d22_v07_regressions() {
        let temp = TempDir::new("wave5-regressions");
        let assets = temp.path().join("assets");
        let writable = temp.path().join("writable");
        fs::create_dir_all(assets.join("nss")).unwrap();
        fs::create_dir_all(assets.join("system")).unwrap();
        for i in 0..24 {
            write_tiny_png(&assets.join(format!("cg/t_{i:02}.png")));
        }

        // Write Shift-JIS system/system.ini with [スクリプト] and [バックログ] word_in_row=23
        // (NO SetShortcut calls in main.nss — tests D-21b & V-07 directly!).
        let ini_text = concat!(
            "[スクリプト]\r\n",
            "start=nss/main.nss\r\n",
            "menu=nss/sys_menu.nss\r\n",
            "save=nss/sys_save.nss\r\n",
            "load=nss/sys_load.nss\r\n",
            "[バックログ]\r\n",
            "script=nss/sys_backlog.nss\r\n",
            "word_in_row=23\r\n",
        );
        let (ini_bytes, _, _) = encoding_rs::SHIFT_JIS.encode(ini_text);
        fs::write(assets.join("system/system.ini"), &ini_bytes).unwrap();

        let main_script = r#"
chapter main
{
    // D-22: integer division truncation vs float division & div-by-zero safety
    $pt = 64;
    $tm_h = $pt / 3600;
    if ($tm_h < 10) { $tm_h = "0" + $tm_h; }
    $tm_str = $tm_h + ":" + String("%02d:%02d", Integer($pt - (3600 * Integer($pt / 3600))) / 60, $pt % 60);
    $flt = 1.5 / 2.0;
    $div0 = 10 / 0;
    WriteFile("d22.txt", $tm_str + "|" + $flt + "|" + $div0);

    // D-21a: batch-create 24 unique textures (must finish in a couple of ticks via sync probe budget)
    $i = 0;
    while ($i < 24) {
        $p = String("cg/t_%02d.png", $i);
        $n = String("tex_%02d", $i);
        CreateTexture($n, 10, 0, 0, $p);
        $i += 1;
    }

    SetFont("default", 24, #FFFFFF, #000000, 500, AROUND);
    SetBacklog("Backlog entry for V-07 width check");
    CreateWindow("box1", 30, 0, 0, 600, 120, false);
    LoadText("main", "box1", "line1", 600, 120, 0, 0);
    Request("@line1", Enter);
    WaitText("@line1", null);
    WriteFile("gameplay_done.txt", String("%d", #global_marker));

<PRE box1>
[line1]
Gameplay paused here<K>
</PRE>
}
"#;
        let save_script = r#"
chapter main
{
    $SYSTEM_menu_save_enable = true;
    #global_marker = 10;
    CreateChoice("slot_bg");
    CreateColor("slot_bg/MouseUsual/hit", 10010, 0, 0, 800, 600, "BLACK");
    Request("slot_bg/MouseUsual/hit", Erase);

    Save(1);

    // D-20b pattern 1 (Totono / Muramasa SaveDialog2): left-click over underlying choice sets $SYSTEM_l_button_down
    $SYSTEM_l_button_down = false;
    select {
        if ($SYSTEM_l_button_down) { break; }
    }

    // D-20b pattern 2 (Demonbane ShowSaved): Request("SVED_EXIT", UnClickable) still dismisses on left-click
    CreateChoice("SVED_EXIT");
    CreateColor("SVED_EXIT/MouseUsual/hit", 10010, 0, 0, 800, 600, "BLACK");
    Request("SVED_EXIT", UnClickable);
    Request("SVED_EXIT/MouseUsual/hit", Erase);
    select {
        case SVED_EXIT { break; }
    }
    WriteFile("toasts_dismissed.txt", "ok");
    $SYSTEM_menu_save_enable = false;
}
"#;
        let load_script = r#"
chapter main
{
    #global_marker = 99;
    Load(1);
}
"#;
        let backlog_script = r#"
chapter main
{
    $SYSTEM_backlog_position_x = 60;
    $SYSTEM_backlog_position_y = 60;
    $SYSTEM_backlog_row_interval = 40;
    $SYSTEM_backlog_row_max = 12;
    $SYSTEM_backlog_character_width = 24;
    CreateBacklog("bl", 10010);
    while (!$SYSTEM_r_button_down) {
        Wait(16);
    }
}
"#;
        let menu_script = r#"
chapter main
{
    while (!$SYSTEM_r_button_down) { Wait(16); }
}
"#;
        fs::write(assets.join("nss/main.nss"), format!("\u{FEFF}{main_script}")).unwrap();
        fs::write(assets.join("nss/sys_save.nss"), format!("\u{FEFF}{save_script}")).unwrap();
        fs::write(assets.join("nss/sys_load.nss"), format!("\u{FEFF}{load_script}")).unwrap();
        fs::write(assets.join("nss/sys_backlog.nss"), format!("\u{FEFF}{backlog_script}")).unwrap();
        fs::write(assets.join("nss/sys_menu.nss"), format!("\u{FEFF}{menu_script}")).unwrap();

        let make_rt = || {
            let mut registry = AdapterRegistry::default();
            register(&mut registry).unwrap();
            let project = make_project(json!({
                "entry": "main.nss",
                "script_root": "nss",
                "encoding": "utf-8",
                "canvas": [800, 600],
                "font": "default",
                "platform": 100
            }));
            let mut rt = Runtime::with_asset_root(project, &assets, &writable, registry).unwrap();
            install_test_font(&mut rt, "default", "Gameplay paused hereBacklog entry for V-07 width check");
            rt.set_canvas_image_presenter(true);
            rt
        };
        let tick_once = |rt: &mut Runtime, input: InputFrame| -> Result<()> {
            rt.tick(16, input)?;
            rt.prepare_canvas_images(|request, _| {
                let [w, h] = request.size;
                Ok(Some(Arc::new(crysirror_core::service::MemoryAssetReader(
                    Arc::from(vec![160u8; (w * h * 4) as usize]),
                ))))
            })?;
            Ok(())
        };

        let mut rt = make_rt();
        // Wait until prepared, then verify D-21a: all 24 textures + dialogue arrive within 15 frames!
        for _ in 0..300 {
            tick_once(&mut rt, InputFrame::default()).unwrap();
            if diagnostics_json(&rt)["prepared"] == true {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        let mut ready_frames = 0;
        for f in 1..40 {
            tick_once(&mut rt, InputFrame::default()).unwrap();
            if diagnostics_json(&rt)["active_threads"]
                .to_string()
                .contains("w=text")
            {
                ready_frames = f;
                break;
            }
        }
        assert!(
            ready_frames > 0 && ready_frames <= 15,
            "D-21a: 24 CreateTexture calls must complete quickly via sync probe budget (got {ready_frames}f)"
        );

        let storage = rt.host.storage(ClientId(1)).unwrap();
        let d22 = crysirror_resource::read_all(
            storage
                .open_read(&VfsPath::new(Mount::Save, "d22.txt").unwrap())
                .unwrap()
                .as_ref(),
            1024,
        )
        .unwrap();
        assert_eq!(
            resource::decode(&d22, "auto").unwrap().trim(),
            "00:01:04|0.75|0",
            "D-22: integer division must truncate while float division stays fractional"
        );

        // D-21b + V-07: KeyB from system.ini opens sys_backlog.nss with width = 23*24 = 552
        tick_once(
            &mut rt,
            InputFrame {
                buttons_down: buttons::KEY_B,
                buttons_pressed: buttons::KEY_B,
                ..Default::default()
            },
        )
        .unwrap();
        for _ in 0..40 {
            tick_once(&mut rt, InputFrame::default()).unwrap();
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(
            diagnostics_json(&rt)["active_threads"]
                .to_string()
                .contains("sys_backlog"),
            "D-21b: system.ini [バックログ] script must bind KeyB"
        );
        let bl_width = (1..600u32).find_map(|id| {
            let l = rt.host.engine.layers.get(ClientId(1), id)?;
            (l.order[0] >= 500_000_000
                && l.order[1] == 1
                && matches!(&l.paint, crysirror_scene::layer::Paint::GlyphRun { glyphs, .. } if !glyphs.is_empty()))
            .then_some(l.rect[2])
        });
        assert_eq!(
            bl_width,
            Some(552.0),
            "V-07: backlog width must honor system.ini word_in_row=23 (23*24=552)"
        );
        tick_once(
            &mut rt,
            InputFrame {
                buttons_down: buttons::MOUSE_RIGHT,
                buttons_pressed: buttons::MOUSE_RIGHT,
                ..Default::default()
            },
        )
        .unwrap();
        for _ in 0..30 {
            tick_once(&mut rt, InputFrame::default()).unwrap();
        }

        // D-21b + D-20a + D-20b: KeyS from system.ini opens sys_save.nss -> Save(1) -> left-click dismisses both toast patterns!
        tick_once(
            &mut rt,
            InputFrame {
                buttons_down: buttons::KEY_S,
                buttons_pressed: buttons::KEY_S,
                ..Default::default()
            },
        )
        .unwrap();
        for _ in 0..60 {
            tick_once(&mut rt, InputFrame::default()).unwrap();
            std::thread::sleep(Duration::from_millis(2));
        }
        let slot1_bytes = crysirror_resource::read_all(
            storage
                .open_read(&VfsPath::new(Mount::Save, "n2system-v1/slots/0001.json").unwrap())
                .expect("slot 1 written")
                .as_ref(),
            4 * 1024 * 1024,
        )
        .unwrap();
        let slot1_json: Json = serde_json::from_slice(&slot1_bytes).unwrap();
        assert!(
            slot1_json["interrupt"].is_null(),
            "D-20a: slot 1 checkpoint must exclude active interrupt"
        );
        assert!(
            slot1_json["threads"]
                .as_array()
                .unwrap()
                .iter()
                .all(|t| t["interrupt"] == false),
            "D-20a: slot 1 checkpoint must contain zero interrupt threads"
        );
        assert_eq!(
            slot1_json["variables"]["SYSTEM_menu_save_enable"],
            json!({"Boolean": false}),
            "D-20a: transient interrupt menu enable vars must reset in saved checkpoint"
        );

        // Dismiss pattern 1 (SaveDialog2) with left-click over slot_bg choice
        tick_once(
            &mut rt,
            InputFrame {
                pointer_x: 400,
                pointer_y: 300,
                buttons_down: buttons::MOUSE_LEFT,
                buttons_pressed: buttons::MOUSE_LEFT,
            },
        )
        .unwrap();
        for _ in 0..20 {
            tick_once(&mut rt, InputFrame { pointer_x: 400, pointer_y: 300, ..Default::default() }).unwrap();
        }
        // Dismiss pattern 2 (SVED_EXIT UnClickable) with left-click
        tick_once(
            &mut rt,
            InputFrame {
                pointer_x: 400,
                pointer_y: 300,
                buttons_down: buttons::MOUSE_LEFT,
                buttons_pressed: buttons::MOUSE_LEFT,
            },
        )
        .unwrap();
        for _ in 0..40 {
            tick_once(&mut rt, InputFrame { pointer_x: 400, pointer_y: 300, ..Default::default() }).unwrap();
        }
        assert!(
            storage
                .metadata(Mount::Save, "toasts_dismissed.txt")
                .unwrap()
                .is_some(),
            "D-20b: left-click must dismiss both SaveDialog2 and UnClickable SVED_EXIT toasts; active={}",
            diagnostics_json(&rt)["active_threads"]
        );

        // D-20a: Fresh VM -> KeyL (sys_load.nss) sets #global_marker=99 and calls Load(1) ->
        // must restore directly into main::main gameplay (NOT sys_save!) and preserve live #global_marker=99!
        let mut rt2 = make_rt();
        for _ in 0..300 {
            tick_once(&mut rt2, InputFrame::default()).unwrap();
            if diagnostics_json(&rt2)["prepared"] == true {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        for _ in 0..20 {
            tick_once(&mut rt2, InputFrame::default()).unwrap();
        }
        tick_once(
            &mut rt2,
            InputFrame {
                buttons_down: buttons::KEY_L,
                buttons_pressed: buttons::KEY_L,
                ..Default::default()
            },
        )
        .unwrap();
        for _ in 0..80 {
            tick_once(&mut rt2, InputFrame::default()).unwrap();
            std::thread::sleep(Duration::from_millis(2));
        }
        let diag2 = diagnostics_json(&rt2);
        assert!(diag2["error"].is_null(), "fresh Load(1) error: {diag2}");
        let act2 = diag2["active_threads"].to_string();
        assert!(
            !act2.contains("sys_save") && !act2.contains("sys_load") && act2.contains("main::main"),
            "D-20a: fresh VM Load(1) must restore directly into main gameplay: {act2}"
        );

        // Advance gameplay past <K> and confirm live #global_marker=99 persisted across Load(1)
        for f in 0..80 {
            let mut inp = InputFrame::default();
            if f % 10 == 0 {
                inp.buttons_down = buttons::ENTER;
                inp.buttons_pressed = buttons::ENTER;
            }
            tick_once(&mut rt2, inp).unwrap();
            if rt2.all_halted() {
                break;
            }
        }
        assert!(rt2.all_halted(), "restored gameplay must complete cleanly");
        let st2 = rt2.host.storage(ClientId(1)).unwrap();
        let marker = crysirror_resource::read_all(
            st2.open_read(&VfsPath::new(Mount::Save, "gameplay_done.txt").unwrap())
                .unwrap()
                .as_ref(),
            1024,
        )
        .unwrap();
        assert_eq!(
            resource::decode(&marker, "auto").unwrap().trim(),
            "99",
            "live global # flags must persist across Load(slot)"
        );
    }

    #[test]
    fn wave6_d23_d24_d25_v08_regressions() {
        let dir = TempDir::new("wave6-regressions");
        let assets = dir.path().join("assets");
        let writable = dir.path().join("save");
        fs::create_dir_all(assets.join("nss")).unwrap();
        fs::create_dir_all(assets.join("cg")).unwrap();
        fs::create_dir_all(assets.join("voice")).unwrap();
        fs::create_dir_all(assets.join("system")).unwrap();
        fs::create_dir_all(&writable).unwrap();

        write_tiny_png(&assets.join("cg/btn.png"));
        // Minimal valid PCM WAV for <VOICE> tag so voice channel is created & played
        let mut wav = Vec::new();
        let samples = 441u32;
        let data_bytes = samples * 2;
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_bytes).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
        wav.extend_from_slice(&1u16.to_le_bytes()); // mono
        wav.extend_from_slice(&22050u32.to_le_bytes());
        wav.extend_from_slice(&44100u32.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_bytes.to_le_bytes());
        wav.resize(wav.len() + data_bytes as usize, 0);
        fs::write(assets.join("voice/v001.wav"), &wav).unwrap();
        // Dummy movie file (fails decode gracefully, but exercises media_id allocation past entity 1024!)
        fs::write(assets.join("cg/clip.mpg"), b"not-a-real-mpeg-stream-but-exists").unwrap();

        // System.ini without [バックログ] position overrides to verify V-08 defaults,
        // and with config=nss/sys_config.nss to verify call_chapter system-overlay cleanup.
        let ini = "[スクリプト]\r\nsave=nss/sys_save.nss\r\nload=nss/sys_load.nss\r\nconfig=nss/sys_config.nss\r\n[バックログ]\r\nscript=nss/sys_backlog.nss\r\n";
        let (ini_sjis, _, _) = encoding_rs::SHIFT_JIS.encode(ini);
        fs::write(assets.join("system/system.ini"), ini_sjis.as_ref()).unwrap();

        let main_script = r#"
function helper_two($a, $mode)
{
    if ($mode == "saved") {
        $last_mode = "SAVED";
        return;
    }
    $last_mode = "LOAD_ASK";
}

chapter main
{
    // D-24: call with 2 args setting $mode="saved", then call with 1 arg omitting $mode!
    helper_two("a", "saved");
    $r1 = $last_mode;
    helper_two("b");
    $r2 = $last_mode;
    WriteFile("d24.txt", $r1 + "|" + $r2);

    // D-23: allocate > 1050 transient entities so next entity.id > 1024, then CreateMovie!
    $i = 0;
    while ($i < 1060) {
        CreateColor("tmp", 10, 0, 0, 10, 10, #000000);
        Delete("tmp");
        $i++;
    }
    CreateMovie("mv", 100, 0, 0, false, false, "cg/clip.mpg");
    Delete("mv");
    WriteFile("d23.txt", "ok");

    // System overlay invoked via call_chapter without explicit Delete() must clean up on exit!
    call_chapter nss/sys_config.nss;

    // V-08: CreateBacklog with no SYSTEM_backlog_position_* vars must use non-zero defaults
    CreateBacklog("bl_default", 10100);

    // D-25: Dialogue with <VOICE> tag creates a voice Kind::Sound entity before Save(1)
    SetFont("default", 24, #FFFFFF, #000000, 500, RIGHTDOWN);
    CreateWindow("box", 100, 40, 420, 700, 120, false);
    LoadText("main", "box", "text001", 600, 120, 0, 0);
    Request("@text001", Enter);
    WaitText("@text001", null);
    WriteFile("d25_done.txt", "ok");

<PRE box>
[text001]
<VOICE name="hero" class="hero" src="voice/v001.wav">
Voiced dialogue line before save.<K>
</PRE>
}
"#;
        let save_script = "chapter main { Save(1); }\n";
        let load_script = "chapter main { Load(1); }\n";
        let config_script = r#"
chapter main
{
    CreateColor("overlay_leak", 101000, 0, 0, 800, 600, #000000);
    Wait(16);
}
"#;
        let backlog_script = "chapter main { Wait(16); }\n";
        fs::write(assets.join("nss/main.nss"), format!("\u{FEFF}{main_script}")).unwrap();
        fs::write(assets.join("nss/sys_save.nss"), format!("\u{FEFF}{save_script}")).unwrap();
        fs::write(assets.join("nss/sys_load.nss"), format!("\u{FEFF}{load_script}")).unwrap();
        fs::write(assets.join("nss/sys_config.nss"), format!("\u{FEFF}{config_script}")).unwrap();
        fs::write(assets.join("nss/sys_backlog.nss"), format!("\u{FEFF}{backlog_script}")).unwrap();

        let make_rt = || {
            let mut registry = AdapterRegistry::default();
            register(&mut registry).unwrap();
            let project = make_project(json!({
                "entry": "main.nss",
                "script_root": "nss",
                "encoding": "utf-8",
                "canvas": [800, 600],
                "font": "default",
                "platform": 100
            }));
            let mut rt = Runtime::with_asset_root(project, &assets, &writable, registry).unwrap();
            install_test_font(&mut rt, "default", "Voiced dialogue line before save.");
            rt.set_canvas_image_presenter(true);
            rt
        };
        let tick_once = |rt: &mut Runtime, input: InputFrame| -> Result<()> {
            rt.tick(16, input)?;
            rt.prepare_canvas_images(|request, _| {
                let [w, h] = request.size;
                Ok(Some(Arc::new(crysirror_core::service::MemoryAssetReader(
                    Arc::from(vec![160u8; (w * h * 4) as usize]),
                ))))
            })?;
            Ok(())
        };

        let mut rt = make_rt();
        for _ in 0..300 {
            tick_once(&mut rt, InputFrame::default()).unwrap();
            if diagnostics_json(&rt)["prepared"] == true {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        // Advance until main reaches <K> wait after D-24, D-23, V-08, and <VOICE> playback
        for _ in 0..160 {
            tick_once(&mut rt, InputFrame::default()).unwrap();
            std::thread::sleep(Duration::from_millis(1));
        }
        let d = diagnostics_json(&rt);
        assert!(d["error"].is_null(), "Wave 6 main error: {d}");

        let st = rt.host.storage(ClientId(1)).unwrap();
        let read_txt = |name: &str| {
            let bytes = crysirror_resource::read_all(
                st.open_read(&VfsPath::new(Mount::Save, name).unwrap())
                    .unwrap()
                    .as_ref(),
                1024,
            )
            .unwrap();
            resource::decode(&bytes, "auto").unwrap()
        };
        assert_eq!(
            read_txt("d24.txt").trim(),
            "SAVED|LOAD_ASK",
            "D-24: omitted trailing function parameters must reset to default 0"
        );
        assert_eq!(
            read_txt("d23.txt").trim(),
            "ok",
            "D-23: CreateMovie after >1024 entities must use recycled media slot id"
        );

        // Verify call_chapter system overlay (`sys_config.nss`) cleaned up its high-z layer on exit
        let leaked_overlay = (1..2000u32).any(|id| {
            rt.host
                .engine
                .layers
                .get(ClientId(1), id)
                .is_some_and(|l| l.order == [101000, 1])
        });
        assert!(
            !leaked_overlay,
            "call_chapter system overlay must destroy its un-deleted entities on return"
        );

        // V-08: Verify default backlog layer origin is (80, 90) on 800x600 (NOT (0, 0))
        let mut found_bl = None;
        for id in 1..2000u32 {
            if let Some(l) = rt.host.engine.layers.get(ClientId(1), id)
                && l.order == [10100, 1]
            {
                found_bl = Some(l.rect);
                break;
            }
        }
        let bl_rect = found_bl.expect("V-08 default backlog layer missing");
        assert!(
            bl_rect[0] >= 70.0 && bl_rect[1] >= 80.0,
            "V-08: omitted SYSTEM_backlog_position_* must not default to (0,0), got {bl_rect:?}"
        );

        // D-25: Save(1) via KeyS while <VOICE> entity exists, then Load(1) on fresh VM!
        tick_once(
            &mut rt,
            InputFrame {
                buttons_down: buttons::KEY_S,
                buttons_pressed: buttons::KEY_S,
                ..Default::default()
            },
        )
        .unwrap();
        for _ in 0..80 {
            tick_once(&mut rt, InputFrame::default()).unwrap();
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(
            st.metadata(Mount::Save, "n2system-v1/slots/0001.json")
                .unwrap()
                .is_some(),
            "D-25 slot 1 must exist"
        );

        let mut rt2 = make_rt();
        for _ in 0..300 {
            tick_once(&mut rt2, InputFrame::default()).unwrap();
            if diagnostics_json(&rt2)["prepared"] == true {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        for _ in 0..40 {
            tick_once(&mut rt2, InputFrame::default()).unwrap();
        }
        tick_once(
            &mut rt2,
            InputFrame {
                buttons_down: buttons::KEY_L,
                buttons_pressed: buttons::KEY_L,
                ..Default::default()
            },
        )
        .unwrap();
        for _ in 0..100 {
            tick_once(&mut rt2, InputFrame::default()).unwrap();
            std::thread::sleep(Duration::from_millis(2));
        }
        let d2 = diagnostics_json(&rt2);
        assert!(
            d2["error"].is_null(),
            "D-25: Load(1) with <VOICE> Kind::Sound must not crash with missing sound resource: {d2}"
        );
        for f in 0..80 {
            let mut inp = InputFrame::default();
            if f % 10 == 0 {
                inp.buttons_down = buttons::ENTER;
                inp.buttons_pressed = buttons::ENTER;
            }
            tick_once(&mut rt2, inp).unwrap();
            if rt2.all_halted() {
                break;
            }
        }
        assert!(rt2.all_halted(), "D-25 restored gameplay must complete cleanly");
        assert!(
            rt2.host
                .storage(ClientId(1))
                .unwrap()
                .metadata(Mount::Save, "d25_done.txt")
                .unwrap()
                .is_some(),
            "D-25 restored gameplay must advance past <K>"
        );
    }

    #[test]
    fn wave7_u01_to_u05_regressions() {
        let dir = TempDir::new("wave7");
        let assets = dir.0.join("assets");
        let writable = dir.0.join("writable");
        fs::create_dir_all(assets.join("nss")).unwrap();
        fs::create_dir_all(assets.join("cg")).unwrap();
        fs::create_dir_all(&writable).unwrap();

        let solid_png = crysirror_image::encode_png(&crysirror_image::ImageSurface {
            width: 32,
            height: 32,
            rgba: vec![200u8; 32 * 32 * 4],
        })
        .unwrap();
        fs::write(assets.join("cg/mask.png"), &solid_png).unwrap();
        fs::write(assets.join("cg/bg.png"), &solid_png).unwrap();

        let main_script = r#"
chapter main
{
    // U-01: CreateText(auto, auto) applies proportional size/2 ruby headroom
    // and +32px horizontal auto-width margin reported by ImageHorizon.
    SetFont("default", 24, #FFFFFF, #000000, 500, AROUND);
    CreateText("auto_txt", 20, 82, 471, auto, auto, "ABCD");
    CreateText("fixed_txt", 20, 82, 471, 200, 40, "ABCD");
    $auto_w = ImageHorizon("auto_txt");
    $fixed_w = ImageHorizon("fixed_txt");

    // U-03: LockVideo(true)...LockVideo(false) completes without screen capture.
    LockVideo(true);
    CreateColor("lv_box", 10, 0, 0, 100, 100, "RED");
    Move("lv_box", 0, 10, 20, null, true);
    LockVideo(false);

    // U-04: call_cut destroys unlocked child entities on exit while preserving
    // locked entities and parent-owned (@) entities; call_scene keeps entities.
    CreateWindow("win", 5, 0, 0, 800, 600, false);
    SetAlias("win", "win");
    call_cut cut_a;
    call_scene scene_keep;

    // U-05: CreateMask stencil propagation works with cached applied_stencils.
    CreateMask("msk", 30, 10, 20, "cg/mask.png", false);
    CreateTexture("msk/child1", 31, 0, 0, "cg/bg.png");
    Wait(16);
    Move("msk", 0, 40, 50, null, true);
    CreateTexture("msk/child2", 32, 0, 0, "cg/bg.png");

    // U-02: Dialogue with CTRL hold-skip lock check, script-latched CTRL skip,
    // and click/Esc cancel of $SYSTEM_skip + #SYSTEM_skip_express + $SYSTEM_text_auto.
    $SYSTEM_skip_lock = true;
    CreateWindow("dlg", 40, 0, 400, 800, 200, false);
    LoadText("main", "dlg", "t1", 800, 200, 0, 0);
    Request("@t1", Enter);
    WaitText("@t1", null);

    // Phase 2 of U-02: script latches $SYSTEM_skip on $SYSTEM_keydown_ctrl (like
    // Totono function.nss:4721); releasing CTRL must clear $SYSTEM_skip automatically.
    $SYSTEM_skip_lock = false;
    $ctrl_loop = true;
    while ($ctrl_loop) {
        if ($SYSTEM_keydown_ctrl) {
            $SYSTEM_skip = true;
            $ctrl_loop = false;
        }
        Wait(16);
    }
    Wait(64);
    $skip_after_ctrl_up = $SYSTEM_skip;

    // Phase 3 of U-02: explicit High Skip ($SYSTEM_skip + #SYSTEM_skip_express)
    // must be cancelled cleanly by a single click or Escape without triggering menu.
    $SYSTEM_skip = true;
    #SYSTEM_skip_express = true;
    $SYSTEM_text_auto = true;
    Wait(200);
    $skip_after_click = $SYSTEM_skip;
    $express_after_click = #SYSTEM_skip_express;
    $auto_after_click = $SYSTEM_text_auto;

    WriteFile("u01_u04_result.txt", $auto_w + "|" + $fixed_w + "|" + $skip_after_ctrl_up + "|" + $skip_after_click + "|" + $express_after_click + "|" + $auto_after_click);

<PRE dlg>
[t1]
Line1<K>

Line2<K>

</PRE>
}

cut cut_a
{
    CreateColor("cut_black", 20, 0, 0, 800, 600, "BLACK");
    CreateColor("cut_locked", 21, 0, 0, 50, 50, "BLUE");
    Request("cut_locked", Lock);
    CreateColor("@win/persist_bg", 10, 0, 0, 800, 600, "GREEN");
}

scene scene_keep
{
    CreateColor("scene_bg", 15, 0, 0, 100, 100, "YELLOW");
}
"#;
        fs::write(assets.join("nss/main.nss"), format!("\u{FEFF}{main_script}")).unwrap();

        let mut registry = AdapterRegistry::default();
        register(&mut registry).unwrap();
        let project = make_project(json!({
            "entry": "main.nss",
            "script_root": "nss",
            "encoding": "utf-8",
            "canvas": [800, 600],
            "font": "default",
            "platform": 100
        }));
        let mut rt = Runtime::with_asset_root(project, &assets, &writable, registry).unwrap();
        install_test_font(&mut rt, "default", "ABCDLine1234");
        rt.set_canvas_image_presenter(true);

        let capture_count = Arc::new(AtomicU64::new(0));
        let cap_ref = capture_count.clone();
        let tick_count_caps = move |rt: &mut Runtime, input: InputFrame| -> Result<()> {
            rt.tick_control(16, input)?;
            rt.prepare_canvas_images(|req, _| {
                cap_ref.fetch_add(1, Ordering::Relaxed);
                Ok(Some(Arc::new(crysirror_core::service::MemoryAssetReader(
                    Arc::from(vec![128u8; (req.size[0] * req.size[1] * 4) as usize]),
                ))))
            })?;
            Ok(())
        };

        for _ in 0..200 {
            tick_count_caps(&mut rt, InputFrame::default()).unwrap();
            if diagnostics_json(&rt)["prepared"] == true
                && diagnostics_json(&rt)["active_threads"]
                    .to_string()
                    .contains("t1")
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        // Let dialogue settle on Line1 <K>
        for _ in 0..25 {
            tick_count_caps(&mut rt, InputFrame::default()).unwrap();
        }
        assert!(
            diagnostics_json(&rt)["error"].is_null(),
            "wave7 error: {}",
            diagnostics_json(&rt)
        );

        // U-03: LockVideo(true)...LockVideo(false) must trigger 0 canvas captures!
        assert_eq!(
            capture_count.load(Ordering::Relaxed), 0,
            "U-03: LockVideo(true) must use presentation_pending(), not begin_screen_capture"
        );
        assert!(
            !rt.presentation_pending(),
            "U-03: presentation_pending must be false after LockVideo(false)"
        );

        // Inspect layers for U-01, U-04, U-05
        let mut auto_txt_layer = None;
        let mut fixed_txt_layer = None;
        let mut saw_cut_black = false;
        let mut saw_cut_locked = false;
        let mut saw_persist_bg = false;
        let mut saw_scene_bg = false;
        let mut mask_children_updated = 0u32;

        for id in 1..600u32 {
            let Some(l) = rt.host.engine.layers.get(ClientId(1), id) else {
                continue;
            };
            match &l.paint {
                crysirror_scene::layer::Paint::GlyphRun { glyphs, .. }
                    if l.order[0] == 20 && !glyphs.is_empty() =>
                {
                    if auto_txt_layer.is_none() {
                        auto_txt_layer = Some((l.rect, glyphs[0].baseline));
                    } else {
                        fixed_txt_layer = Some((l.rect, glyphs[0].baseline));
                    }
                }
                crysirror_scene::layer::Paint::Solid { color } if *color == [0, 0, 0, 255] && l.order[0] == 20 => {
                    saw_cut_black = true;
                }
                crysirror_scene::layer::Paint::Solid { color } if *color == [0, 0, 255, 255] && l.order[0] == 21 => {
                    saw_cut_locked = true;
                }
                crysirror_scene::layer::Paint::Solid { color } if *color == [0, 128, 0, 255] && l.order[0] == 10 => {
                    saw_persist_bg = true;
                }
                crysirror_scene::layer::Paint::Solid { color } if *color == [255, 255, 0, 255] && l.order[0] == 15 => {
                    saw_scene_bg = true;
                }
                crysirror_scene::layer::Paint::Image { asset, .. }
                    if asset.contains("bg.png") && (l.order[0] == 31 || l.order[0] == 32) =>
                {
                    if let Some(st) = l.filter.as_ref().and_then(|f| f.stencil.as_ref())
                        && st.origin == [0.0, 0.0]
                        && st.outside_zero
                    {
                        mask_children_updated += 1;
                    }
                }
                _ => {}
            }
        }
        let (auto_rect, auto_bl) = auto_txt_layer.expect("U-01 auto_txt missing");
        let (fixed_rect, _) = fixed_txt_layer.expect("U-01 fixed_txt missing");
        assert!(
            auto_bl[1] >= 12.0 && auto_bl[1] <= 16.0,
            "U-01: size-24 CreateText must reserve size/2=12px top headroom, got baseline={auto_bl:?}"
        );
        assert_eq!(
            auto_rect[2],
            fixed_rect[2] + 32.0,
            "U-01: auto-width CreateText must add 32px ImageHorizon padding: auto={auto_rect:?}, fixed={fixed_rect:?}"
        );
        assert!(
            !saw_cut_black,
            "U-04: unlocked entity created inside call_cut must be destroyed on cut exit"
        );
        assert!(
            saw_cut_locked,
            "U-04: Request(..., Lock) entity inside call_cut must survive cut exit"
        );
        assert!(
            saw_persist_bg,
            "U-04: parent-owned (@win/...) entity created inside call_cut must survive cut exit"
        );
        assert!(
            saw_scene_bg,
            "U-04: call_scene entities must remain alive on scene exit"
        );
        assert_eq!(
            mask_children_updated, 2,
            "U-05: both mask children must reflect moved mask origin [40, 50] via applied_stencils cache"
        );

        // U-02 Phase 1: While $SYSTEM_skip_lock = true, holding CTRL must NOT skip dialogue!
        for f in 0..20 {
            tick_count_caps(
                &mut rt,
                InputFrame {
                    buttons_down: buttons::CTRL,
                    buttons_pressed: if f == 0 { buttons::CTRL } else { 0 },
                    ..Default::default()
                },
            )
            .unwrap();
        }
        assert!(
            diagnostics_json(&rt)["active_threads"]
                .to_string()
                .contains("w=text"),
            "U-02: $SYSTEM_skip_lock=true must prevent CTRL hold-skip from advancing past dialogue: {}",
            diagnostics_json(&rt)
        );
        // Release CTRL and advance both lines of t1 cleanly via ENTER until WaitText completes.
        for _ in 0..5 {
            tick_count_caps(&mut rt, InputFrame::default()).unwrap();
        }
        for f in 0..100 {
            if !diagnostics_json(&rt)["active_threads"]
                .to_string()
                .contains("w=text")
            {
                break;
            }
            let mut inp = InputFrame::default();
            if f % 8 == 0 {
                inp.buttons_down = buttons::ENTER;
                inp.buttons_pressed = buttons::ENTER;
            }
            tick_count_caps(&mut rt, inp).unwrap();
        }
        assert!(
            !diagnostics_json(&rt)["active_threads"]
                .to_string()
                .contains("w=text"),
            "U-02: ENTER must advance past dialogue when unlocked: {}",
            diagnostics_json(&rt)
        );
        // U-02 Phase 2: Press+hold CTRL for 2 frames so the script sees $SYSTEM_keydown_ctrl
        // and latches $SYSTEM_skip=true, then release CTRL -> engine must clear $SYSTEM_skip!
        tick_count_caps(
            &mut rt,
            InputFrame {
                buttons_down: buttons::CTRL,
                buttons_pressed: buttons::CTRL,
                ..Default::default()
            },
        )
        .unwrap();
        tick_count_caps(
            &mut rt,
            InputFrame {
                buttons_down: buttons::CTRL,
                ..Default::default()
            },
        )
        .unwrap();
        for _ in 0..8 {
            tick_count_caps(&mut rt, InputFrame::default()).unwrap();
        }
        // U-02 Phase 3: Now in High Skip + Auto Wait(64); single MOUSE_LEFT click must clear all 3!
        tick_count_caps(
            &mut rt,
            InputFrame {
                pointer_x: 100,
                pointer_y: 100,
                buttons_down: buttons::MOUSE_LEFT,
                buttons_pressed: buttons::MOUSE_LEFT,
            },
        )
        .unwrap();
        for _ in 0..40 {
            tick_count_caps(&mut rt, InputFrame::default()).unwrap();
            if rt.all_halted() {
                break;
            }
        }
        assert!(rt.all_halted(), "wave7 script must complete cleanly");
        let storage = rt.host.storage(ClientId(1)).unwrap();
        let reader = storage
            .open_read(&VfsPath::new(Mount::Save, "u01_u04_result.txt").unwrap())
            .unwrap();
        let saved = String::from_utf8(crysirror_resource::read_all(reader.as_ref(), 4096).unwrap())
            .unwrap();
        let parts: Vec<&str> = saved.trim().split('|').collect();
        assert_eq!(parts.len(), 6, "unexpected wave7 result: {saved:?}");
        let auto_w: f32 = parts[0].parse().unwrap();
        let fixed_w: f32 = parts[1].parse().unwrap();
        assert_eq!(
            auto_w,
            fixed_w + 32.0,
            "U-01: ImageHorizon(auto_txt) must equal ImageHorizon(fixed_txt) + 32, got {saved:?}"
        );
        assert_eq!(
            parts[2], "false",
            "U-02: releasing CTRL after script latched $SYSTEM_skip must reset $SYSTEM_skip to false (got {saved:?})"
        );
        assert_eq!(
            (parts[3], parts[4], parts[5]),
            ("false", "false", "false"),
            "U-02: single left-click must cancel $SYSTEM_skip, #SYSTEM_skip_express, and $SYSTEM_text_auto (got {saved:?})"
        );
    }

    #[test]
    fn wave7b_u05c_gpu_particles_gpu_ripple_visibility_skip_and_incremental_text_fade() {
        let dir = TempDir::new("wave7b");
        let assets = dir.path().join("assets");
        let writable = dir.path().join("writable");
        fs::create_dir_all(assets.join("nss")).unwrap();
        fs::create_dir_all(assets.join("cg")).unwrap();
        fs::create_dir_all(&writable).unwrap();

        // 16x16 sprite for Drop particles + 64x64 background for GPU Ripple / Wave.
        let sprite_png = crysirror_image::encode_png(&crysirror_image::ImageSurface {
            width: 16,
            height: 16,
            rgba: vec![255u8; 16 * 16 * 4],
        })
        .unwrap();
        let bg_png = crysirror_image::encode_png(&crysirror_image::ImageSurface {
            width: 64,
            height: 64,
            rgba: vec![180u8; 64 * 64 * 4],
        })
        .unwrap();
        fs::write(assets.join("cg/spark.png"), &sprite_png).unwrap();
        fs::write(assets.join("cg/bg.png"), &bg_png).unwrap();

        let main_script = r#"
chapter main
{
    $SYSTEM_text_interval = 32;
    #SYSTEM_text_speed = 96;
    $SYSTEM_effect_drop_image = "cg/spark.png";
    $SYSTEM_effect_drop_dencity = 64;
    $SYSTEM_effect_rain_dencity = 32;

    CreateTexture("bg_ripple", 100, 0, 0, "cg/bg.png");
    DrawEffect("bg_ripple", 64, "Ripple", 0, 300, null);

    CreateTexture("bg_wave", 110, 0, 0, "cg/bg.png");
    DrawEffect("bg_wave", 64, "HighWave", 0, 200, null);

    CreateEffect("fx_drop", 200, 0, 0, 320, 240, "Drop");
    Request("fx_drop", AddRender);

    CreateEffect("fx_rain", 210, 0, 0, 320, 240, "Rain");

    // Dialogue page with incremental SetGlyphAlphas fade-in.
    SetFont("default", 24, #FFFFFF, #000000, 500, Around);
    CreateWindow("win", 300, 0, 0, 600, 120, false);
    LoadText("main", "win", "line1", 600, 120, 0, 0);
    Request("@line1", Enter);
    Wait(48);

    // Save slot 1 while GPU ripple + GPU particles are live, then wait for
    // ripple/particles to advance, then fade bg_ripple & fx_drop to 0 opacity.
    Save(1);
    Wait(160);
    Fade("bg_ripple", 0, 0, null, true);
    Fade("fx_drop", 0, 0, null, true);
    Wait(200);

    // Clear GPU ripple cleanly via target amount 0.
    Fade("bg_ripple", 0, 1000, null, true);
    DrawEffect("bg_ripple", 16, "Ripple", 300, 0, null);
    Wait(80);
    WaitText("@line1", null);

<PRE win>
[line1]
Incremental alpha reveal check!<K>

</PRE>
}
"#;
        fs::write(assets.join("nss/main.nss"), format!("\u{FEFF}{main_script}")).unwrap();

        let make_rt = || {
            let mut registry = AdapterRegistry::default();
            register(&mut registry).unwrap();
            let project = make_project(json!({
                "entry": "main.nss",
                "script_root": "nss",
                "encoding": "utf-8",
                "canvas": [800, 600],
                "font": "default",
                "platform": 100
            }));
            let mut rt = Runtime::with_asset_root(project, &assets, &writable, registry).unwrap();
            install_test_font(&mut rt, "default", "Incremental alpha reveal check!");
            rt.set_canvas_image_presenter(true);
            rt
        };

        let tick_once = |rt: &mut Runtime| {
            rt.tick(16, InputFrame::default()).unwrap();
            rt.prepare_canvas_images(|request, _| {
                let [w, h] = request.size;
                Ok(Some(Arc::new(crysirror_core::service::MemoryAssetReader(
                    Arc::from(vec![160u8; (w * h * 4) as usize]),
                ))))
            })
            .unwrap();
        };

        let mut rt = make_rt();
        for _ in 0..300 {
            tick_once(&mut rt);
            if diagnostics_json(&rt)["prepared"] == true {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }

        // Advance ~8 frames (~128ms) so GPU ripple, GPU wave, GPU drop/rain, and partial text fade are active.
        let mut saw_partial_glyph_alpha = false;
        for _ in 0..10 {
            tick_once(&mut rt);
            for id in 1..200u32 {
                if let Some(l) = rt.host.engine.layers.get(ClientId(1), id)
                    && let crysirror_scene::layer::Paint::GlyphRun { glyphs, .. } = &l.paint
                    && glyphs.len() >= 5
                {
                    let alphas: Vec<u8> = glyphs
                        .iter()
                        .map(|g| g.color.map_or(255, |c| c[3]))
                        .collect();
                    if alphas.iter().any(|&a| a > 0 && a < 255) {
                        saw_partial_glyph_alpha = true;
                    }
                }
            }
        }
        assert!(
            saw_partial_glyph_alpha,
            "incremental SetGlyphAlphas must produce smooth partial glyph alphas during reveal"
        );

        // Inspect live GPU effects before fade-out.
        let mut ripple_id = None;
        let mut wave_id = None;
        let mut drop_id = None;
        let mut rain_id = None;
        for id in 1..200u32 {
            let Some(l) = rt.host.engine.layers.get(ClientId(1), id) else {
                continue;
            };
            match (&l.paint, l.filter.as_ref().and_then(|f| f.distortion)) {
                (
                    crysirror_scene::layer::Paint::Image { asset, .. },
                    Some(crysirror_scene::layer::Distortion::RadialRipple { amplitude, .. }),
                ) => {
                    assert!(
                        !asset.starts_with("__image_resource/"),
                        "GPU RadialRipple must sample source image directly without CPU upload: {asset}"
                    );
                    assert!(amplitude > 0.0);
                    ripple_id = Some(id);
                }
                (
                    crysirror_scene::layer::Paint::Image { asset, .. },
                    Some(crysirror_scene::layer::Distortion::Wave { amplitude, .. }),
                ) => {
                    assert!(!asset.starts_with("__image_resource/"));
                    assert!(amplitude < 0.0, "GPU Wave amplitude sign must match row_shift");
                    wave_id = Some(id);
                }
                (crysirror_scene::layer::Paint::ProjectedMesh { frame, .. }, _) => {
                    assert_eq!(frame.parts.len(), 1, "GPU particles must batch into 1 Part");
                    assert_eq!(
                        l.clip,
                        Some([0., 0., 320., 240.]),
                        "GPU particle layer must clip to effect extent"
                    );
                    if frame.parts[0].texture.is_some() {
                        assert_eq!(
                            l.blend,
                            crysirror_scene::layer::Blend::Add,
                            "Drop with AddRender must use standard Blend::Add (not StoredByte) for 1-draw-call GPU batching"
                        );
                        drop_id = Some(id);
                    } else {
                        assert_eq!(l.blend, crysirror_scene::layer::Blend::Normal);
                        rain_id = Some(id);
                    }
                }
                _ => {}
            }
        }
        let ripple_id = ripple_id.expect("expected GPU Distortion::RadialRipple on bg_ripple");
        let _wave_id = wave_id.expect("expected GPU Distortion::Wave on bg_wave");
        let drop_id = drop_id.expect("expected GPU ProjectedMesh on fx_drop");
        let _rain_id = rain_id.expect("expected GPU ProjectedMesh on fx_rain");

        // Advance until Save(1) completes and bg_ripple & fx_drop are faded to opacity 0.
        for _ in 0..80 {
            tick_once(&mut rt);
            std::thread::sleep(Duration::from_millis(1));
            if rt.host.engine.layers.get(ClientId(1), ripple_id).unwrap().opacity == 0
                && rt.host.engine.layers.get(ClientId(1), drop_id).unwrap().opacity == 0
            {
                break;
            }
        }
        assert_eq!(
            rt.host.engine.layers.get(ClientId(1), ripple_id).unwrap().opacity,
            0,
            "bg_ripple should now be faded to opacity 0"
        );
        assert_eq!(
            rt.host.engine.layers.get(ClientId(1), drop_id).unwrap().opacity,
            0,
            "fx_drop should now be faded to opacity 0"
        );
        let frozen_ripple_dist = rt
            .host
            .engine
            .layers
            .get(ClientId(1), ripple_id)
            .unwrap()
            .filter
            .as_ref()
            .unwrap()
            .distortion;
        let frozen_drop_verts: Vec<[f32; 4]> = match &rt
            .host
            .engine
            .layers
            .get(ClientId(1), drop_id)
            .unwrap()
            .paint
        {
            crysirror_scene::layer::Paint::ProjectedMesh { frame, .. } => frame.parts[0]
                .vertices
                .iter()
                .map(|v| v.position)
                .collect(),
            _ => Vec::new(),
        };
        // Step 8 more frames (128ms > 32ms ripple & 42ms drop intervals): hidden/op=0 effects MUST NOT update!
        for _ in 0..8 {
            rt.tick(16, InputFrame::default()).unwrap();
        }
        assert_eq!(
            rt.host
                .engine
                .layers
                .get(ClientId(1), ripple_id)
                .unwrap()
                .filter
                .as_ref()
                .unwrap()
                .distortion,
            frozen_ripple_dist,
            "U-05c: op=0 GPU ripple must not advance phase or emit set_filter"
        );
        let after_drop_verts: Vec<[f32; 4]> = match &rt
            .host
            .engine
            .layers
            .get(ClientId(1), drop_id)
            .unwrap()
            .paint
        {
            crysirror_scene::layer::Paint::ProjectedMesh { frame, .. } => frame.parts[0]
                .vertices
                .iter()
                .map(|v| v.position)
                .collect(),
            _ => Vec::new(),
        };
        assert_eq!(
            after_drop_verts, frozen_drop_verts,
            "U-05c: op=0 GPU particles must skip updates"
        );

        // Advance past the fade-to-0 ripple removal and verify distortion clears cleanly to None.
        for _ in 0..60 {
            rt.tick(16, InputFrame::default()).unwrap();
            if rt
                .host
                .engine
                .layers
                .get(ClientId(1), ripple_id)
                .unwrap()
                .filter
                .as_ref()
                .and_then(|f| f.distortion)
                .is_none()
            {
                break;
            }
        }
        assert_eq!(
            rt.host
                .engine
                .layers
                .get(ClientId(1), ripple_id)
                .unwrap()
                .filter
                .as_ref()
                .and_then(|f| f.distortion),
            None,
            "DrawEffect Ripple to amount 0 must clear GPU filter.distortion cleanly"
        );

        // Let the 31-character staggered reveal (~1088ms) finish cleanly, then verify
        // full glyph alphas reached 255 on both fill and outline.
        for _ in 0..50 {
            tick_once(&mut rt);
        }
        let mut verified_full_text = false;
        for id in 1..200u32 {
            if let Some(l) = rt.host.engine.layers.get(ClientId(1), id)
                && let crysirror_scene::layer::Paint::GlyphRun { glyphs, .. } = &l.paint
                && glyphs.len() >= 10
            {
                assert!(
                    glyphs.iter().all(|g| g.color.map_or(255, |c| c[3]) == 255),
                    "completed SetGlyphAlphas reveal must reach 255 fill alpha"
                );
                assert!(
                    glyphs.iter().all(|g| g
                        .style
                        .as_ref()
                        .and_then(|s| s.outline.as_ref())
                        .is_none_or(|o| o.color[3] == 255)),
                    "completed SetGlyphAlphas reveal must reach 255 outline alpha"
                );
                verified_full_text = true;
            }
        }
        assert!(verified_full_text);

        // Verify Save(1) checkpoint has GPU ripple flag set and NO embedded CPU ripple PNG!
        let storage = rt.host.storage(ClientId(1)).unwrap();
        let slot1 = crysirror_resource::read_all(
            storage
                .open_read(&VfsPath::new(Mount::Save, "n2system-v1/slots/0001.json").unwrap())
                .unwrap()
                .as_ref(),
            4 * 1024 * 1024,
        )
        .unwrap();
        let slot1_json: Json = serde_json::from_slice(&slot1).unwrap();
        assert!(
            slot1_json["ripples"]
                .as_object()
                .unwrap()
                .values()
                .all(|r| r["gpu"] == true),
            "checkpoint must record GPU ripple mode"
        );
        assert!(
            slot1_json["embedded_images"].as_object().unwrap().is_empty(),
            "GPU ripple + GPU particles must embed zero CPU bitmaps in checkpoint"
        );
    }

    #[test]
    fn wave8_u06_u08_u09_u10_regressions() {
        let dir = TempDir::new("wave8");
        let assets = dir.0.join("assets");
        let writable = dir.0.join("writable");
        fs::create_dir_all(assets.join("nss")).unwrap();
        fs::create_dir_all(assets.join("cg")).unwrap();
        fs::create_dir_all(&writable).unwrap();

        // 400x300 image (120k px): HEAVY (24 passes) exceeds SHADE_PIXEL_PASS_BUDGET
        // (2.5M pixel-passes -> 20 passes/chunk -> 2 sequential chunks: 20+4).
        let (shade_w, shade_h) = (400u32, 300u32);
        let mut shade_rgba = Vec::with_capacity((shade_w * shade_h * 4) as usize);
        let mut seed = 0xCAFE_BABEu32;
        for _ in 0..(shade_w * shade_h * 4) {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            shade_rgba.push((seed >> 24) as u8);
        }
        let shade_surface = crysirror_image::ImageSurface {
            width: shade_w,
            height: shade_h,
            rgba: shade_rgba,
        };
        let shade_png = crysirror_image::encode_png(&shade_surface).unwrap();
        fs::write(assets.join("cg/shade_cg.png"), &shade_png).unwrap();

        let expected_shade = crysirror_image::feedback_box_blur::FeedbackBoxBlur {
            passes: 24,
            clipped_edges: false,
            skip_border_repair: false,
        }
        .apply(&shade_surface, &|| Ok(()))
        .unwrap();

        // Reuse real MPEG-1 fixture for MoviePlay z-order verification (U-08/U-09).
        let mpg_bytes = include_bytes!("../../crysirror-video/tests/fixtures/red_blue.mpg");
        fs::write(assets.join("cg/op.mpg"), mpg_bytes).unwrap();

        let main_script = r#"
chapter main
{
    // U-06: Chunked SetShade(HEAVY) completes bit-exact via WaitAction.
    CreateTexture("bg_shade", 10, 0, 0, "cg/shade_cg.png");
    SetShade("bg_shade", HEAVY);
    WaitAction("bg_shade", null);

    // U-10: Unstarted child LoadText inside a box must NOT deadlock WaitAction(box, null).
    CreateWindow("box_idle", 20, 0, 0, 400, 100, false);
    LoadText("main", "box_idle", "idle_blk", 400, 100, 0, 0);
    WaitAction("box_idle", null);
    Delete("box_idle");

    // U-10: Django TypeBegin pattern — Request(page, Enter) + WaitAction(page, null)
    // must wait for ALL paragraphs of the dialogue thread instead of auto-advancing.
    $before_wa = 1;
    CreateWindow("dlg", 30, 0, 400, 800, 200, false);
    LoadText("main", "dlg", "t1", 800, 200, 0, 0);
    Request("@t1", Enter);
    WaitAction("@t1", null);
    $after_wa = 1;

    // U-10: Legacy A key toggle without SetShortcut("A", ...).
    Wait(80);
    $auto_after_a = $SYSTEM_text_auto;
    Wait(80);
    $auto_after_click = $SYSTEM_text_auto;

    // U-08 / U-09: MoviePlay modal video layer must sort strictly above modal.root.
    MoviePlay("cg/op.mpg", true);

    WriteFile("wave8_result.txt", $after_wa + "|" + $auto_after_a + "|" + $auto_after_click);

<PRE idle_blk>
[idle_blk]
NeverStarted<K>
</PRE>

<PRE dlg>
[t1]
ParagraphOne<K>

ParagraphTwo<K>

</PRE>
}
"#;
        fs::write(assets.join("nss/main.nss"), format!("\u{FEFF}{main_script}")).unwrap();

        let mut registry = AdapterRegistry::default();
        register(&mut registry).unwrap();
        let project = make_project(json!({
            "entry": "main.nss",
            "script_root": "nss",
            "encoding": "utf-8",
            "canvas": [800, 600],
            "font": "default",
            "platform": 100
        }));
        let mut rt = Runtime::with_asset_root(project, &assets, &writable, registry).unwrap();
        install_test_font(&mut rt, "default", "ParagraphOneTwoNeverStarted");

        // Advance until dialogue t1 is active and waiting on ParagraphOne.
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        while std::time::Instant::now() < deadline {
            rt.tick_control(16, InputFrame::default()).unwrap();
            if diagnostics_json(&rt)["active_threads"]
                .to_string()
                .contains("w=line")
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(
            diagnostics_json(&rt)["error"].is_null(),
            "wave8 error: {}",
            diagnostics_json(&rt)
        );

        // Verify U-06: bg_shade finished HEAVY (24 passes) bit-exact with monolithic blur!
        let mut shade_asset = None;
        for id in 1..200u32 {
            if let Some(l) = rt.host.engine.layers.get(ClientId(1), id)
                && l.order[0] == 10
                && let crysirror_scene::layer::Paint::Image { asset, .. } = &l.paint
                && asset != "cg/shade_cg.png"
            {
                shade_asset = Some(asset.clone());
                break;
            }
        }
        let shade_asset = shade_asset.expect("U-06: shaded bg_shade layer asset missing");
        let published = rt
            .host
            .published_image_resource(ClientId(1), &shade_asset)
            .unwrap()
            .expect("U-06: published shade image missing");
        assert_eq!(published.size(), [shade_w, shade_h]);
        assert_eq!(
            published.rgba().as_ref(),
            expected_shade.rgba.as_slice(),
            "U-06: chunked SetShade(HEAVY) output must be 100% bit-exact with monolithic blur"
        );

        // Verify U-10: 50 idle frames with NO input must NOT auto-advance past WaitAction!
        for _ in 0..50 {
            rt.tick_control(16, InputFrame::default()).unwrap();
        }
        let diag_idle = diagnostics_json(&rt);
        assert!(
            diag_idle["active_threads"].to_string().contains("w=actions")
                && diag_idle["active_threads"].to_string().contains("w=line"),
            "U-10: WaitAction(@t1, null) must remain blocked while dialogue thread waits on ParagraphOne: {diag_idle}"
        );

        // Verify U-10: holding CTRL advances ParagraphOne, then releasing CTRL stops cleanly on ParagraphTwo!
        for f in 0..2 {
            rt.tick_control(
                16,
                InputFrame {
                    buttons_down: buttons::CTRL,
                    buttons_pressed: if f == 0 { buttons::CTRL } else { 0 },
                    ..Default::default()
                },
            )
            .unwrap();
        }
        for _ in 0..40 {
            rt.tick_control(16, InputFrame::default()).unwrap();
        }
        let diag_after_ctrl = diagnostics_json(&rt);
        assert!(
            diag_after_ctrl["active_threads"]
                .to_string()
                .contains("w=actions")
                && diag_after_ctrl["active_threads"]
                    .to_string()
                    .contains("w=line"),
            "U-10: releasing CTRL must NOT keep auto-advancing past ParagraphTwo: {diag_after_ctrl}"
        );

        // Advance ParagraphTwo with ENTER so WaitAction(@t1, null) completes cleanly!
        for f in 0..60 {
            if !diagnostics_json(&rt)["active_threads"]
                .to_string()
                .contains("w=actions")
            {
                break;
            }
            let mut inp = InputFrame::default();
            if f % 8 == 0 {
                inp.buttons_down = buttons::ENTER;
                inp.buttons_pressed = buttons::ENTER;
            }
            rt.tick_control(16, inp).unwrap();
        }
        assert!(
            !diagnostics_json(&rt)["active_threads"]
                .to_string()
                .contains("w=actions"),
            "U-10: WaitAction must complete cleanly after final paragraph: {}",
            diagnostics_json(&rt)
        );

        // Verify U-10 legacy A toggle: press KEY_A during first Wait(80), then MOUSE_LEFT during second Wait(80).
        rt.tick_control(
            16,
            InputFrame {
                buttons_down: buttons::KEY_A,
                buttons_pressed: buttons::KEY_A,
                ..Default::default()
            },
        )
        .unwrap();
        for _ in 0..5 {
            rt.tick_control(16, InputFrame::default()).unwrap();
        }
        rt.tick_control(
            16,
            InputFrame {
                buttons_down: buttons::MOUSE_LEFT,
                buttons_pressed: buttons::MOUSE_LEFT,
                ..Default::default()
            },
        )
        .unwrap();

        // Advance into MoviePlay and verify U-08/U-09 z-order (modal.root < video)!
        let mut saw_movie_order_ok = false;
        for _ in 0..200 {
            rt.tick(16, InputFrame::default()).unwrap();
            let mut modal_root_order = None;
            let mut video_order = None;
            for id in 1..600u32 {
                let Some(l) = rt.host.engine.layers.get(ClientId(1), id) else {
                    continue;
                };
                if matches!(
                    l.paint,
                    crysirror_scene::layer::Paint::Solid {
                        color: [0, 0, 0, 255]
                    }
                ) && l.order == [i32::MAX, 0]
                {
                    modal_root_order = Some(l.order);
                }
                if let crysirror_scene::layer::Paint::Image { asset, .. } = &l.paint
                    && asset.starts_with("__surface/")
                {
                    video_order = Some(l.order);
                }
            }
            if let (Some(root_ord), Some(vid_ord)) = (modal_root_order, video_order) {
                assert!(
                    vid_ord > root_ord,
                    "U-08/U-09: MoviePlay video layer order {vid_ord:?} must be strictly > modal.root {root_ord:?}"
                );
                assert_eq!(vid_ord, [i32::MAX, 1]);
                // Verify actual submitted draw order in LayerSystem::frame():
                // video Image(__surface/...) must draw AFTER opaque black modal.root!
                let frame = rt.host.engine.layers.frame([800, 600]).unwrap();
                let root_idx = frame.iter().position(|p| {
                    matches!(
                        p.paint,
                        crysirror_scene::layer::Paint::Solid {
                            color: [0, 0, 0, 255]
                        }
                    )
                });
                let vid_idx = frame.iter().position(|p| {
                    matches!(&p.paint, crysirror_scene::layer::Paint::Image { asset, .. } if asset.starts_with("__surface/"))
                });
                assert!(
                    vid_idx.is_some() && root_idx.is_some() && vid_idx > root_idx,
                    "U-08/U-09: video primitive ({vid_idx:?}) must draw AFTER black modal.root ({root_idx:?})"
                );
                saw_movie_order_ok = true;
                // Skip out of MoviePlay so script finishes and writes wave8_result.txt.
                rt.tick(
                    16,
                    InputFrame {
                        buttons_down: buttons::MOUSE_LEFT,
                        buttons_pressed: buttons::MOUSE_LEFT,
                        ..Default::default()
                    },
                )
                .unwrap();
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(
            saw_movie_order_ok,
            "U-08/U-09: never observed MoviePlay video surface above modal.root"
        );

        for _ in 0..100 {
            rt.tick(16, InputFrame::default()).unwrap();
            if rt.all_halted() {
                break;
            }
        }
        assert!(
            rt.all_halted(),
            "wave8 script did not halt cleanly: {}",
            diagnostics_json(&rt)
        );
        let storage = rt.host.storage(ClientId(1)).unwrap();
        let reader = storage
            .open_read(&VfsPath::new(Mount::Save, "wave8_result.txt").unwrap())
            .unwrap();
        let saved = String::from_utf8(crysirror_resource::read_all(reader.as_ref(), 4096).unwrap())
            .unwrap();
        assert_eq!(
            saved.trim(),
            "1|true|false",
            "U-10: expected after_wa=1, auto_after_a=true, auto_after_click=false, got {saved:?}"
        );
    }

    #[test]
    fn wave8b_sync_image_probes_defers_cold_wan_misses_to_async_pool() {
        use std::collections::BTreeMap;
        use std::sync::Mutex;
        use std::thread::ThreadId;

        let dir = TempDir::new("wave8b_cold_probe");
        let assets = dir.0.join("assets");
        let writable = dir.0.join("writable");
        fs::create_dir_all(assets.join("nss")).unwrap();
        fs::create_dir_all(assets.join("cg")).unwrap();
        fs::create_dir_all(&writable).unwrap();

        let warm_png = crysirror_image::encode_png(&crysirror_image::ImageSurface {
            width: 32,
            height: 24,
            rgba: vec![180u8; 32 * 24 * 4],
        })
        .unwrap();
        let cold_png = crysirror_image::encode_png(&crysirror_image::ImageSurface {
            width: 48,
            height: 16,
            rgba: vec![90u8; 48 * 16 * 4],
        })
        .unwrap();
        let main_script = r#"
chapter main
{
    CreateTexture("warm", 10, 0, 0, "cg/warm_bg.png");
    CreateTexture("cold", 11, 0, 0, "cg/cold_bg.png");
    $w1 = ImageHorizon("warm");
    $h1 = ImageVertical("warm");
    $w2 = ImageHorizon("cold");
    $h2 = ImageVertical("cold");
    WriteFile("probe_result.txt", $w1 + "x" + $h1 + "|" + $w2 + "x" + $h2);
}
"#;
        let script_bytes: Arc<[u8]> = Arc::from(format!("\u{FEFF}{main_script}").into_bytes());

        struct WanMockStorage {
            files: BTreeMap<String, Arc<[u8]>>,
            saves: Mutex<BTreeMap<String, Vec<u8>>>,
            open_threads: Arc<Mutex<Vec<(String, ThreadId)>>>,
        }
        impl crysirror_core::service::ClientStorage for WanMockStorage {
            fn metadata(
                &self,
                mount: Mount,
                relative: &str,
            ) -> crysirror_core::Result<Option<crysirror_core::service::StorageMetadata>> {
                let file_size = match mount {
                    Mount::Asset => self.files.get(relative).map(|b| b.len() as u64),
                    Mount::Save | Mount::Cache => self
                        .saves
                        .lock()
                        .unwrap()
                        .get(relative)
                        .map(|b| b.len() as u64),
                };
                if let Some(size) = file_size {
                    return Ok(Some(crysirror_core::service::StorageMetadata {
                        is_directory: false,
                        size: Some(size),
                        created_ms: None,
                        modified_ms: None,
                        accessed_ms: None,
                    }));
                }
                if mount == Mount::Asset {
                    let prefix = if relative.is_empty() {
                        String::new()
                    } else {
                        format!("{relative}/")
                    };
                    if self.files.keys().any(|k| k.starts_with(&prefix)) {
                        return Ok(Some(crysirror_core::service::StorageMetadata {
                            is_directory: true,
                            size: None,
                            created_ms: None,
                            modified_ms: None,
                            accessed_ms: None,
                        }));
                    }
                }
                Ok(None)
            }
            fn read(&self, path: &VfsPath) -> crysirror_core::Result<Vec<u8>> {
                match path.mount() {
                    Mount::Asset => self
                        .files
                        .get(path.relative())
                        .map(|b| b.to_vec())
                        .ok_or(crysirror_core::Error::NotFound),
                    Mount::Save | Mount::Cache => self
                        .saves
                        .lock()
                        .unwrap()
                        .get(path.relative())
                        .cloned()
                        .ok_or(crysirror_core::Error::NotFound),
                }
            }
            fn open_asset(
                &self,
                path: &VfsPath,
            ) -> crysirror_core::Result<Arc<dyn crysirror_core::service::AssetReader>> {
                if path.mount() != Mount::Asset {
                    return Err(crysirror_core::Error::ReadOnly);
                }
                self.open_threads
                    .lock()
                    .unwrap()
                    .push((path.relative().to_owned(), std::thread::current().id()));
                let bytes = self
                    .files
                    .get(path.relative())
                    .cloned()
                    .ok_or(crysirror_core::Error::NotFound)?;
                Ok(Arc::new(crysirror_core::service::MemoryAssetReader(bytes)))
            }
            fn open_read(
                &self,
                path: &VfsPath,
            ) -> crysirror_core::Result<Arc<dyn crysirror_core::service::AssetReader>> {
                if path.mount() == Mount::Asset {
                    return self.open_asset(path);
                }
                let bytes = self
                    .saves
                    .lock()
                    .unwrap()
                    .get(path.relative())
                    .cloned()
                    .ok_or(crysirror_core::Error::NotFound)?;
                Ok(Arc::new(crysirror_core::service::MemoryAssetReader(
                    Arc::from(bytes),
                )))
            }
            fn asset_backing_extent(&self, path: &VfsPath) -> Option<(u32, u64, u64)> {
                let bytes = self.files.get(path.relative())?;
                Some((9, 0, bytes.len() as u64))
            }
            fn is_asset_range_cached(&self, path: &VfsPath, _max_len: u64) -> bool {
                // Simulate cold WAN miss for cg/cold_bg.png, warm cache for everything else.
                path.relative() != "cg/cold_bg.png"
            }
            fn write_atomic(&self, path: &VfsPath, data: &[u8]) -> crysirror_core::Result<()> {
                self.saves
                    .lock()
                    .unwrap()
                    .insert(path.relative().to_owned(), data.to_vec());
                Ok(())
            }
            fn remove(&self, path: &VfsPath) -> crysirror_core::Result<()> {
                self.saves.lock().unwrap().remove(path.relative());
                Ok(())
            }
            fn list(&self, mount: Mount, dir: &str) -> crysirror_core::Result<Vec<String>> {
                if mount != Mount::Asset {
                    return Ok(Vec::new());
                }
                let prefix = if dir.is_empty() {
                    String::new()
                } else {
                    format!("{dir}/")
                };
                let mut entries = std::collections::BTreeSet::new();
                for key in self.files.keys() {
                    if let Some(rest) = key.strip_prefix(&prefix) {
                        if let Some(head) = rest.split('/').next()
                            && !head.is_empty()
                        {
                            entries.insert(head.to_owned());
                        }
                    }
                }
                Ok(entries.into_iter().collect())
            }
        }

        let open_threads = Arc::new(Mutex::new(Vec::new()));
        let mut files = BTreeMap::new();
        files.insert("nss/main.nss".to_owned(), script_bytes);
        files.insert("cg/warm_bg.png".to_owned(), Arc::from(warm_png));
        files.insert("cg/cold_bg.png".to_owned(), Arc::from(cold_png));
        let storage: Arc<dyn crysirror_core::service::ClientStorage> = Arc::new(WanMockStorage {
            files,
            saves: Mutex::new(BTreeMap::new()),
            open_threads: open_threads.clone(),
        });

        let mut registry = AdapterRegistry::default();
        register(&mut registry).unwrap();
        let project = make_project(json!({
            "entry": "main.nss",
            "script_root": "nss",
            "encoding": "utf-8",
            "canvas": [800, 600],
            "font": "default",
            "platform": 100
        }));
        let mut rt = Runtime::with_storage(
            project,
            storage.clone(),
            BTreeMap::from([(ClientId(1), storage.clone())]),
            registry,
        )
        .unwrap();
        let main_tid = std::thread::current().id();
        for _ in 0..200 {
            rt.tick_control(16, InputFrame::default()).unwrap();
            if rt.all_halted() {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(
            rt.all_halted(),
            "wave8b cold-probe script did not halt: {}",
            diagnostics_json(&rt)
        );
        let saved = String::from_utf8(
            storage
                .read(&VfsPath::new(Mount::Save, "probe_result.txt").unwrap())
                .unwrap(),
        )
        .unwrap();
        assert_eq!(saved.trim(), "32x24|48x16");

        let log = open_threads.lock().unwrap();
        let warm_opens: Vec<_> = log
            .iter()
            .filter(|(p, _)| p == "cg/warm_bg.png")
            .map(|(_, tid)| *tid)
            .collect();
        let cold_opens: Vec<_> = log
            .iter()
            .filter(|(p, _)| p == "cg/cold_bg.png")
            .map(|(_, tid)| *tid)
            .collect();
        assert!(
            warm_opens.contains(&main_tid),
            "warm cg/warm_bg.png should hit synchronous header fast path on owner thread: {warm_opens:?}"
        );
        assert!(
            !cold_opens.is_empty() && cold_opens.iter().all(|tid| *tid != main_tid),
            "cold cg/cold_bg.png must defer header probe to async pool instead of blocking owner thread: {cold_opens:?}"
        );
    }
}

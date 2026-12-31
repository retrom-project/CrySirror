// SPDX-License-Identifier: MPL-2.0
//! Universal N2System game detection & range-backed archive mounting over
//! `HostFileTable`. Supports dynamic NTFS ASCII-sorted multi-NPA mounting,
//! generic two-tier PE + known-header key extraction, mixed-encoding
//! `system.ini`, unpacked `nss/` layouts, active `.retrom/` overlays, and
//! non-fatal font discovery with CJK priority fallback.
use anyhow::{Context, Result, bail, ensure};
use crysirror_core::{
    path::{Mount, VfsPath},
    service::{AssetReader, ClientStorage},
    state::ClientId,
};
use crysirror_n2system::{
    archive::ArchiveMaterial,
    pe_keys::{ExtractedArchiveKeys, extract_npa_keys, infer_canvas_from_source, parse_system_ini},
};
use crysirror_resource::{ArchiveMount, DecodeContext, MemoryKeyProvider};
use crysirror_retrom_web::{
    is_tool_exe, is_valid_font_header, normalize_text_encoding, safe_font_alias,
    storage::{
        AssetLayer, HostFile, HostFileTable, SaveHook, WebClientStorage, normalize_rel,
        partition_host_files,
    },
};
use crysirror_runtime::Project;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

const MAX_ARCHIVES: usize = 128;
const MAX_LOOSE_FONTS: usize = 16;
const MAX_FONT_BYTES: u64 = 32 * 1024 * 1024;
const VIRTUAL_NPA_PERM_PATH: &str = "__retrom_n2/npa-permutation.bin";
const VIRTUAL_NPA_DATA_KEY_PATH: &str = "__retrom_n2/npa-data-key.bin";
const VIRTUAL_NPF_PERM_PATH: &str = "__retrom_n2/npf-permutation.bin";

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LaunchConfig {
    #[serde(default)]
    pub text_encoding: Option<String>,
    #[serde(default)]
    pub overlay_roots: Vec<String>,
    #[serde(default)]
    pub prefer_webgl2: bool,
    #[serde(default)]
    pub video_mode: Option<String>,
}

pub struct DetectedN2System {
    pub project: Project,
    pub storage: Arc<WebClientStorage>,
    pub canvas: [u32; 2],
    pub archive_count: usize,
    pub entry_count: usize,
    pub entry_script: String,
    pub script_root: String,
    pub overlay_roots: Vec<String>,
    pub text_encoding: String,
    pub font_priority: bool,
    pub key_source: &'static str,
    pub loose_fonts: Vec<(String, HostFile)>,
    pub packed_fonts: Vec<(String, Vec<u8>)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NitroArchiveKind {
    Npa,
    NpaSg,
    Npk2,
    Pak,
}

impl NitroArchiveKind {
    fn format_id(self) -> &'static str {
        match self {
            Self::Npa => "nitroplus/npa",
            Self::NpaSg => "nitroplus/npa-sg",
            Self::Npk2 => "nitroplus/npk2",
            Self::Pak => "nitroplus/pak",
        }
    }
}

/// Infer the VFS bank mount prefix for an N2System archive filename.
/// Examples:
/// - `cg.npa`, `cg-1.npa`, `cg-out.npa`, `cg-patch.npa`, `cg2.npa` -> `"cg"`
/// - `nss.npa`, `nss-1.npa` -> `"nss"`
/// - `system.npa`, `system-1.npa` -> `"system"`
/// - `sound2.npa` -> `"sound"`, `voice2.npa` -> `"voice"`, `ex-out.npa` -> `"ex"`
pub fn infer_bank_prefix(filename: &str) -> String {
    let base = filename.rsplit('/').next().unwrap_or(filename);
    let stem = base.rsplit_once('.').map(|(s, _)| s).unwrap_or(base);
    let head = stem
        .split(['-', '_'])
        .next()
        .unwrap_or(stem)
        .trim_end_matches(|c: char| c.is_ascii_digit());
    if head.is_empty() {
        stem.to_ascii_lowercase()
    } else {
        head.to_ascii_lowercase()
    }
}

/// NTFS case-insensitive ASCII sort key (`'-'` 0x2D < `'.'` 0x2E < `'0'..'9'` < `'a'..'z'`),
/// matching native N2System archive precedence so `cg-1.npa`, `cg-out.npa`,
/// `cg-patch.npa`, `nss-1.npa`, `system-1.npa`, and `ex-out.npa` naturally shadow
/// base `cg.npa`, `nss.npa`, `system.npa`, and `ex.npa`.
pub fn ntfs_archive_sort_key(rel_path: &str) -> String {
    let base = rel_path.rsplit('/').next().unwrap_or(rel_path);
    base.to_ascii_lowercase()
}

fn sniff_archive_kind(rel_path: &str, reader: &dyn AssetReader) -> Option<NitroArchiveKind> {
    let lower = rel_path.to_ascii_lowercase();
    let mut head = [0u8; 16];
    let n = reader.read_at(0, &mut head).ok()?;
    if n >= 7 && &head[..7] == b"NPA\x01\0\0\0" {
        return Some(NitroArchiveKind::Npa);
    }
    if n >= 4 && &head[..4] == b"NPK2" {
        return Some(NitroArchiveKind::Npk2);
    }
    // Reject 1st-gen Nitro+ Player `ARCV` containers (`.PK2`/`.chs`) explicitly.
    if n >= 4 && &head[..4] == b"ARCV" {
        return None;
    }
    if lower.ends_with(".pak") && n >= 4 && &head[..4] == b"\x02\0\0\0" {
        return Some(NitroArchiveKind::Pak);
    }
    if lower.ends_with(".npa") && n >= 8 {
        if let Some(fmt) = crysirror_formats_arc::legacy_archive("nitroplus/npa-sg") {
            if fmt.probe(reader).is_ok_and(|p| p.confidence > 0) {
                return Some(NitroArchiveKind::NpaSg);
            }
        }
    }
    None
}

fn npa_header_encrypted(reader: &dyn AssetReader) -> bool {
    let mut hdr = [0u8; 17];
    reader.read_at(0, &mut hdr).ok() == Some(17)
        && &hdr[..7] == b"NPA\x01\0\0\0"
        && hdr[16] != 0
}

fn is_mz_file(file: &HostFile) -> bool {
    let mut magic = [0u8; 2];
    file.reader.read_at(0, &mut magic).ok() == Some(2) && &magic == b"MZ"
}

fn looks_like_gbk_text(bytes: &[u8]) -> bool {
    if bytes.is_empty() || std::str::from_utf8(bytes).is_ok() {
        return false;
    }
    let (sjis, sjis_err) = encoding_rs::SHIFT_JIS.decode_without_bom_handling(bytes);
    let (gbk, gbk_err) = encoding_rs::GB18030.decode_without_bom_handling(bytes);
    let sjis_kana = sjis
        .chars()
        .filter(|&c| matches!(c, '\u{3041}'..='\u{3096}' | '\u{30A1}'..='\u{30FA}' | '\u{30FC}'))
        .count();
    let sjis_hw_kana = sjis
        .chars()
        .filter(|&c| matches!(c, '\u{FF61}'..='\u{FF9F}'))
        .count();
    if sjis_kana >= 8 && !sjis_err && sjis_hw_kana * 6 <= sjis_kana {
        return false;
    }
    let sjis_rep = sjis.chars().filter(|&c| c == '\u{FFFD}').count();
    let gbk_rep = gbk.chars().filter(|&c| c == '\u{FFFD}').count();
    let gbk_cjk = gbk
        .chars()
        .filter(|&c| matches!(c, '\u{4E00}'..='\u{9FFF}'))
        .count();
    (gbk_cjk > 0 && (!gbk_err || gbk_rep < sjis_rep))
        || (sjis_hw_kana > sjis_kana && gbk_cjk > 0)
}

fn has_simplified_chinese_font_hint(face: Option<&str>) -> bool {
    let Some(face) = face else {
        return false;
    };
    let clean = face.trim().trim_start_matches('@');
    [
        "黑体",
        "宋体",
        "微软雅黑",
        "楷体",
        "仿宋",
        "simhei",
        "simsun",
        "microsoft yahei",
        "noto sans sc",
        "source han sans sc",
    ]
    .iter()
    .any(|hint| clean.to_ascii_lowercase().contains(hint))
}

fn find_caller_npa_material(
    overlay_buckets: &[Vec<(String, HostFile)>],
    base_by_lower: &BTreeMap<String, &HostFile>,
) -> Option<ExtractedArchiveKeys> {
    let find_bytes = |rel_lower: &str, expected: u64| -> Option<Vec<u8>> {
        for bucket in overlay_buckets {
            if let Some((_, host)) = bucket
                .iter()
                .find(|(r, _)| r.eq_ignore_ascii_case(rel_lower))
            {
                if host.size == expected {
                    return crysirror_resource::read_all(host.reader.as_ref(), expected).ok();
                }
            }
        }
        let host = base_by_lower.get(rel_lower)?;
        if host.size != expected {
            return None;
        }
        crysirror_resource::read_all(host.reader.as_ref(), expected).ok()
    };

    let perm_bytes = find_bytes(".crysirror/private-npa-permutation.bin", 256)?;
    let key_bytes = find_bytes(".crysirror/private-npa-data-key.bin", 4)?;
    let perm: [u8; 256] = perm_bytes.try_into().ok()?;
    let data_key = u32::from_le_bytes(key_bytes.try_into().ok()?);
    let npf = find_bytes(".crysirror/private-npf-permutation.bin", 256)
        .and_then(|b| <[u8; 256]>::try_from(b).ok());

    Some(ExtractedArchiveKeys {
        npa_permutation: Some(perm),
        npa_data_key: Some(data_key),
        npf_permutation: npf,
        ..Default::default()
    })
}

/// Detect an N2System installation directly from the host's range-backed file
/// table and construct the mounted `Project` and `WebClientStorage`.
pub fn detect_and_mount(
    table: &HostFileTable,
    config: &LaunchConfig,
    initial_saves: Vec<(String, Vec<u8>)>,
    save_hook: Option<SaveHook>,
    has_overlay_font: bool,
    text_hook_font_priority: bool,
) -> Result<DetectedN2System> {
    let overlay_roots: Vec<String> = config
        .overlay_roots
        .iter()
        .map(|r| normalize_rel(r))
        .filter(|r| !r.is_empty())
        .collect();

    let (base_files, overlay_buckets) = partition_host_files(table, &overlay_roots);

    let mut base_by_lower: BTreeMap<String, &HostFile> = BTreeMap::new();
    for file in &base_files {
        let norm = normalize_rel(&file.path);
        base_by_lower
            .entry(norm.to_ascii_lowercase())
            .or_insert(*file);
    }

    // Discover Nitroplus root-level archives in base and active overlay roots.
    let mut base_archives: Vec<(HostFile, String, NitroArchiveKind)> = Vec::new();
    for file in &base_files {
        let norm = normalize_rel(&file.path);
        if norm.contains('/') {
            continue;
        }
        let lower = norm.to_ascii_lowercase();
        if !(lower.ends_with(".npa") || lower.ends_with(".npk") || lower.ends_with(".pak")) {
            continue;
        }
        if let Some(kind) = sniff_archive_kind(&norm, file.reader.as_ref()) {
            base_archives.push(((*file).clone(), norm, kind));
        }
    }
    base_archives.sort_by_key(|(_, rel, _)| ntfs_archive_sort_key(rel));

    // Overlay archives: earlier overlay root wins over later overlay root; within
    // each overlay root, NTFS ASCII sort determines precedence.
    let mut overlay_archives: Vec<(HostFile, String, NitroArchiveKind)> = Vec::new();
    for bucket in &overlay_buckets {
        let mut bucket_archives: Vec<(HostFile, String, NitroArchiveKind)> = Vec::new();
        for (rel, host) in bucket {
            if rel.contains('/') {
                continue;
            }
            let lower = rel.to_ascii_lowercase();
            if !(lower.ends_with(".npa") || lower.ends_with(".npk") || lower.ends_with(".pak")) {
                continue;
            }
            if let Some(kind) = sniff_archive_kind(rel, host.reader.as_ref()) {
                bucket_archives.push((host.clone(), rel.clone(), kind));
            }
        }
        bucket_archives.sort_by_key(|(_, rel, _)| ntfs_archive_sort_key(rel));
        overlay_archives.extend(bucket_archives);
    }

    let has_unpacked_nss = base_files.iter().any(|f| {
        let lower = normalize_rel(&f.path).to_ascii_lowercase();
        lower.ends_with(".nss") && (lower.starts_with("nss/") || !lower.contains('/'))
    }) || overlay_buckets.iter().any(|b| {
        b.iter().any(|(rel, _)| {
            let lower = rel.to_ascii_lowercase();
            lower.ends_with(".nss") && (lower.starts_with("nss/") || !lower.contains('/'))
        })
    });

    ensure!(
        base_archives.len() + overlay_archives.len() <= MAX_ARCHIVES,
        "N2SYSTEM_ARCHIVE_LIMIT: archive count exceeds {MAX_ARCHIVES}"
    );
    ensure!(
        !base_archives.is_empty() || !overlay_archives.is_empty() || has_unpacked_nss,
        "N2SYSTEM_NO_PROJECT_FOUND: no N2System archives (NPA/NPK2/PAK) or unpacked NSS scripts found"
    );

    // Check whether any mounted NPA archive is encrypted and extract keys generically.
    let any_encrypted_npa = overlay_archives
        .iter()
        .chain(base_archives.iter())
        .any(|(host, _, kind)| *kind == NitroArchiveKind::Npa && npa_header_encrypted(host.reader.as_ref()));

    let mut key_source: &'static str = "none";
    let mut extracted = ExtractedArchiveKeys::default();
    if any_encrypted_npa {
        // Order candidate PE executables: non-tool root EXEs first, then remaining root EXEs.
        let mut pe_candidates: Vec<&HostFile> = base_files
            .iter()
            .copied()
            .filter(|f| {
                let norm = normalize_rel(&f.path);
                !norm.contains('/')
                    && norm.to_ascii_lowercase().ends_with(".exe")
                    && is_mz_file(f)
            })
            .collect();
        pe_candidates.sort_by_key(|f| {
            let norm = normalize_rel(&f.path);
            (is_tool_exe(&norm), norm.to_ascii_lowercase())
        });
        let pe_refs: Vec<&dyn AssetReader> =
            pe_candidates.iter().map(|f| f.reader.as_ref()).collect();

        // Order NPA readers for Tier 2 solver: prioritize uncompressed media banks
        // (`sound*`, `voice*`, `cg*`) plus `system*` (for `system.ini` self-check).
        let mut npa_hosts: Vec<(&HostFile, String)> = overlay_archives
            .iter()
            .chain(base_archives.iter())
            .filter(|(_, _, kind)| *kind == NitroArchiveKind::Npa)
            .map(|(host, rel, _)| (host, rel.clone()))
            .collect();
        npa_hosts.sort_by_key(|(_, rel)| {
            let bank = infer_bank_prefix(rel);
            let tier = match bank.as_str() {
                "sound" => 0,
                "voice" => 1,
                "cg" => 2,
                "system" => 3,
                "ex" => 4,
                _ => 5,
            };
            (tier, ntfs_archive_sort_key(rel))
        });
        let npa_refs: Vec<&dyn AssetReader> =
            npa_hosts.iter().map(|(h, _)| h.reader.as_ref()).collect();

        extracted = extract_npa_keys(&pe_refs, &npa_refs)?;
        if extracted.has_npa_keys() {
            key_source = if extracted.rounds.is_some() {
                "pe_disasm"
            } else {
                "known_header_solver"
            };
        } else if let Some(caller_keys) = find_caller_npa_material(&overlay_buckets, &base_by_lower)
        {
            extracted = caller_keys;
            key_source = "caller_material";
        } else {
            bail!(
                "N2SYSTEM_ARCHIVE_KEYS_UNAVAILABLE: encrypted NPA archives detected, \
                 but neither Tier 1 PE analysis nor Tier 2 known-header solver recovered decryption keys"
            );
        }
    }

    // Build DecodeContext with extracted NPA keys (if any).
    let mut cx = DecodeContext::new(ClientId(1));
    cx.limits.max_entry_size = 512 * 1024 * 1024;
    cx.limits.max_entries = 200_000;
    let keys = Arc::new(MemoryKeyProvider::default());
    let mut virtual_entries: Vec<(String, Vec<u8>)> = Vec::new();
    let mut archive_material: Option<ArchiveMaterial> = None;

    if let (Some(perm), Some(data_key)) = (extracted.npa_permutation, extracted.npa_data_key) {
        let dk_bytes = data_key.to_le_bytes().to_vec();
        keys.insert(ClientId(1), "n2-permutation", perm.to_vec())?;
        keys.insert(ClientId(1), "n2-data-key", dk_bytes.clone())?;
        virtual_entries.push((VIRTUAL_NPA_PERM_PATH.to_owned(), perm.to_vec()));
        virtual_entries.push((VIRTUAL_NPA_DATA_KEY_PATH.to_owned(), dk_bytes));
        // Only pin explicit `npf_permutation` when Tier 1 recovered the true single-round
        // inverse table `D`. When Tier 2 recovered only effective table `E`, leave
        // `npf_permutation: None` so `native_file.rs` automatically tries both
        // `unique_complement_cube_root(E)` and direct `E`.
        let npf_path = if extracted.rounds.is_some() {
            if let Some(d_table) = extracted.npf_permutation {
                virtual_entries.push((VIRTUAL_NPF_PERM_PATH.to_owned(), d_table.to_vec()));
                Some(VIRTUAL_NPF_PERM_PATH.to_owned())
            } else {
                None
            }
        } else {
            None
        };
        archive_material = Some(ArchiveMaterial {
            permutation: VIRTUAL_NPA_PERM_PATH.to_owned(),
            data_key: VIRTUAL_NPA_DATA_KEY_PATH.to_owned(),
            npf_permutation: npf_path,
        });
        cx.parameters.insert(
            "nitroplus/npa".into(),
            json!({
                "file_name_key_source": "header_product",
                "key_id": "n2-permutation",
                "data_key_id": "n2-data-key",
            }),
        );
    } else {
        cx.parameters.insert(
            "nitroplus/npa".into(),
            json!({
                "file_name_key_source": "header_product",
            }),
        );
    }
    cx.keys = keys;

    let mut opened_archives: usize = 0;
    let mut total_entries: usize = 0;

    let mut open_archive_list = |list: Vec<(HostFile, String, NitroArchiveKind)>| -> Result<Vec<AssetLayer>> {
        let mut layers = Vec::new();
        for (host, rel_source, kind) in list {
            let Some(fmt) = crysirror_formats_arc::legacy_archive(kind.format_id()) else {
                log::warn!("N2System archive format {} unavailable, skipping {rel_source}", kind.format_id());
                continue;
            };
            cx.source_name = Some(rel_source.clone());
            let archive = fmt
                .open(host.reader.clone(), &cx)
                .with_context(|| format!("open N2System archive {rel_source} ({})", kind.format_id()))?;
            opened_archives += 1;
            total_entries += archive.entries().len();
            let bank = infer_bank_prefix(&rel_source);
            let mount = Arc::new(ArchiveMount::new(archive, cx.clone())?);
            layers.push(AssetLayer::archive_at(rel_source, bank, mount, true));
        }
        Ok(layers)
    };

    let overlay_archive_layers = open_archive_list(overlay_archives)?;
    let base_archive_layers = open_archive_list(base_archives)?;

    // Build loose layers (skipping archive containers themselves & native executables).
    let is_non_asset_loose = |lower: &str| -> bool {
        lower.ends_with(".npa")
            || lower.ends_with(".npk")
            || lower.ends_with(".pak")
            || lower.ends_with(".exe")
            || lower.ends_with(".dll")
            || lower.ends_with(".bat")
            || lower.ends_with(".cmd")
    };

    let mut overlay_loose_layers: Vec<AssetLayer> = Vec::new();
    for bucket in &overlay_buckets {
        let entries: Vec<(String, HostFile)> = bucket
            .iter()
            .filter(|(rel, _)| !is_non_asset_loose(&rel.to_ascii_lowercase()))
            .cloned()
            .collect();
        if !entries.is_empty() {
            overlay_loose_layers.push(AssetLayer::loose(entries));
        }
    }

    let base_loose_entries: Vec<(String, HostFile)> = base_files
        .iter()
        .filter_map(|file| {
            let norm = normalize_rel(&file.path);
            let lower = norm.to_ascii_lowercase();
            if norm.is_empty() || is_non_asset_loose(&lower) {
                return None;
            }
            Some((norm, (*file).clone()))
        })
        .collect();

    // Assemble WebClientStorage layers from HIGHEST priority (index 0) to LOWEST priority:
    // 1. Virtual key material files (`__retrom_n2/*`)
    // 2. Active overlay loose files (earlier overlay root wins)
    // 3. Active overlay archives (earlier overlay root & NTFS ASCII order wins)
    // 4. Base loose files (e.g. `dx/*.ngs`, `movie/*`, unpacked `nss/*.nss`)
    // 5. Base archives in NTFS ASCII order (`cg-1.npa` before `cg.npa`, `nss-1.npa` before `nss.npa`)
    let mut layers: Vec<AssetLayer> = Vec::new();
    if !virtual_entries.is_empty() {
        layers.push(AssetLayer::virtual_files(virtual_entries));
    }
    layers.extend(overlay_loose_layers);
    layers.extend(overlay_archive_layers);
    if !base_loose_entries.is_empty() {
        layers.push(AssetLayer::loose(base_loose_entries));
    }
    layers.extend(base_archive_layers);

    let storage = Arc::new(
        WebClientStorage::new(layers, initial_saves, save_hook)
            .map_err(|e| anyhow::anyhow!("initialize N2System web storage: {e}"))?,
    );

    // Read and parse `system/system.ini` (or root `system.ini`).
    let ini_bytes = ["system/system.ini", "system.ini"]
        .into_iter()
        .find_map(|path| {
            VfsPath::new(Mount::Asset, path)
                .ok()
                .and_then(|vfs| storage.read(&vfs).ok())
        });
    let ini = ini_bytes
        .as_deref()
        .map(parse_system_ini)
        .unwrap_or_default();

    // Locate startup script (`ini.start_script`, or fallback probe).
    let mut start_candidates: Vec<String> = Vec::new();
    if let Some(ref start) = ini.start_script {
        let norm = normalize_rel(start);
        if !norm.is_empty() {
            start_candidates.push(norm.clone());
            if !norm.to_ascii_lowercase().starts_with("nss/") {
                start_candidates.push(format!("nss/{norm}"));
            }
        }
    }
    for fallback in ["nss/0_boot.nss", "nss/boot.nss", "0_boot.nss", "boot.nss"] {
        if !start_candidates
            .iter()
            .any(|c| c.eq_ignore_ascii_case(fallback))
        {
            start_candidates.push(fallback.to_owned());
        }
    }

    let (startup_path, startup_bytes) = start_candidates
        .iter()
        .find_map(|cand| {
            let vfs = VfsPath::new(Mount::Asset, cand).ok()?;
            let bytes = storage.read(&vfs).ok()?;
            Some((cand.clone(), bytes))
        })
        .context("N2SYSTEM_STARTUP_SCRIPT_MISSING: startup NSS script (boot.nss / 0_boot.nss) not found")?;

    let (script_root, entry_script) =
        if let Some(rest) = startup_path.strip_prefix("nss/").or_else(|| startup_path.strip_prefix("NSS/")) {
            ("nss".to_owned(), rest.to_owned())
        } else if let Some((dir, rest)) = startup_path.split_once('/') {
            (dir.to_owned(), rest.to_owned())
        } else {
            (String::new(), startup_path.clone())
        };

    let text_encoding = normalize_text_encoding(config.text_encoding.as_deref());
    let startup_text = crysirror_n2system::resource::decode(&startup_bytes, &text_encoding)
        .with_context(|| format!("decode N2System startup script {startup_path}"))?;
    let parsed_startup = crysirror_n2system::source::Source::parse(&startup_text)
        .with_context(|| format!("parse N2System startup script {startup_path}"))?;

    let canvas = ini
        .canvas
        .or_else(|| infer_canvas_from_source(&parsed_startup))
        .unwrap_or([800, 600]);
    ensure!(
        (1..=8192).contains(&canvas[0]) && (1..=8192).contains(&canvas[1]),
        "N2System canvas out of bounds: {}x{}",
        canvas[0],
        canvas[1]
    );

    // Determine whether host CJK font priority should keep `"default"` (overlay font
    // or bundled Pan-CJK SC `font.ttf`) ahead of game-bundled JP-only OTF faces
    // (such as Totono's `fot-newrodinpro-l.otf` which lacks Simplified Chinese glyphs).
    let is_chinese_content = text_encoding == "gbk"
        || text_encoding == "utf8"
        || has_simplified_chinese_font_hint(ini.font_face.as_deref())
        || looks_like_gbk_text(&startup_bytes)
        || ini_bytes.as_deref().is_some_and(looks_like_gbk_text);
    let font_priority = text_hook_font_priority || has_overlay_font || is_chinese_content;

    let loose_fonts = if font_priority {
        Vec::new()
    } else {
        discover_loose_fonts(&overlay_buckets, &base_files)
    };
    let packed_fonts = if font_priority {
        Vec::new()
    } else {
        discover_packed_fonts(storage.as_ref())
    };

    let mut client_cfg = json!({
        "entry": entry_script,
        "script_root": script_root,
        "encoding": text_encoding,
        "canvas": canvas,
        "font": "default",
        "platform": 100,
        "font_sources": {},
        "font_priority": font_priority,
    });
    if let Some(material) = archive_material {
        client_cfg["archive_material"] = serde_json::to_value(material)?;
    }
    if let Some(voice_path) = ini.voice_path {
        client_cfg["voice_path"] = json!(voice_path);
    }

    let project_json = json!({
        "schema": 2,
        "name": "N2System",
        "content_revision": "1",
        "assets": "game",
        "canvas": canvas,
        "background": [0, 0, 0, 255],
        "clients": [{
            "name": "game",
            "adapter": "n2system",
            "game": "n2system",
            "config": client_cfg,
        }],
    });
    let project: Project =
        serde_json::from_value(project_json).context("construct N2System runtime Project")?;
    project.validate()?;

    Ok(DetectedN2System {
        project,
        storage,
        canvas,
        archive_count: opened_archives,
        entry_count: total_entries,
        entry_script,
        script_root,
        overlay_roots,
        text_encoding,
        font_priority,
        key_source,
        loose_fonts,
        packed_fonts,
    })
}

fn discover_loose_fonts(
    overlay_buckets: &[Vec<(String, HostFile)>],
    base_files: &[&HostFile],
) -> Vec<(String, HostFile)> {
    let mut candidates: Vec<(String, HostFile)> = Vec::new();
    for bucket in overlay_buckets {
        for (rel, host) in bucket {
            candidates.push((rel.clone(), host.clone()));
        }
    }
    for file in base_files {
        candidates.push((normalize_rel(&file.path), (*file).clone()));
    }
    let mut seen_aliases = BTreeSet::new();
    let mut out = Vec::new();
    for (rel, host) in candidates {
        if out.len() >= MAX_LOOSE_FONTS {
            break;
        }
        let lower = rel.to_ascii_lowercase();
        if !lower.ends_with(".ttf") && !lower.ends_with(".otf") && !lower.ends_with(".ttc") {
            continue;
        }
        if let Some((dir, rest)) = rel.split_once('/') {
            if rest.contains('/')
                || !matches!(dir.to_ascii_lowercase().as_str(), "font" | "fonts" | "system")
            {
                continue;
            }
        }
        if host.size == 0 || host.size > MAX_FONT_BYTES {
            continue;
        }
        let mut header = [0u8; 4];
        if host.reader.read_at(0, &mut header).ok() != Some(4) || !is_valid_font_header(&header) {
            continue;
        }
        let file_name = rel.rsplit('/').next().unwrap_or(&rel);
        let stem = file_name
            .rsplit_once('.')
            .map(|(s, _)| s)
            .unwrap_or(file_name);
        if stem.is_empty()
            || stem.eq_ignore_ascii_case("default")
            || stem.to_ascii_lowercase().starts_with("__font")
        {
            continue;
        }
        let alias = safe_font_alias(stem, out.len(), "n2-font", &seen_aliases);
        seen_aliases.insert(alias.clone());
        out.push((alias, host));
    }
    out
}

fn discover_packed_fonts(storage: &dyn ClientStorage) -> Vec<(String, Vec<u8>)> {
    let Ok(entries) = storage.list(Mount::Asset, "system") else {
        return Vec::new();
    };
    let mut seen_aliases = BTreeSet::new();
    let mut out = Vec::new();
    for name in entries {
        if out.len() >= MAX_LOOSE_FONTS {
            break;
        }
        let lower = name.to_ascii_lowercase();
        if !lower.ends_with(".ttf") && !lower.ends_with(".otf") && !lower.ends_with(".ttc") {
            continue;
        }
        let Ok(vfs) = VfsPath::new(Mount::Asset, &format!("system/{name}")) else {
            continue;
        };
        let Ok(reader) = storage.open_asset(&vfs) else {
            continue;
        };
        let Ok(size) = reader.len() else {
            continue;
        };
        if size == 0 || size > MAX_FONT_BYTES {
            continue;
        }
        let mut header = [0u8; 4];
        if reader.read_at(0, &mut header).ok() != Some(4) || !is_valid_font_header(&header) {
            continue;
        }
        let Ok(bytes) = crysirror_resource::read_all(reader.as_ref(), MAX_FONT_BYTES) else {
            continue;
        };
        let stem = name.rsplit_once('.').map(|(s, _)| s).unwrap_or(&name);
        if stem.is_empty()
            || stem.eq_ignore_ascii_case("default")
            || stem.to_ascii_lowercase().starts_with("__font")
        {
            continue;
        }
        let alias = safe_font_alias(stem, out.len(), "n2-font", &seen_aliases);
        seen_aliases.insert(alias.clone());
        out.push((alias.clone(), bytes.clone()));
        // Also register `fot-`-stripped family alias (e.g. `fot-newrodinpro-l` -> `newrodinpro-l`).
        if let Some(stripped) = alias.strip_prefix("fot-") {
            if !stripped.is_empty()
                && stripped != "default"
                && !seen_aliases.contains(stripped)
                && out.len() < MAX_LOOSE_FONTS
            {
                seen_aliases.insert(stripped.to_owned());
                out.push((stripped.to_owned(), bytes));
            }
        }
    }
    out
}

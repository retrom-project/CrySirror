// SPDX-License-Identifier: MPL-2.0
//! Universal QLIE game detection & asset catalog builder over `HostFileTable`.
//! Ports `crysirror-launch/src/detect/qlie.rs` to range-backed `AssetReader`
//! without filesystem paths, per-game whitelists, or whole-archive buffering.
use crate::storage::{
    AssetLayer, HostFile, HostFileTable, SaveHook, WebClientStorage, is_retrom_metadata_path,
    normalize_rel, strip_overlay_prefix,
};
use anyhow::{Context, Result, bail, ensure};
use crysirror_core::{
    path::{Mount, VfsPath},
    service::AssetReader,
    state::ClientId,
};
use crysirror_resource::{ArchiveFormat, ArchiveMount, DecodeContext};
use crysirror_runtime::Project;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

const MAX_PACKS: usize = 128;
const MAX_CATALOG_ASSETS: usize = 65_536;
const MAX_LOOSE_FONTS: usize = 16;
const MAX_FONT_BYTES: u64 = 32 * 1024 * 1024;
const TRANSLATION_PATCH_FILE: &str = "crysirror-qlie-translation.json";

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LaunchConfig {
    #[serde(default)]
    pub text_encoding: Option<String>,
    #[serde(default)]
    pub overlay_roots: Vec<String>,
    #[serde(default)]
    pub gbk_wrappers: Option<bool>,
    #[serde(default)]
    pub relaxed_ruby: Option<bool>,
    #[serde(default)]
    pub prefer_webgl2: bool,
    #[serde(default)]
    pub video_mode: Option<String>,
}

pub struct DetectedQlie {
    pub project: Project,
    pub storage: Arc<WebClientStorage>,
    pub canvas: [u32; 2],
    pub pack_count: usize,
    pub entry_count: usize,
    pub evb_count: usize,
    pub overlay_roots: Vec<String>,
    pub text_encoding: String,
    pub loose_fonts: Vec<(String, HostFile)>,
    pub packed_fonts: Vec<(String, Vec<u8>)>,
    pub executable: Option<String>,
}

/// Detect a QLIE installation directly from the host's range-backed file table
/// and construct the mounted `Project` and `WebClientStorage`.
pub fn detect_and_mount(
    table: &HostFileTable,
    config: &LaunchConfig,
    initial_saves: Vec<(String, Vec<u8>)>,
    save_hook: Option<SaveHook>,
) -> Result<DetectedQlie> {
    let overlay_roots: Vec<String> = config
        .overlay_roots
        .iter()
        .map(|r| normalize_rel(r))
        .filter(|r| !r.is_empty())
        .collect();

    // Partition host files into:
    // - Base files: outside `.retrom/`
    // - Active overlay files: stripped relative paths grouped per overlay root
    let mut base_files: Vec<&HostFile> = Vec::new();
    let mut overlay_buckets: Vec<Vec<(String, HostFile)>> = vec![Vec::new(); overlay_roots.len()];

    for file in table.files() {
        let norm = normalize_rel(&file.path);
        if norm.is_empty() {
            continue;
        }
        let mut matched_overlay = false;
        for (idx, root) in overlay_roots.iter().enumerate() {
            if let Some(stripped) = strip_overlay_prefix(&norm, root) {
                let rel = normalize_rel(stripped);
                if !rel.is_empty() {
                    overlay_buckets[idx].push((rel, file.clone()));
                }
                matched_overlay = true;
                break;
            }
        }
        if !matched_overlay && !is_retrom_metadata_path(&norm) {
            base_files.push(file);
        }
    }

    // Build base lookup map (case-insensitive) for resolver & exe probing.
    let mut base_by_lower: BTreeMap<String, &HostFile> = BTreeMap::new();
    for file in &base_files {
        let norm = normalize_rel(&file.path);
        base_by_lower
            .entry(norm.to_ascii_lowercase())
            .or_insert(*file);
    }

    // Discover base .pack files: case-insensitive GameData/*.pack + root *.pack,
    // excluding UnInstallData.pack everywhere.
    let mut gamedata_packs: Vec<(&HostFile, String, String)> = Vec::new();
    let mut root_packs: Vec<(&HostFile, String, String)> = Vec::new();
    for file in &base_files {
        let norm = normalize_rel(&file.path);
        if !norm.to_ascii_lowercase().ends_with(".pack") {
            continue;
        }
        let base_name = norm.rsplit('/').next().unwrap_or(&norm);
        if is_excluded_pack_name(base_name) {
            continue;
        }
        if let Some((dir, name)) = norm.split_once('/') {
            if !name.contains('/') && dir.eq_ignore_ascii_case("gamedata") {
                gamedata_packs.push((*file, norm.clone(), name.to_owned()));
            }
        } else {
            root_packs.push((*file, norm.clone(), norm.clone()));
        }
    }
    gamedata_packs.sort_by_key(|(_, _, name)| pack_sort_key(name));
    root_packs.sort_by_key(|(_, _, name)| pack_sort_key(name));

    let mut pack_sources: Vec<(HostFile, String)> = Vec::new();
    for (file, rel, _) in gamedata_packs.into_iter().chain(root_packs.into_iter()) {
        pack_sources.push((file.clone(), rel));
    }

    // Also discover .pack files inside active overlay roots (lower-priority overlay first,
    // so higher-priority overlay mounts later and shadows lower-priority overlay + base).
    let mut overlay_pack_sources: Vec<(HostFile, String)> = Vec::new();
    for bucket in overlay_buckets.iter().rev() {
        let mut gd: Vec<(HostFile, String, String)> = Vec::new();
        let mut rt: Vec<(HostFile, String, String)> = Vec::new();
        for (rel, host) in bucket {
            if !rel.to_ascii_lowercase().ends_with(".pack") {
                continue;
            }
            let base_name = rel.rsplit('/').next().unwrap_or(rel);
            if is_excluded_pack_name(base_name) {
                continue;
            }
            if let Some((dir, name)) = rel.split_once('/') {
                if !name.contains('/') && dir.eq_ignore_ascii_case("gamedata") {
                    gd.push((host.clone(), rel.clone(), name.to_owned()));
                }
            } else {
                rt.push((host.clone(), rel.clone(), rel.clone()));
            }
        }
        gd.sort_by_key(|(_, _, name)| pack_sort_key(name));
        rt.sort_by_key(|(_, _, name)| pack_sort_key(name));
        for (host, rel, _) in gd.into_iter().chain(rt.into_iter()) {
            overlay_pack_sources.push((host, rel));
        }
    }

    ensure!(
        pack_sources.len() + overlay_pack_sources.len() <= MAX_PACKS,
        "QLIE archive count budget exceeded"
    );
    ensure!(
        !pack_sources.is_empty() || !overlay_pack_sources.is_empty(),
        "QLIE_NO_PACK_FOUND: no FilePack (*.pack) archives found in project"
    );

    let pack_format = crysirror_formats_arc::legacy_archive("qlie/pack")
        .context("QLIE shared archive format missing")?;
    let evb_format = crysirror_formats_arc::legacy_archive("evb/container");

    // Select main executable from base root (or overlay root if base has none).
    let root_exes: Vec<&HostFile> = base_files
        .iter()
        .copied()
        .filter(|f| {
            let norm = normalize_rel(&f.path);
            !norm.contains('/')
                && norm.to_ascii_lowercase().ends_with(".exe")
                && !is_tool_exe(&norm)
        })
        .collect();
    let executable = select_main_exe(&root_exes, &base_by_lower, evb_format.as_deref());
    let lane_feedback_only = executable
        .as_deref()
        .and_then(|name| base_by_lower.get(&name.to_ascii_lowercase()))
        .is_some_and(|file| is_qlie_lane_feedback_only(file));

    let mut parameters = json!({});
    if lane_feedback_only {
        parameters["basic"] = true.into();
    } else {
        if let Some(exe) = &executable {
            parameters["executable"] = exe.clone().into();
        }
        // Locate key.fkey or DLL/key.fkey (check overlays first, then base).
        let fkey = find_companion_fkey(&overlay_buckets, &base_by_lower);
        if let Some(fkey) = fkey {
            parameters["fkey"] = fkey.into();
        } else if executable.is_none() {
            parameters["basic"] = true.into();
        }
    }

    // Build resolver for key companions (executable, DLL/key.fkey, key.fkey).
    let mut resolver_map: BTreeMap<String, Arc<dyn AssetReader>> = BTreeMap::new();
    for file in &base_files {
        let norm = normalize_rel(&file.path);
        resolver_map.insert(norm.to_ascii_lowercase(), file.reader.clone());
    }
    for bucket in overlay_buckets.iter().rev() {
        for (rel, file) in bucket {
            resolver_map.insert(rel.to_ascii_lowercase(), file.reader.clone());
        }
    }
    let resolver_map = Arc::new(resolver_map);

    let mut cx = DecodeContext::new(ClientId(1));
    cx.limits.max_entry_size = 1024 * 1024 * 1024;
    cx.parameters.insert("qlie/pack".into(), parameters.clone());
    let rm = resolver_map.clone();
    cx.resolver = Some(Arc::new(move |name: &str| -> Result<Arc<dyn AssetReader>> {
        let vfs = VfsPath::new(Mount::Asset, name).map_err(|e| anyhow::anyhow!("{e}"))?;
        let key = normalize_rel(vfs.relative()).to_ascii_lowercase();
        rm.get(&key)
            .cloned()
            .with_context(|| format!("QLIE key companion missing: {name}"))
    }));

    let mut assets: BTreeMap<String, String> = BTreeMap::new();
    let mut settings: Option<String> = None;
    let mut legacy_settings: Option<String> = None;
    // Mounted archive layers in ascending priority (we reverse when constructing WebClientStorage).
    let mut base_archive_layers: Vec<AssetLayer> = Vec::new();
    let mut overlay_archive_layers: Vec<AssetLayer> = Vec::new();
    let mut total_pack_entries: usize = 0;
    let mut opened_packs: usize = 0;
    let mut opened_evbs: usize = 0;
    let mut encrypted_open_failures: usize = 0;

    mount_pack_list(
        pack_format.as_ref(),
        &mut cx,
        pack_sources,
        &mut base_archive_layers,
        &mut assets,
        &mut settings,
        &mut legacy_settings,
        &mut opened_packs,
        &mut total_pack_entries,
        &mut encrypted_open_failures,
        false,
    )?;

    // Probe base EVB containers ONLY when base FilePack archives did not already
    // supply `startup.s` (standalone EVB-only distributions). When base `.pack`
    // archives already provide a complete installation, sibling EVB wrapper EXEs
    // are third-party patch launchers isolated by Retrom under `.retrom/patches/`
    // and must never leak into `original` (`overlayRoots = []`) or cross-leak
    // across launch schemes.
    let mut evb_error: Option<anyhow::Error> = None;
    if !assets.contains_key("startup.s") {
        if let Some(evb) = &evb_format {
            let mut evb_candidates: Vec<(&HostFile, String)> = base_files
                .iter()
                .copied()
                .filter_map(|f| {
                    let norm = normalize_rel(&f.path);
                    if norm.contains('/') {
                        return None;
                    }
                    let lower = norm.to_ascii_lowercase();
                    let is_evb_ext = lower.ends_with(".evb")
                        || (lower.ends_with(".exe") && !is_tool_exe(&norm));
                    is_evb_ext.then_some((f, norm))
                })
                .collect();
            evb_candidates.sort_by_key(|(_, n)| n.to_ascii_lowercase());
            for (host, rel_source) in evb_candidates {
                let probe = match evb.probe(host.reader.as_ref()) {
                    Ok(p) => p,
                    Err(err) => {
                        log::warn!("QLIE skipping unprobable EVB candidate {rel_source}: {err:#}");
                        if evb_error.is_none() {
                            evb_error = Some(err);
                        }
                        continue;
                    }
                };
                if probe.confidence == 0 {
                    continue;
                }
                cx.source_name = Some(rel_source.clone());
                let archive = match evb.open(host.reader.clone(), &cx) {
                    Ok(a) => a,
                    Err(err) => {
                        log::warn!("QLIE skipping unreadable EVB container {rel_source}: {err:#}");
                        if evb_error.is_none() {
                            evb_error = Some(err);
                        }
                        continue;
                    }
                };
                opened_evbs += 1;
                for entry in archive.entries() {
                    let path = entry.path.replace('\\', "/");
                    let lower = path.to_ascii_lowercase();
                    if [".exe", ".dll", ".bat", ".cmd", ".pdb", ".rar", ".zip", ".7z"]
                        .iter()
                        .any(|ext| lower.ends_with(ext))
                    {
                        continue;
                    }
                    let Ok(logical) = crysirror_qlie::program::canonical(&path) else {
                        continue;
                    };
                    ensure!(
                        assets.len() < MAX_CATALOG_ASSETS,
                        "QLIE resource catalog limit"
                    );
                    insert_asset_with_encoding_aliases(&mut assets, logical.clone(), path);
                    if logical == "system/etc/game.txt" {
                        if let Ok(reader) = archive.open(entry.id, &cx) {
                            if let Ok(raw) = crysirror_resource::read_all(reader.as_ref(), 65536) {
                                if let Ok(decoded) = crysirror_qlie::program::decode_text(&raw) {
                                    settings = Some(decoded);
                                }
                            }
                        }
                    } else if logical == "system/etc/game.dat" {
                        if let Ok(reader) = archive.open(entry.id, &cx) {
                            if let Ok(raw) = crysirror_resource::read_all(reader.as_ref(), 65536) {
                                if let Ok(decoded) = crysirror_qlie::program::decode_text(&raw) {
                                    legacy_settings = Some(decoded);
                                }
                            }
                        }
                    }
                }
                let mount = Arc::new(ArchiveMount::new(archive, cx.clone())?);
                base_archive_layers.push(AssetLayer::archive(rel_source, mount));
            }
        }
    }

    // Mount active overlay packs on top of base archives.
    mount_pack_list(
        pack_format.as_ref(),
        &mut cx,
        overlay_pack_sources,
        &mut overlay_archive_layers,
        &mut assets,
        &mut settings,
        &mut legacy_settings,
        &mut opened_packs,
        &mut total_pack_entries,
        &mut encrypted_open_failures,
        true,
    )?;

    // Catalog base loose movies (Movie/* and GameData/Movie/*).
    // QlieVm::resolve_movie_catalog checks both `GameData/Movie/` and `Movie/`
    // plus CP932/GBK encodings, so keep the canonical full path in `assets`
    // to satisfy `valid_asset_catalog_mapping`.
    let mut base_loose_entries: Vec<(String, HostFile)> = Vec::new();
    for file in &base_files {
        let norm = normalize_rel(&file.path);
        let lower = norm.to_ascii_lowercase();
        if lower.starts_with("movie/") || lower.starts_with("gamedata/movie/") {
            if let Ok(logical) = crysirror_qlie::program::canonical(&norm) {
                ensure!(
                    assets.len() < MAX_CATALOG_ASSETS,
                    "QLIE resource catalog limit"
                );
                insert_asset_with_encoding_aliases(&mut assets, logical, norm);
            }
        }
    }

    // Catalog base loose overrides (matching `catalog_loose_overrides` in crysirror-launch).
    let mut loose_overrides: Vec<String> = Vec::new();
    for file in &base_files {
        let norm = normalize_rel(&file.path);
        let first_seg = norm.split('/').next().unwrap_or("");
        if first_seg.starts_with('.') {
            continue;
        }
        let is_subdir = norm.contains('/');
        if is_subdir {
            let first_lower = first_seg.to_ascii_lowercase();
            if matches!(
                first_lower.as_str(),
                "gamedata" | "dll" | "savedata" | "pcsavedata" | "movie"
            ) {
                // Keep pcsavedata/SystemData.dat & DLL/key.fkey readable as loose files,
                // without adding them to the QLIE script/image asset catalog.
                base_loose_entries.push((norm, (*file).clone()));
                continue;
            }
            if let Ok(logical) = crysirror_qlie::program::canonical(&norm) {
                ensure!(
                    assets.len() < MAX_CATALOG_ASSETS,
                    "QLIE resource catalog limit"
                );
                loose_overrides.push(norm.clone());
                insert_asset_with_encoding_aliases(&mut assets, logical, norm.clone());
            }
            base_loose_entries.push((norm, (*file).clone()));
        } else {
            // Root-level loose file: override only if matching an existing packed asset
            // (or key/translation files needed by storage).
            if let Ok(logical) = crysirror_qlie::program::canonical(&norm) {
                if assets.contains_key(&logical) {
                    loose_overrides.push(norm.clone());
                    insert_asset_with_encoding_aliases(&mut assets, logical, norm.clone());
                }
            }
            base_loose_entries.push((norm, (*file).clone()));
        }
    }

    // Catalog active overlay loose files (highest priority; reverse bucket order so earlier overlay wins).
    let mut overlay_loose_layers: Vec<AssetLayer> = Vec::new();
    for bucket in overlay_buckets.iter().rev() {
        let mut entries: Vec<(String, HostFile)> = Vec::new();
        for (rel, host) in bucket {
            let lower = rel.to_ascii_lowercase();
            // Skip overlay pack containers themselves from the logical asset catalog.
            if lower.ends_with(".pack") || lower.ends_with(".evb") {
                continue;
            }
            if let Ok(logical) = crysirror_qlie::program::canonical(rel) {
                if !is_overlay_non_asset_file(&lower) {
                    ensure!(
                        assets.len() < MAX_CATALOG_ASSETS,
                        "QLIE resource catalog limit"
                    );
                    loose_overrides.push(rel.clone());
                    insert_asset_with_encoding_aliases(&mut assets, logical, rel.clone());
                }
            }
            entries.push((rel.clone(), host.clone()));
        }
        if !entries.is_empty() {
            overlay_loose_layers.push(AssetLayer::loose(entries));
        }
    }
    loose_overrides.sort();
    loose_overrides.dedup();

    // Check if loose overrides replaced system/etc/game.txt or game.dat.
    let read_loose_override = |logical: &str| -> Option<String> {
        let actual = assets.get(logical)?;
        // Check active overlays first (highest priority), then base.
        for bucket in &overlay_buckets {
            if let Some((_, f)) = bucket
                .iter()
                .find(|(r, _)| r.eq_ignore_ascii_case(actual))
            {
                if let Ok(raw) = crysirror_resource::read_all(f.reader.as_ref(), 65536) {
                    if let Ok(text) = crysirror_qlie::program::decode_text(&raw) {
                        return Some(text);
                    }
                }
            }
        }
        if let Some(f) = base_by_lower.get(&actual.to_ascii_lowercase()) {
            if let Ok(raw) = crysirror_resource::read_all(f.reader.as_ref(), 65536) {
                if let Ok(text) = crysirror_qlie::program::decode_text(&raw) {
                    return Some(text);
                }
            }
        }
        None
    };
    if let Some(text) = read_loose_override("system/etc/game.txt") {
        settings = Some(text);
    }
    if let Some(text) = read_loose_override("system/etc/game.dat") {
        legacy_settings = Some(text);
    }

    // Fail-fast diagnostic for encrypted DRM dummy packs (e.g. HIKARI FIELD 4-entry packs).
    if !assets.contains_key("startup.s") {
        let has_any_script = assets.keys().any(|k| k.ends_with(".s"));
        if opened_packs > 0 && (!has_any_script || total_pack_entries <= 8) {
            bail!(
                "QLIE_UNSUPPORTED_ENCRYPTED_DRM_PACK: opened {opened_packs} FilePack archive(s) \
                 ({total_pack_entries} entries total, {encrypted_open_failures} unreadable pack(s)) \
                 but found no startup.s script or game configuration. \
                 This package likely uses an unsupported DRM wrapper or custom encrypted dummy pack."
            );
        }
        if opened_packs == 0 && opened_evbs == 0 {
            if let Some(err) = evb_error {
                return Err(err);
            }
        }
        if opened_packs == 0 && encrypted_open_failures > 0 {
            bail!(
                "QLIE_UNSUPPORTED_ENCRYPTED_DRM_PACK: all {encrypted_open_failures} FilePack archive(s) \
                 failed decryption/opening (missing decryption key or unsupported DRM cipher)."
            );
        }
        bail!("QLIE_STARTUP_SCRIPT_MISSING: startup.s not found in mounted QLIE packs");
    }

    let settings = settings.or(legacy_settings).context(
        "QLIE_GAME_CONFIG_MISSING: system/etc/game.txt or system/etc/game.dat not found",
    )?;
    let values = settings
        .lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_owned()))
        .collect::<BTreeMap<_, _>>();
    let width = values
        .get("screenwidth")
        .context("QLIE ScreenWidth missing in game.txt")?
        .parse::<u32>()
        .context("QLIE ScreenWidth invalid")?;
    let height = values
        .get("screenheight")
        .context("QLIE ScreenHeight missing in game.txt")?
        .parse::<u32>()
        .context("QLIE ScreenHeight invalid")?;
    ensure!(
        (1..=8192).contains(&width) && (1..=8192).contains(&height),
        "QLIE screen geometry out of bounds: {width}x{height}"
    );

    // Discover valid loose fonts in overlays + base root / Font(s)/.
    let loose_fonts = discover_loose_fonts(&overlay_buckets, &base_files);

    // Synthesize / merge `crysirror-qlie-translation.json` for `textEncoding`, `gbkWrappers`, `relaxedRuby`.
    let text_encoding = normalize_text_encoding(config.text_encoding.as_deref());
    let existing_patch_bytes = find_translation_patch(&overlay_buckets, &base_by_lower);
    let virtual_patch = build_virtual_translation_patch(
        existing_patch_bytes.as_deref(),
        &text_encoding,
        config.gbk_wrappers,
        config.relaxed_ruby,
    )?;

    // Assemble WebClientStorage layers from HIGHEST priority (index 0) to LOWEST priority:
    // 1. Virtual merged `crysirror-qlie-translation.json` (if overrides requested)
    // 2. Active overlay loose files (earlier overlay root wins)
    // 3. Active overlay archives (earlier overlay root & higher pack number wins)
    // 4. Base loose overrides / movies / companion files
    // 5. Base archives (EVB > higher pack number > lower pack number)
    let mut layers: Vec<AssetLayer> = Vec::new();
    if let Some(patch_bytes) = virtual_patch {
        layers.push(AssetLayer::virtual_files(vec![(
            TRANSLATION_PATCH_FILE.to_owned(),
            patch_bytes,
        )]));
    }
    for layer in overlay_loose_layers.into_iter().rev() {
        layers.push(layer);
    }
    for layer in overlay_archive_layers.into_iter().rev() {
        layers.push(layer);
    }
    if !base_loose_entries.is_empty() {
        layers.push(AssetLayer::loose(base_loose_entries));
    }
    for layer in base_archive_layers.into_iter().rev() {
        layers.push(layer);
    }

    let storage = Arc::new(
        WebClientStorage::new(layers, initial_saves, save_hook)
            .map_err(|e| anyhow::anyhow!("initialize QLIE web storage: {e}"))?,
    );

    // Discover packed fonts declared via `ExtFont[n]` in `system/font/fontdata.{txt,dat}`
    // or packed under `system/font/*.{ttf,otf,ttc}` (e.g. `rounded-mgenplus-*.ttf`).
    let packed_fonts = discover_packed_fonts(storage.as_ref(), &assets);

    // Detect optional read-only pc_system_data_path (`pcsavedata/SystemData.dat`).
    let pc_system_data_path = ["pcsavedata/SystemData.dat", "pcsavedata/systemdata.dat"]
        .into_iter()
        .find_map(|cand| {
            base_by_lower
                .get(&cand.to_ascii_lowercase())
                .map(|f| normalize_rel(&f.path))
        });

    let mut client_cfg = json!({
        "script": "startup.s",
        "assets": assets,
        "canvas": [width, height],
        "executable": executable,
        "loose_overrides": loose_overrides,
    });
    if let Some(pc_sd) = pc_system_data_path {
        client_cfg["pc_system_data_path"] = json!(pc_sd);
    }

    let project_json = json!({
        "schema": 2,
        "name": "QLIE",
        "content_revision": "1",
        "assets": "game",
        "canvas": [width, height],
        "background": [0, 0, 0, 255],
        "clients": [{
            "name": "game",
            "adapter": "qlie",
            "game": "qlie",
            "config": client_cfg,
        }],
    });
    let project: Project =
        serde_json::from_value(project_json).context("construct QLIE runtime Project")?;
    project.validate()?;

    Ok(DetectedQlie {
        project,
        storage,
        canvas: [width, height],
        pack_count: opened_packs,
        entry_count: total_pack_entries,
        evb_count: opened_evbs,
        overlay_roots,
        text_encoding,
        loose_fonts,
        packed_fonts,
        executable,
    })
}

pub fn is_excluded_pack_name(base_name: &str) -> bool {
    base_name.eq_ignore_ascii_case("uninstalldata.pack")
}

#[allow(clippy::too_many_arguments)]
fn mount_pack_list(
    pack_format: &dyn ArchiveFormat,
    cx: &mut DecodeContext,
    sources: Vec<(HostFile, String)>,
    target_layers: &mut Vec<AssetLayer>,
    assets: &mut BTreeMap<String, String>,
    settings: &mut Option<String>,
    legacy_settings: &mut Option<String>,
    opened_packs: &mut usize,
    total_pack_entries: &mut usize,
    encrypted_open_failures: &mut usize,
    is_overlay: bool,
) -> Result<()> {
    for (host, rel_source) in sources {
        if pack_format.probe(host.reader.as_ref())?.confidence == 0 {
            continue;
        }
        cx.source_name = Some(rel_source.clone());
        let archive = match pack_format.open(host.reader.clone(), cx) {
            Ok(a) => a,
            Err(err) => {
                if is_overlay {
                    return Err(err).with_context(|| format!("open overlay pack {rel_source}"));
                }
                *encrypted_open_failures += 1;
                log::warn!("QLIE pack {rel_source} failed to open: {err:#}");
                continue;
            }
        };
        *opened_packs += 1;
        *total_pack_entries += archive.entries().len();
        for entry in archive.entries() {
            let path = entry.path.replace('\\', "/");
            let Ok(logical) = crysirror_qlie::program::canonical(&path) else {
                continue;
            };
            ensure!(
                assets.len() < MAX_CATALOG_ASSETS,
                "QLIE resource catalog limit"
            );
            insert_asset_with_encoding_aliases(assets, logical.clone(), path);
            if logical == "system/etc/game.txt" {
                if let Ok(reader) = archive.open(entry.id, cx) {
                    if let Ok(raw) = crysirror_resource::read_all(reader.as_ref(), 65536) {
                        if let Ok(decoded) = crysirror_qlie::program::decode_text(&raw) {
                            *settings = Some(decoded);
                        }
                    }
                }
            } else if logical == "system/etc/game.dat" {
                if let Ok(reader) = archive.open(entry.id, cx) {
                    if let Ok(raw) = crysirror_resource::read_all(reader.as_ref(), 65536) {
                        if let Ok(decoded) = crysirror_qlie::program::decode_text(&raw) {
                            *legacy_settings = Some(decoded);
                        }
                    }
                }
            }
        }
        let mount = Arc::new(ArchiveMount::new(archive, cx.clone())?);
        target_layers.push(AssetLayer::archive(rel_source, mount));
    }
    Ok(())
}

pub fn pack_sort_key(file: &str) -> (bool, u32, String) {
    let lower = file.to_ascii_lowercase();
    let number = lower
        .strip_prefix("data")
        .and_then(|rest| rest.strip_suffix(".pack"))
        .and_then(|digits| digits.parse::<u32>().ok());
    (number.is_none(), number.unwrap_or(0), lower)
}

fn is_overlay_non_asset_file(lower: &str) -> bool {
    lower.ends_with(".exe")
        || lower.ends_with(".dll")
        || lower.ends_with(".bat")
        || lower.ends_with(".cmd")
        || lower.ends_with(".ttf")
        || lower.ends_with(".otf")
        || lower.ends_with(".ttc")
        || lower == TRANSLATION_PATCH_FILE
        || lower.starts_with("metadata/")
}

fn normalize_text_encoding(raw: Option<&str>) -> String {
    match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("sjis") | Some("shift_jis") | Some("cp932") => "sjis".into(),
        Some("gbk") | Some("gb18030") | Some("cp936") => "gbk".into(),
        Some("utf8") | Some("utf-8") => "utf8".into(),
        _ => "auto".into(),
    }
}

fn find_translation_patch(
    overlay_buckets: &[Vec<(String, HostFile)>],
    base_by_lower: &BTreeMap<String, &HostFile>,
) -> Option<Vec<u8>> {
    for bucket in overlay_buckets {
        if let Some((_, f)) = bucket
            .iter()
            .find(|(rel, _)| rel.eq_ignore_ascii_case(TRANSLATION_PATCH_FILE))
        {
            if let Ok(bytes) = crysirror_resource::read_all(f.reader.as_ref(), 4096) {
                return Some(bytes);
            }
        }
    }
    if let Some(f) = base_by_lower.get(TRANSLATION_PATCH_FILE) {
        if let Ok(bytes) = crysirror_resource::read_all(f.reader.as_ref(), 4096) {
            return Some(bytes);
        }
    }
    None
}

fn build_virtual_translation_patch(
    existing: Option<&[u8]>,
    text_encoding: &str,
    gbk_wrappers: Option<bool>,
    relaxed_ruby: Option<bool>,
) -> Result<Option<Vec<u8>>> {
    let has_override =
        text_encoding != "auto" || gbk_wrappers.is_some() || relaxed_ruby.is_some();
    if !has_override {
        return Ok(None);
    }
    let mut base: crysirror_translation::qlie::Patch = match existing {
        Some(bytes) => serde_json::from_slice(bytes).unwrap_or_default(),
        None => Default::default(),
    };
    if text_encoding != "auto" {
        base.text_encoding = match text_encoding {
            "sjis" => crysirror_translation::qlie::TextEncoding::Sjis,
            "gbk" => crysirror_translation::qlie::TextEncoding::Gbk,
            "utf8" => crysirror_translation::qlie::TextEncoding::Utf8,
            _ => crysirror_translation::qlie::TextEncoding::Auto,
        };
    }
    if let Some(v) = gbk_wrappers {
        base.gbk_wrappers = v;
    }
    if let Some(v) = relaxed_ruby {
        base.relaxed_ruby = v;
    }
    let out = json!({
        "gbk_wrappers": base.gbk_wrappers,
        "relaxed_ruby": base.relaxed_ruby,
        "text_encoding": base.text_encoding,
    });
    Ok(Some(serde_json::to_vec(&out)?))
}

fn insert_asset_with_encoding_aliases(
    assets: &mut BTreeMap<String, String>,
    logical: String,
    actual: String,
) {
    if !logical.is_ascii() {
        for alt in [
            crysirror_qlie::program::sjis_filename(&logical),
            crysirror_qlie::program::gbk_filename(&logical),
        ]
        .into_iter()
        .flatten()
        {
            if let Ok(alt_key) = crysirror_qlie::program::canonical(&alt) {
                if alt_key != logical && assets.contains_key(&alt_key) {
                    assets.insert(alt_key, actual.clone());
                }
            }
        }
    }
    assets.insert(logical, actual);
}

fn is_tool_exe(name: &str) -> bool {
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

fn read_pe_bytes(file: &HostFile) -> Option<Vec<u8>> {
    let max_pe = crysirror_resource::pe::MAX_PE_BYTES as u64;
    if file.size == 0 || file.size > max_pe {
        return None;
    }
    let bytes = crysirror_resource::read_all(file.reader.as_ref(), max_pe).ok()?;
    crysirror_resource::pe::PeData::parse(&bytes).ok()?;
    Some(bytes)
}

fn has_icon_key_in_pe_bytes(bytes: &[u8]) -> bool {
    let Ok(pe) = crysirror_resource::pe::PeData::parse(bytes) else {
        return false;
    };
    let Ok(resources) = pe.raw_resources(
        &crysirror_resource::pe::PeResourceName::Id(10),
        &|| Ok(()),
    ) else {
        return false;
    };
    const COMPONENT: &[u8] = b"\x06TImage\x0cIconKeyImage";
    resources.into_iter().any(|r| {
        matches!(
            r.name,
            crysirror_resource::pe::PeResourceName::Name(ref n)
                if n.eq_ignore_ascii_case("TFORM1")
        ) && r.bytes.starts_with(b"TPF0")
            && r.bytes.windows(COMPONENT.len()).any(|w| w == COMPONENT)
    })
}

fn has_qlie_engine_markers(bytes: &[u8]) -> bool {
    bytes.windows(4).any(|w| w == b"1PC\xff")
        && (bytes.windows(10).any(|w| w == b"HashVer1.3")
            || bytes.windows(10).any(|w| w == b"HashVer1.4")
            || bytes.windows(11).any(|w| w == b"FilePackVer"))
}

fn is_qlie_lane_feedback_only(file: &HostFile) -> bool {
    let Some(bytes) = read_pe_bytes(file) else {
        return false;
    };
    has_qlie_engine_markers(&bytes)
        && bytes
            .windows(4)
            .any(|w| w == &0xFEC9_753Eu32.to_le_bytes())
        && !bytes
            .windows(4)
            .any(|w| w == &0x0085_F532u32.to_le_bytes())
        && !has_icon_key_in_pe_bytes(&bytes)
}

fn is_evb_file(file: &HostFile, evb_format: Option<&dyn ArchiveFormat>) -> bool {
    let Some(evb) = evb_format else {
        return false;
    };
    evb.probe(file.reader.as_ref())
        .is_ok_and(|probe| probe.confidence > 0)
}

fn is_mz_file(file: &HostFile) -> bool {
    let mut magic = [0u8; 2];
    file.reader.read_at(0, &mut magic).ok() == Some(2) && &magic == b"MZ"
}

fn select_main_exe(
    exes: &[&HostFile],
    base_by_lower: &BTreeMap<String, &HostFile>,
    evb_format: Option<&dyn ArchiveFormat>,
) -> Option<String> {
    if exes.is_empty() {
        return None;
    }
    let pe_exes: Vec<&HostFile> = exes.iter().copied().filter(|e| is_mz_file(e)).collect();
    if pe_exes.is_empty() {
        return None;
    }
    if let Some(f) = pe_exes.iter().find(|e| {
        let lower = normalize_rel(&e.path).to_ascii_lowercase();
        base_by_lower.contains_key(&format!("{lower}.sig"))
            || base_by_lower.contains_key(&format!("{lower}.emb"))
    }) {
        return Some(normalize_rel(&f.path));
    }
    if pe_exes.len() == 1 {
        let only = pe_exes[0];
        let max_pe = crysirror_resource::pe::MAX_PE_BYTES as u64;
        if only.size > max_pe || read_pe_bytes(only).is_some() {
            return Some(normalize_rel(&only.path));
        }
        return None;
    }
    let max_pe = crysirror_resource::pe::MAX_PE_BYTES as u64;
    let in_budget: Vec<(&HostFile, Option<Vec<u8>>)> = pe_exes
        .iter()
        .copied()
        .filter(|e| e.size <= max_pe && !is_evb_file(e, evb_format))
        .map(|e| (e, read_pe_bytes(e)))
        .collect();
    if let Some((best, _)) = in_budget
        .iter()
        .filter(|(_, bytes)| bytes.as_deref().is_some_and(has_icon_key_in_pe_bytes))
        .min_by_key(|(e, _)| e.size)
    {
        return Some(normalize_rel(&best.path));
    }
    if let Some((best, _)) = in_budget
        .iter()
        .filter(|(_, bytes)| bytes.as_deref().is_some_and(has_qlie_engine_markers))
        .min_by_key(|(e, _)| e.size)
    {
        return Some(normalize_rel(&best.path));
    }
    if let Some((best, _)) = in_budget
        .iter()
        .filter(|(_, bytes)| bytes.is_some())
        .max_by_key(|(e, _)| e.size)
    {
        return Some(normalize_rel(&best.path));
    }
    pe_exes
        .iter()
        .copied()
        .filter(|e| e.size > max_pe || read_pe_bytes(e).is_some())
        .max_by_key(|e| e.size)
        .map(|e| normalize_rel(&e.path))
}

fn find_companion_fkey(
    overlay_buckets: &[Vec<(String, HostFile)>],
    base_by_lower: &BTreeMap<String, &HostFile>,
) -> Option<String> {
    for candidate in ["key.fkey", "dll/key.fkey"] {
        for bucket in overlay_buckets {
            if let Some((rel, _)) = bucket
                .iter()
                .find(|(r, _)| r.eq_ignore_ascii_case(candidate))
            {
                return Some(rel.clone());
            }
        }
        if let Some(f) = base_by_lower.get(candidate) {
            return Some(normalize_rel(&f.path));
        }
    }
    None
}

fn safe_font_alias(stem: &str, index: usize, existing: &BTreeSet<String>) -> String {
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
        format!("qlie-patch-font-{index}")
    };
    if !existing.contains(&base) {
        return base;
    }
    format!("qlie-patch-font-{index}")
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
        let norm = normalize_rel(&file.path);
        candidates.push((norm, (*file).clone()));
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
        // Only root or Font(s)/ directory loose fonts.
        if let Some((dir, rest)) = rel.split_once('/') {
            if rest.contains('/') || !matches!(dir.to_ascii_lowercase().as_str(), "font" | "fonts")
            {
                continue;
            }
        }
        if host.size == 0 || host.size > MAX_FONT_BYTES {
            continue;
        }
        let mut header = [0u8; 4];
        if host.reader.read_at(0, &mut header).ok() != Some(4) {
            continue;
        }
        if !matches!(&header, [0x00, 0x01, 0x00, 0x00] | b"OTTO" | b"ttcf" | b"true") {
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
        let alias = safe_font_alias(stem, out.len(), &seen_aliases);
        seen_aliases.insert(alias.clone());
        out.push((alias, host));
    }
    out
}

fn discover_packed_fonts(
    storage: &dyn crysirror_core::service::ClientStorage,
    assets: &BTreeMap<String, String>,
) -> Vec<(String, Vec<u8>)> {
    let mut candidate_actuals: Vec<String> = Vec::new();
    let mut seen_actuals: BTreeSet<String> = BTreeSet::new();
    let mut push_candidate = |actual: String| {
        let key = actual.to_ascii_lowercase();
        if seen_actuals.insert(key) {
            candidate_actuals.push(actual);
        }
    };

    if let Some(fontdata_actual) = assets
        .get("system/font/fontdata.txt")
        .or_else(|| assets.get("system/font/fontdata.dat"))
    {
        if let Ok(vfs) = VfsPath::new(Mount::Asset, fontdata_actual) {
            if let Ok(reader) = storage.open_asset(&vfs) {
                if let Ok(bytes) = crysirror_resource::read_all(reader.as_ref(), 1024 * 1024) {
                    if let Ok(text) = crysirror_qlie::program::decode_text(&bytes) {
                        for line in text.lines() {
                            let Some((raw_key, raw_val)) = line.split_once('=') else {
                                continue;
                            };
                            let key = raw_key.trim().to_ascii_lowercase();
                            if !key.starts_with("extfont[") || !key.ends_with(']') {
                                continue;
                            }
                            let val = raw_val.trim().trim_matches('"');
                            if val.is_empty() {
                                continue;
                            }
                            for probe in [val.to_owned(), format!("system/font/{val}")] {
                                if let Ok(canon) = crysirror_qlie::program::canonical(&probe) {
                                    if let Some(actual) = assets.get(&canon) {
                                        push_candidate(actual.clone());
                                        break;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    for (logical, actual) in assets {
        if logical.starts_with("system/font/")
            && (logical.ends_with(".ttf") || logical.ends_with(".otf") || logical.ends_with(".ttc"))
        {
            push_candidate(actual.clone());
        }
    }

    let mut seen_aliases = BTreeSet::new();
    let mut out = Vec::new();
    for actual in candidate_actuals {
        if out.len() >= MAX_LOOSE_FONTS {
            break;
        }
        let Ok(vfs) = VfsPath::new(Mount::Asset, &actual) else {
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
        if reader.read_at(0, &mut header).ok() != Some(4) {
            continue;
        }
        if !matches!(&header, [0x00, 0x01, 0x00, 0x00] | b"OTTO" | b"ttcf" | b"true") {
            continue;
        }
        let Ok(bytes) = crysirror_resource::read_all(reader.as_ref(), MAX_FONT_BYTES)
        else {
            continue;
        };
        let file_name = actual.rsplit('/').next().unwrap_or(&actual);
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
        let alias = safe_font_alias(stem, out.len(), &seen_aliases);
        seen_aliases.insert(alias.clone());
        out.push((alias, bytes));
    }
    out
}

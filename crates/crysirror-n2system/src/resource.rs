// SPDX-License-Identifier: MPL-2.0
//! Scoped NSS preparation, multi-encoding decode/encode, and cross-codepage
//! VFS resolution. Files and archives stay behind ClientStorage.
use crate::{program::Module, source, vm::module_name};
use anyhow::{Context, Result, bail, ensure};
use crysirror_core::{
    path::{Mount, VfsPath},
    service::ClientStorage,
};
use crysirror_tasks::Cancellation;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

pub type Catalog = BTreeMap<String, String>;
const FILES: usize = 200_000;
const SOURCE_BYTES: usize = 8 * 1024 * 1024;
const PREPARE_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EncodingProfile {
    Auto,
    ShiftJis,
    Gbk,
    Utf8,
}

pub fn parse_encoding(encoding: &str) -> Result<EncodingProfile> {
    match encoding.trim().to_ascii_lowercase().as_str() {
        "" | "auto" => Ok(EncodingProfile::Auto),
        "shift-jis" | "shift_jis" | "sjis" | "cp932" => Ok(EncodingProfile::ShiftJis),
        "gbk" | "gb18030" | "gb2312" | "cp936" => Ok(EncodingProfile::Gbk),
        "utf-8" | "utf8" => Ok(EncodingProfile::Utf8),
        other => bail!("N2System unsupported source encoding profile: {other}"),
    }
}

pub fn asset_key(path: &str) -> Result<String> {
    let mut normalized = path.trim().replace('\\', "/");
    while normalized.contains("//") {
        normalized = normalized.replace("//", "/");
    }
    let trimmed = normalized.trim_start_matches("./").trim_start_matches('/');
    let path = VfsPath::new(Mount::Asset, trimmed)?;
    Ok(path.relative().to_ascii_lowercase())
}

pub fn catalog(storage: &dyn ClientStorage, cancel: &Cancellation) -> Result<Catalog> {
    let mut result = BTreeMap::new();
    let mut todo = vec![(String::new(), 0)];
    let mut visited = 0usize;
    while let Some((dir, depth)) = todo.pop() {
        cancel.check()?;
        ensure!(depth <= 32, "N2System resource directory depth");
        for name in storage.list(Mount::Asset, &dir)? {
            cancel.check()?;
            visited += 1;
            ensure!(visited <= FILES, "N2System resource catalog capacity");
            ensure!(
                !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\\']),
                "N2System invalid directory entry"
            );
            let path = if dir.is_empty() {
                name
            } else {
                format!("{dir}/{name}")
            };
            let path = VfsPath::new(Mount::Asset, &path)?;
            let Some(metadata) = storage.metadata(Mount::Asset, path.relative())? else {
                continue;
            };
            if metadata.is_directory {
                todo.push((path.relative().into(), depth + 1));
            } else {
                // Defense in depth: if an overlay archive carries a zero-size or
                // metadata-less entry colliding with a base archive directory,
                // still traverse the directory children rather than hiding them.
                let children = if metadata.size.is_none()
                    || !path
                        .relative()
                        .rsplit('/')
                        .next()
                        .unwrap_or("")
                        .contains('.')
                {
                    storage.list(Mount::Asset, path.relative()).unwrap_or_default()
                } else {
                    Vec::new()
                };
                if !children.is_empty() {
                    todo.push((path.relative().into(), depth + 1));
                    continue;
                }
                let key = asset_key(path.relative())?;
                if let Some(prev) = result.insert(key, path.relative().into()) {
                    log::warn!(
                        "N2System case-insensitive resource collision: {} overrides {}",
                        path.relative(),
                        prev
                    );
                }
            }
        }
    }
    Ok(result)
}

fn try_lookup_key(catalog: &Catalog, key: &str, voice_prefix: Option<&str>) -> Option<String> {
    if let Some(found) = catalog.get(key) {
        return Some(found.clone());
    }
    let has_ext = key.rsplit('/').next().unwrap_or("").contains('.');
    let audio_exts = [".ogg", ".wav", ".mp3", ".flac", ".opus"];
    if !has_ext {
        for ext in audio_exts {
            if let Some(found) = catalog.get(&format!("{key}{ext}")) {
                return Some(found.clone());
            }
        }
    }
    // Voice paths in some games omit the leading `voice/` (or configured voice_path)
    // prefix inside `<voice src="...">` tags while storing files under `voice/...`.
    let prefixes: &[&str] = match voice_prefix {
        Some(p) if !p.is_empty() => &[p, "voice"],
        _ => &["voice"],
    };
    for &prefix in prefixes {
        let p = prefix.trim_matches('/');
        if p.is_empty() || key.starts_with(&format!("{p}/")) {
            continue;
        }
        let prefixed = format!("{p}/{key}");
        if let Some(found) = catalog.get(&prefixed) {
            return Some(found.clone());
        }
        if !has_ext {
            for ext in audio_exts {
                if let Some(found) = catalog.get(&format!("{prefixed}{ext}")) {
                    return Some(found.clone());
                }
            }
        }
    }
    // Also check stripping a redundant leading `voice/` if the archive mounts directly under root.
    if let Some(stripped) = key.strip_prefix("voice/") {
        if let Some(found) = catalog.get(stripped) {
            return Some(found.clone());
        }
        if !has_ext {
            for ext in audio_exts {
                if let Some(found) = catalog.get(&format!("{stripped}{ext}")) {
                    return Some(found.clone());
                }
            }
        }
    }
    None
}

fn transcode_candidates(candidate: &str) -> Vec<String> {
    let mut out = Vec::new();
    if candidate.is_ascii() {
        return out;
    }
    // Hybrid GBK script containing SJIS-encoded archive filename bytes -> re-encode as GB18030, decode as SJIS.
    let (gb_bytes, _, gb_err) = encoding_rs::GB18030.encode(candidate);
    if !gb_err {
        let (as_sjis, _) = encoding_rs::SHIFT_JIS.decode_without_bom_handling(&gb_bytes);
        if as_sjis != candidate && !as_sjis.contains('\u{FFFD}') {
            out.push(as_sjis.into_owned());
        }
    }
    // SJIS script referencing GBK-encoded archive filename -> re-encode as SJIS, decode as GB18030.
    let (sj_bytes, _, sj_err) = encoding_rs::SHIFT_JIS.encode(candidate);
    if !sj_err {
        let (as_gbk, _) = encoding_rs::GB18030.decode_without_bom_handling(&sj_bytes);
        if as_gbk != candidate && !as_gbk.contains('\u{FFFD}') {
            out.push(as_gbk.into_owned());
        }
    }
    out
}

fn try_lookup_with_bank_fallbacks(
    catalog: &Catalog,
    key: &str,
    voice_prefix: Option<&str>,
) -> Option<String> {
    if let Some(found) = try_lookup_key(catalog, key, voice_prefix) {
        return Some(found);
    }
    // Numbered bank fallback: multi-volume NPA archives (`cg2.npa`, `cg3.npa`,
    // `sound2.npa`, `voice2.npa`, `ex2.npa`) mount into their base bank prefix
    // (`cg/`, `sound/`, `voice/`, `ex/`) while scripts may reference `sound2/...`
    // or `cg2/...` explicitly.
    let mut normalized_key = None;
    if let Some((first, rest)) = key.split_once('/') {
        let base = first.trim_end_matches(|c: char| c.is_ascii_digit());
        if !base.is_empty() && base.len() < first.len() {
            let alt = format!("{base}/{rest}");
            if let Some(found) = try_lookup_key(catalog, &alt, voice_prefix) {
                return Some(found);
            }
            normalized_key = Some(alt);
        }
    }
    let effective = normalized_key.as_deref().unwrap_or(key);
    // Cross-bank fallback (`cg/` <-> `ex/`).
    if let Some(rest) = effective.strip_prefix("cg/") {
        if let Some(found) = try_lookup_key(catalog, &format!("ex/{rest}"), voice_prefix) {
            return Some(found);
        }
    } else if let Some(rest) = effective.strip_prefix("ex/") {
        if let Some(found) = try_lookup_key(catalog, &format!("cg/{rest}"), voice_prefix) {
            return Some(found);
        }
    }
    None
}

fn try_resolve_candidate(
    catalog: &Catalog,
    candidate: &str,
    voice_prefix: Option<&str>,
) -> Option<String> {
    if let Ok(key) = asset_key(candidate) {
        if let Some(found) = try_lookup_with_bank_fallbacks(catalog, &key, voice_prefix) {
            return Some(found);
        }
    }
    for alt in transcode_candidates(candidate) {
        if let Ok(key) = asset_key(&alt) {
            if let Some(found) = try_lookup_with_bank_fallbacks(catalog, &key, voice_prefix) {
                return Some(found);
            }
        }
    }
    None
}

pub fn resolve_with_voice(
    catalog: &Catalog,
    path: &str,
    voice_prefix: Option<&str>,
) -> Result<String> {
    let trimmed = path.trim();
    // Strip `[ボイス]` / `[voice]` prefix used in some N2System scripts.
    let cleaned = trimmed
        .strip_prefix("[ボイス]")
        .or_else(|| trimmed.strip_prefix("[voice]"))
        .or_else(|| trimmed.strip_prefix("[VOICE]"))
        .map(|s| s.trim())
        .unwrap_or(trimmed);
    if cleaned.is_empty() {
        bail!("N2System resource not found: {path}");
    }
    if let Some(found) = try_resolve_candidate(catalog, cleaned, voice_prefix) {
        return Ok(found);
    }
    // Validate path shape if lookup failed so unsafe paths still surface clearly.
    let _ = asset_key(cleaned)?;
    bail!("N2System resource not found: {path}")
}

pub fn resolve(catalog: &Catalog, path: &str) -> Result<String> {
    resolve_with_voice(catalog, path, None)
}

fn is_probably_binary(bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return false;
    }
    // UTF-16 BOMs legitimately contain NUL bytes; allow them.
    if matches!(
        encoding_rs::Encoding::for_bom(bytes),
        Some((e, _)) if e == encoding_rs::UTF_16LE || e == encoding_rs::UTF_16BE
    ) {
        return false;
    }
    if bytes.contains(&0) {
        return true;
    }
    let sample = &bytes[..bytes.len().min(4096)];
    let bad_ctrl = sample
        .iter()
        .filter(|&&b| b < 0x20 && !matches!(b, b'\t' | b'\r' | b'\n' | 0x0b | 0x0c | 0x1a))
        .count();
    bad_ctrl * 10 > sample.len()
}

fn check_tolerance(text: &str, had_errors: bool) -> Result<()> {
    if !had_errors {
        return Ok(());
    }
    let replacements = text.chars().filter(|&c| c == '\u{FFFD}').count();
    let total = text.chars().count().max(1);
    // Allow minor mixed-byte artifacts found in real fan-translated NSS scripts
    // while rejecting genuinely corrupted or wrong-encoding binary payloads.
    ensure!(
        replacements <= 32 && replacements * 100 <= total * 5,
        "N2System malformed NSS source encoding ({replacements} invalid sequences in {total} chars)"
    );
    Ok(())
}

fn score_sjis_vs_gbk(sjis: &str, gbk: &str) -> (i64, i64) {
    let mut sjis_kana = 0i64;
    let mut sjis_hw_kana = 0i64;
    let mut sjis_cjk = 0i64;
    let mut sjis_rep = 0i64;
    let mut sjis_ctrl = 0i64;
    for ch in sjis.chars() {
        match ch {
            '\u{3041}'..='\u{3096}' | '\u{30A1}'..='\u{30FA}' | '\u{30FC}' => sjis_kana += 1,
            '\u{FF61}'..='\u{FF9F}' => sjis_hw_kana += 1,
            '\u{4E00}'..='\u{9FFF}' => sjis_cjk += 1,
            '\u{FFFD}' => sjis_rep += 1,
            c if c.is_control() && !matches!(c, '\t' | '\r' | '\n') => sjis_ctrl += 1,
            _ => {}
        }
    }
    let mut gbk_cjk = 0i64;
    let mut gbk_punct = 0i64;
    let mut gbk_rep = 0i64;
    let mut gbk_ctrl = 0i64;
    let mut gbk_pua = 0i64;
    for ch in gbk.chars() {
        match ch {
            '\u{4E00}'..='\u{9FFF}' => gbk_cjk += 1,
            '\u{3000}'..='\u{303F}' | '\u{FF01}'..='\u{FF5E}' | '\u{2014}' | '\u{2018}'..='\u{201F}' | '\u{2026}' => gbk_punct += 1,
            '\u{E000}'..='\u{F8FF}' => gbk_pua += 1,
            '\u{FFFD}' => gbk_rep += 1,
            c if c.is_control() && !matches!(c, '\t' | '\r' | '\n') => gbk_ctrl += 1,
            _ => {}
        }
    }
    // Hybrid CN-patched scripts (e.g. SJIS comments + GBK UI/dialogue strings)
    // have invalid Shift-JIS sequences + halfwidth-katakana GBK artifacts while
    // decoding cleanly with 0 errors in GB18030. Pure JP Shift-JIS has 0 errors
    // and ~0 halfwidth katakana.
    if sjis_rep > 0 && gbk_rep == 0 && sjis_hw_kana >= 8 {
        return (0, 1_000_000 + gbk_cjk);
    }
    // Strong pure Japanese Shift-JIS signature: substantial fullwidth kana,
    // no decoding errors, and very few halfwidth katakana (which GBK text produces when misdecoded as SJIS).
    if sjis_kana >= 8 && sjis_rep == 0 && sjis_hw_kana * 6 <= sjis_kana {
        return (1_000_000 + sjis_kana, 0);
    }
    let s_score = sjis_kana * 6 + sjis_cjk - sjis_hw_kana * 8 - sjis_rep * 25 - sjis_ctrl * 15;
    let g_score = gbk_cjk * 2 + gbk_punct * 2 - gbk_rep * 25 - gbk_ctrl * 15 - gbk_pua * 6;
    (s_score, g_score)
}

/// Resolve a single game-wide ANSI codepage (`"gbk"`, `"shift-jis"`, or `"utf-8"`)
/// when `configured` is `"auto"`. Windows N2System executes an entire game under
/// one process codepage; mixing Shift-JIS in `boot.nss` and GBK in scenario
/// scripts would break cross-module entity, variable, and function names.
pub fn detect_game_encoding(
    storage: &dyn ClientStorage,
    catalog: &Catalog,
    script_root: &str,
    entry: &str,
    configured: &str,
    cancel: &Cancellation,
) -> Result<String> {
    if parse_encoding(configured)? != EncodingProfile::Auto {
        return Ok(configured.to_owned());
    }
    let mut sample_paths: Vec<String> = Vec::new();
    let entry_mod = module_name(entry).unwrap_or_else(|_| entry.to_owned());
    let entry_rel = if script_root.is_empty() {
        format!("{entry_mod}.nss")
    } else {
        format!("{script_root}/{entry_mod}.nss")
    };
    if let Ok(resolved) = resolve(catalog, &entry_rel) {
        sample_paths.push(resolved);
    }
    let prefix = if script_root.is_empty() {
        String::new()
    } else {
        format!("{}/", script_root.trim_end_matches('/').to_ascii_lowercase())
    };
    let all_nss: Vec<&String> = catalog
        .iter()
        .filter(|(k, _)| {
            k.ends_with(".nss") && (prefix.is_empty() || k.starts_with(&prefix))
        })
        .map(|(_, actual)| actual)
        .collect();
    if !all_nss.is_empty() {
        let want = 11usize.min(all_nss.len());
        let step = (all_nss.len() / want).max(1);
        for i in (0..all_nss.len()).step_by(step).take(want) {
            let p = all_nss[i];
            if !sample_paths.iter().any(|s| s == p) {
                sample_paths.push(p.clone());
            }
        }
    }

    let mut non_ascii_samples = 0usize;
    let mut utf8_valid = 0usize;
    let mut gbk_only_files = 0usize;
    let mut sjis_clean_files = 0usize;

    for path in sample_paths {
        cancel.check()?;
        let Ok(vfs) = VfsPath::new(Mount::Asset, &path) else {
            continue;
        };
        let Ok(reader) = storage.open_read(&vfs) else {
            continue;
        };
        let Ok(len) = reader.len() else {
            continue;
        };
        if len == 0 || len > 512 * 1024 {
            continue;
        }
        let Ok(bytes) = crysirror_resource::read_all(reader.as_ref(), len) else {
            continue;
        };
        let mut body = bytes.as_slice();
        if let Some((bom_enc, _)) = encoding_rs::Encoding::for_bom(body) {
            if std::ptr::eq(bom_enc, encoding_rs::UTF_8) {
                non_ascii_samples += 1;
                utf8_valid += 1;
            }
            continue;
        }
        while body.last().is_some_and(|&b| b == 0 || b == 0x1a) {
            body = &body[..body.len() - 1];
        }
        if body.is_ascii() || is_probably_binary(body) {
            continue;
        }
        non_ascii_samples += 1;
        if std::str::from_utf8(body).is_ok() {
            utf8_valid += 1;
            continue;
        }
        let (sjis, _) = encoding_rs::SHIFT_JIS.decode_without_bom_handling(body);
        let (gbk, _) = encoding_rs::GB18030.decode_without_bom_handling(body);
        let sjis_rep = sjis.chars().filter(|&c| c == '\u{FFFD}').count();
        let gbk_rep = gbk.chars().filter(|&c| c == '\u{FFFD}').count();
        let sjis_kana = sjis
            .chars()
            .filter(|&c| matches!(c, '\u{3041}'..='\u{3096}' | '\u{30A1}'..='\u{30FA}' | '\u{30FC}'))
            .count();
        let sjis_hw_kana = sjis
            .chars()
            .filter(|&c| matches!(c, '\u{FF61}'..='\u{FF9F}'))
            .count();
        let gbk_cjk = gbk
            .chars()
            .filter(|&c| matches!(c, '\u{4E00}'..='\u{9FFF}'))
            .count();
        if (sjis_rep > 0 && gbk_rep < sjis_rep && gbk_cjk > 0)
            || (sjis_hw_kana >= 16 && sjis_hw_kana * 4 > sjis_kana && gbk_rep == 0 && gbk_cjk > 0)
        {
            gbk_only_files += 1;
        } else if sjis_rep == 0 && sjis_hw_kana * 6 <= sjis_kana.max(1) {
            sjis_clean_files += 1;
        }
    }

    if gbk_only_files > 0 {
        Ok("gbk".into())
    } else if non_ascii_samples > 0 && utf8_valid == non_ascii_samples {
        Ok("utf-8".into())
    } else if sjis_clean_files > 0 {
        Ok("shift-jis".into())
    } else {
        Ok("auto".into())
    }
}

/// Decode NSS script or text file bytes according to the configured encoding
/// profile (`auto`, `shift-jis`/`sjis`, `gbk`, `utf-8`/`utf8`), honoring BOMs,
/// rejecting binary payloads, and tolerating minor mixed-byte artifacts in
/// fan-translated scripts.
pub fn decode(bytes: &[u8], encoding: &str) -> Result<String> {
    if let Some((bom_enc, offset)) = encoding_rs::Encoding::for_bom(bytes) {
        let (text, errors) = bom_enc.decode_without_bom_handling(&bytes[offset..]);
        check_tolerance(&text, errors)?;
        return Ok(text.into_owned());
    }
    // Strip trailing NUL padding (seen in shipped/translated NSS files) and DOS Ctrl+Z EOF markers
    // before checking for interior binary NUL bytes.
    let mut body = bytes;
    while body.last().is_some_and(|&b| b == 0 || b == 0x1a) {
        body = &body[..body.len() - 1];
    }
    ensure!(!is_probably_binary(body), "N2System binary input in text decode");
    let profile = parse_encoding(encoding)?;
    match profile {
        EncodingProfile::Utf8 => {
            let text = std::str::from_utf8(body)
                .context("N2System malformed UTF-8 source encoding")?;
            Ok(text.to_owned())
        }
        EncodingProfile::ShiftJis => {
            let (text, errors) = encoding_rs::SHIFT_JIS.decode_without_bom_handling(body);
            check_tolerance(&text, errors)?;
            Ok(text.into_owned())
        }
        EncodingProfile::Gbk => {
            let (text, errors) = encoding_rs::GB18030.decode_without_bom_handling(body);
            check_tolerance(&text, errors)?;
            Ok(text.into_owned())
        }
        EncodingProfile::Auto => {
            if let Ok(utf8) = std::str::from_utf8(body) {
                return Ok(utf8.to_owned());
            }
            let (sjis, sjis_err) = encoding_rs::SHIFT_JIS.decode_without_bom_handling(body);
            let (gbk, gbk_err) = encoding_rs::GB18030.decode_without_bom_handling(body);
            let (s_score, g_score) = score_sjis_vs_gbk(&sjis, &gbk);
            if g_score > s_score {
                if check_tolerance(&gbk, gbk_err).is_ok() {
                    return Ok(gbk.into_owned());
                }
                check_tolerance(&sjis, sjis_err)?;
                Ok(sjis.into_owned())
            } else {
                if check_tolerance(&sjis, sjis_err).is_ok() {
                    return Ok(sjis.into_owned());
                }
                check_tolerance(&gbk, gbk_err)?;
                Ok(gbk.into_owned())
            }
        }
    }
}

/// Encode text for `WriteFile` using the configured encoding profile. If the
/// target legacy codepage cannot represent characters in `text` (e.g. Chinese
/// save comments under `shift-jis`), falls back cleanly to UTF-8 with BOM so
/// `ReadFile` always round-trips losslessly.
pub fn encode(text: &str, encoding: &str) -> Result<Vec<u8>> {
    let utf8_bom = || {
        let mut out = Vec::with_capacity(3 + text.len());
        out.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
        out.extend_from_slice(text.as_bytes());
        out
    };
    match parse_encoding(encoding)? {
        EncodingProfile::Utf8 => Ok(text.as_bytes().to_vec()),
        EncodingProfile::ShiftJis => {
            let (encoded, _, errors) = encoding_rs::SHIFT_JIS.encode(text);
            if !errors {
                Ok(encoded.into_owned())
            } else {
                Ok(utf8_bom())
            }
        }
        EncodingProfile::Gbk => {
            let (encoded, _, errors) = encoding_rs::GB18030.encode(text);
            if !errors {
                Ok(encoded.into_owned())
            } else {
                Ok(utf8_bom())
            }
        }
        EncodingProfile::Auto => {
            if text.is_ascii() {
                return Ok(text.as_bytes().to_vec());
            }
            let (sjis, _, sjis_err) = encoding_rs::SHIFT_JIS.encode(text);
            if !sjis_err {
                return Ok(sjis.into_owned());
            }
            let (gbk, _, gbk_err) = encoding_rs::GB18030.encode(text);
            if !gbk_err {
                return Ok(gbk.into_owned());
            }
            Ok(utf8_bom())
        }
    }
}

/// One worker owns reading, decoding and compilation of a dependency closure.
/// A caller publishes all modules only after the complete closure succeeds.
pub fn modules(
    storage: Arc<dyn ClientStorage>,
    catalog: Arc<Catalog>,
    script_root: &str,
    entry: &str,
    encoding: &str,
    existing: BTreeSet<String>,
    cancel: &Cancellation,
) -> Result<Vec<(String, Module)>> {
    let mut todo = vec![(module_name(entry)?, true)];
    let mut seen = existing;
    let mut result = Vec::new();
    let mut bytes_total = 0usize;
    while let Some((name, is_entry)) = todo.pop() {
        cancel.check()?;
        if !seen.insert(name.clone()) {
            continue;
        }
        ensure!(seen.len() <= 4096, "N2System script module capacity");
        let primary = if script_root.is_empty() {
            format!("{name}.nss")
        } else {
            format!("{script_root}/{name}.nss")
        };
        let resolved = resolve(&catalog, &primary).or_else(|err| {
            if !script_root.is_empty() && name.contains('/') {
                resolve(&catalog, &format!("{name}.nss"))
            } else {
                Err(err)
            }
        });
        let source = match resolved {
            Ok(path) => path,
            Err(err) if !is_entry => {
                // Retail Nitroplus NPA builds commonly omit optional dev/debug
                // `#include` scripts (e.g. `nss/function_debug.nss`,
                // `nss/function_rm.nss`, `nssex/function_tokuten.nss`). Record
                // an empty module so later unresolved calls don't re-trigger
                // `Step::Load` as a required entry module.
                log::warn!("N2System skipping missing optional #include {primary}: {err:#}");
                result.push((
                    name,
                    Module {
                        entry: None,
                        imports: Vec::new(),
                        routines: BTreeMap::new(),
                    },
                ));
                continue;
            }
            Err(err) => return Err(err),
        };
        let reader = storage.open_read(&VfsPath::new(Mount::Asset, &source)?)?;
        let len = usize::try_from(reader.len()?).context("N2System NSS source length")?;
        ensure!(
            len <= SOURCE_BYTES && len <= PREPARE_BYTES.saturating_sub(bytes_total),
            "N2System source preparation byte budget"
        );
        bytes_total += len;
        let bytes = crysirror_resource::read_all(reader.as_ref(), len as u64)?;
        cancel.check()?;
        let text = decode(&bytes, encoding)?;
        let parsed =
            source::Source::parse(&text).with_context(|| format!("N2System parse {source}"))?;
        let module =
            Module::compile(parsed).with_context(|| format!("N2System compile {source}"))?;
        for import in &module.imports {
            todo.push((module_name(import)?, false));
        }
        result.push((name, module));
    }
    Ok(result)
}

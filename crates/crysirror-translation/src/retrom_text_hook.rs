// SPDX-License-Identifier: MPL-2.0
//! Shared Retrom `RTXTTHK1` zero-latency binary translation dictionary parser and lookup engine.
//!
//! Designed in `crysirror-translation` so QLIE and future CrySirror engine adapters share one
//! strict, fail-fast `RTXTTHK1` reader and collision-safe `by_id` / `speakers` / `by_text`
//! lookup implementation without synchronous host callbacks.
use anyhow::{Result, bail};
use std::collections::{HashMap, HashSet};

pub const TEXT_HOOK_MAGIC: &[u8; 8] = b"RTXTTHK1";
pub const TEXT_HOOK_VERSION: u32 = 1;
pub const TEXT_HOOK_FLAG_FONT_PRIORITY: u32 = 1 << 0;
pub const TEXT_HOOK_FLAG_EXT_CJK: u32 = 1 << 1;

/// Maximum accepted `RTXTTHK1` binary size (`64 MiB`).
pub const MAX_TEXT_HOOK_BYTES: usize = 64 * 1024 * 1024;
const MAX_SECTION_ENTRIES: usize = 2_000_000;
const MAX_STRING_BYTES: usize = 1_048_576;

/// Unified zero-latency `RTXTTHK1` text hook dictionary.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RetromTextHook {
    active: bool,
    font_priority: bool,
    ext_cjk: bool,
    speakers: HashMap<String, String>,
    by_id: HashMap<String, String>,
    by_id_scoped: HashMap<String, String>,
    by_id_basename: HashMap<String, Option<String>>,
    by_text: HashMap<String, String>,
    translated_values: HashSet<String>,
}

impl RetromTextHook {
    /// Strictly parses an `RTXTTHK1` binary payload, failing fast on invalid magic,
    /// unsupported version, oversized/truncated payloads, count overflows, invalid UTF-8,
    /// or trailing bytes.
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < 28 || bytes.len() > MAX_TEXT_HOOK_BYTES {
            bail!("RTXTTHK1 payload size {} is out of bounds", bytes.len());
        }
        if &bytes[..8] != TEXT_HOOK_MAGIC {
            bail!("RTXTTHK1 has invalid magic");
        }
        let version = u32::from_le_bytes(bytes[8..12].try_into().expect("4-byte version"));
        if version != TEXT_HOOK_VERSION {
            bail!("RTXTTHK1 unsupported version {version}");
        }
        let flags = u32::from_le_bytes(bytes[12..16].try_into().expect("4-byte flags"));
        let font_priority = (flags & TEXT_HOOK_FLAG_FONT_PRIORITY) != 0;
        let ext_cjk = (flags & TEXT_HOOK_FLAG_EXT_CJK) != 0;

        let mut pos = 16usize;
        let speakers = read_section(bytes, &mut pos, "speakers")?;
        let by_id = read_section(bytes, &mut pos, "by_id")?;
        let by_text = read_section(bytes, &mut pos, "by_text")?;
        if pos != bytes.len() {
            bail!("RTXTTHK1 has {} trailing bytes", bytes.len() - pos);
        }

        let active = !speakers.is_empty() || !by_id.is_empty() || !by_text.is_empty();
        let (by_id_scoped, by_id_basename) = build_scoped_id_index(&by_id);
        let translated_values = collect_translated_values(&speakers, &by_id, &by_text);
        Ok(Self {
            active,
            font_priority,
            ext_cjk,
            speakers,
            by_id,
            by_id_scoped,
            by_id_basename,
            by_text,
            translated_values,
        })
    }

    #[inline]
    pub fn is_active(&self) -> bool {
        self.active
    }

    #[inline]
    pub fn font_priority(&self) -> bool {
        self.font_priority
    }

    #[inline]
    pub fn needs_ext_cjk(&self) -> bool {
        self.ext_cjk
    }

    #[inline]
    pub fn speakers_len(&self) -> usize {
        self.speakers.len()
    }

    #[inline]
    pub fn by_id_len(&self) -> usize {
        self.by_id.len()
    }

    #[inline]
    pub fn by_text_len(&self) -> usize {
        self.by_text.len()
    }

    #[inline]
    pub fn has_scoped_ids(&self) -> bool {
        !self.by_id_scoped.is_empty()
    }

    /// Returns `true` when `text` (or its trimmed/CRLF-normalized core) matches a known
    /// target translation string, preventing accidental double translation across chained
    /// boundaries (e.g. dialogue -> backlog / save metadata).
    pub fn is_already_translated(&self, text: &str) -> bool {
        if self.translated_values.is_empty() || text.is_empty() {
            return false;
        }
        if self.translated_values.contains(text) {
            return true;
        }
        let trimmed = text.trim();
        if !trimmed.is_empty() && trimmed != text && self.translated_values.contains(trimmed) {
            return true;
        }
        if text.contains("\r\n") {
            let norm = text.replace("\r\n", "\n");
            if self.translated_values.contains(&norm) {
                return true;
            }
            let norm_trim = norm.trim();
            if !norm_trim.is_empty() && self.translated_values.contains(norm_trim) {
                return true;
            }
        }
        false
    }

    /// Exact raw `by_id` lookup without script qualification.
    pub fn resolve_by_id(&self, id: &str) -> Option<&str> {
        if !self.active || id.is_empty() {
            return None;
        }
        self.by_id.get(id).map(String::as_str)
    }

    /// Exact lookup in `speakers`.
    pub fn lookup_speaker_exact(&self, name: &str) -> Option<&str> {
        if !self.active || name.is_empty() {
            return None;
        }
        self.speakers.get(name).map(String::as_str)
    }

    /// Iterates over original (source) speaker names whose `speakers` mapping
    /// produces `translated` (exact or ASCII case-insensitive). Preserves
    /// engine voice-actor lookup tables keyed by original speaker names.
    pub fn original_speakers_for<'a>(
        &'a self,
        translated: &'a str,
    ) -> impl Iterator<Item = &'a str> {
        self.speakers
            .iter()
            .filter(move |(_, dst)| {
                !translated.is_empty()
                    && (dst.as_str() == translated || dst.eq_ignore_ascii_case(translated))
            })
            .map(|(src, _)| src.as_str())
    }

    /// Exact lookup in `by_text` (checking `\r\n` -> `\n` normalization as well).
    pub fn lookup_by_text(&self, text: &str) -> Option<String> {
        if !self.active || text.is_empty() {
            return None;
        }
        if let Some(mapped) = self.by_text.get(text) {
            return Some(mapped.clone());
        }
        if text.contains("\r\n") {
            let normalized = text.replace("\r\n", "\n");
            if let Some(mapped) = self.by_text.get(&normalized) {
                return Some(mapped.clone());
            }
        }
        None
    }

    /// Collision-safe script-scoped `by_id` lookup.
    ///
    /// Matches ONLY script-qualified `<script>\0<id>` or `<script>#<id>` keys where
    /// `<script>` is non-empty and does NOT end with `.json`. Bare integer keys
    /// (such as single-file MTool sequential IDs) and `.json` script paths are never
    /// matched here so they cannot collide with script line numbers or bytecode offsets.
    pub fn resolve_scoped_by_id(&self, script: &str, id: &str) -> Option<&str> {
        if !self.active || self.by_id_scoped.is_empty() {
            return None;
        }
        let script_candidates = script_name_candidates(script);
        if script_candidates.is_empty() {
            return None;
        }
        let id_candidates = id_key_candidates(id);
        if id_candidates.is_empty() {
            return None;
        }
        for script_cand in &script_candidates {
            for id_cand in &id_candidates {
                let exact_nul = format!("{script_cand}\0{id_cand}");
                if let Some(mapped) = self.by_id.get(&exact_nul) {
                    return Some(mapped.as_str());
                }
                let exact_hash = format!("{script_cand}#{id_cand}");
                if let Some(mapped) = self.by_id.get(&exact_hash) {
                    return Some(mapped.as_str());
                }
                let lower_key = format!(
                    "{}\0{}",
                    script_cand.to_ascii_lowercase(),
                    id_cand.to_ascii_lowercase()
                );
                if let Some(mapped) = self.by_id_scoped.get(&lower_key) {
                    return Some(mapped.as_str());
                }
            }
        }
        // Unambiguous basename fallback (only matches when no two distinct
        // script paths in `by_id` share the same basename + entry ID).
        if let Some(basename) = script_basename_lower(script) {
            for id_cand in &id_candidates {
                let base_key = format!("{basename}\0{}", id_cand.to_ascii_lowercase());
                if let Some(Some(mapped)) = self.by_id_basename.get(&base_key) {
                    return Some(mapped.as_str());
                }
            }
        }
        None
    }

    /// Resolve a speaker name: checks `speakers`, then `by_text`, then `【speaker】`
    /// bracket wrapper, then whitespace-preserving trimmed lookup.
    pub fn resolve_speaker(&self, name: &str) -> Option<String> {
        if !self.active || name.is_empty() || self.is_already_translated(name) {
            return None;
        }
        if let Some(mapped) = self.speakers.get(name) {
            return Some(mapped.clone());
        }
        if let Some(mapped) = self.by_text.get(name) {
            return Some(mapped.clone());
        }
        let (leading, trimmed, trailing) = split_whitespace(name);
        if trimmed.is_empty() {
            return None;
        }
        if let Some(inner) = trimmed
            .strip_prefix('\u{3010}')
            .and_then(|rest| rest.strip_suffix('\u{3011}'))
            && !inner.is_empty()
            && !inner.contains('\u{3011}')
            && !self.is_already_translated(inner)
            && let Some(mapped) = self.speakers.get(inner).or_else(|| self.by_text.get(inner))
        {
            return Some(format!("{leading}\u{3010}{mapped}\u{3011}{trailing}"));
        }
        if trimmed != name {
            if let Some(mapped) = self
                .speakers
                .get(trimmed)
                .or_else(|| self.by_text.get(trimmed))
            {
                return Some(format!("{leading}{mapped}{trailing}"));
            }
        }
        None
    }

    /// Provenance-aware speaker name lookup: checks collision-safe script-scoped
    /// `by_id` first, then falls back to [`Self::resolve_speaker`].
    pub fn resolve_speaker_with_source(
        &self,
        script: Option<&str>,
        id: Option<&str>,
        name: &str,
    ) -> Option<String> {
        if !self.active || name.is_empty() || self.is_already_translated(name) {
            return None;
        }
        if let (Some(script_name), Some(entry_id)) = (script, id)
            && let Some(mapped) = self.resolve_scoped_by_id(script_name, entry_id)
        {
            return Some(mapped.to_owned());
        }
        self.resolve_speaker(name)
    }

    /// Provenance-aware display text lookup: checks collision-safe script-scoped
    /// `by_id` first, then falls back to [`Self::resolve_text`].
    pub fn resolve_text_with_source(
        &self,
        script: Option<&str>,
        id: Option<&str>,
        text: &str,
    ) -> Option<String> {
        if !self.active || text.is_empty() || self.is_already_translated(text) {
            return None;
        }
        if let (Some(script_name), Some(entry_id)) = (script, id)
            && let Some(mapped) = self.resolve_scoped_by_id(script_name, entry_id)
        {
            return Some(mapped.to_owned());
        }
        self.resolve_text(text)
    }

    /// Resolve display text:
    /// 1. Exact lookup (`by_text` -> `speakers`, including `\r\n` -> `\n` normalization)
    /// 2. Whitespace-preserving trimmed lookup (`【speaker】`, `【speaker】body`, trimmed text)
    /// 3. Multi-line per-line fallback when `text` contains >= 2 non-empty `\n`-separated lines
    pub fn resolve_text(&self, text: &str) -> Option<String> {
        if !self.active || text.is_empty() || self.is_already_translated(text) {
            return None;
        }
        if let Some(mapped) = self.resolve_text_whole(text) {
            return Some(mapped);
        }
        self.resolve_multiline(text)
    }

    fn resolve_text_whole(&self, text: &str) -> Option<String> {
        if text.is_empty() || self.is_already_translated(text) {
            return None;
        }
        if let Some(mapped) = self.lookup_direct(text) {
            return Some(mapped);
        }
        let (leading, trimmed, trailing) = split_whitespace(text);
        if trimmed.is_empty() {
            return None;
        }
        if trimmed != text
            && let Some(mapped) = self.lookup_direct(trimmed)
        {
            return Some(format!("{leading}{mapped}{trailing}"));
        }
        if let Some(mapped) = self.resolve_speaker_prefix(trimmed) {
            return Some(format!("{leading}{mapped}{trailing}"));
        }
        None
    }

    fn resolve_multiline(&self, text: &str) -> Option<String> {
        if !text.contains('\n') {
            return None;
        }
        let has_crlf = text.contains("\r\n");
        let normalized = if has_crlf {
            text.replace("\r\n", "\n")
        } else {
            text.to_owned()
        };
        let non_empty_lines = normalized
            .split('\n')
            .filter(|line| !line.trim().is_empty())
            .count();
        if non_empty_lines < 2 {
            return None;
        }
        let mut changed = false;
        let mut lines = Vec::new();
        for line in normalized.split('\n') {
            if let Some(mapped) = self.resolve_text_whole(line) {
                changed = true;
                lines.push(mapped);
            } else {
                lines.push(line.to_owned());
            }
        }
        changed.then(|| {
            if has_crlf {
                lines.join("\r\n")
            } else {
                lines.join("\n")
            }
        })
    }

    fn lookup_direct(&self, text: &str) -> Option<String> {
        if let Some(mapped) = self.by_text.get(text) {
            return Some(mapped.clone());
        }
        if let Some(mapped) = self.speakers.get(text) {
            return Some(mapped.clone());
        }
        if text.contains("\r\n") {
            let normalized = text.replace("\r\n", "\n");
            if self.is_already_translated(&normalized) {
                return None;
            }
            if let Some(mapped) = self.by_text.get(&normalized) {
                return Some(mapped.clone());
            }
            if let Some(mapped) = self.speakers.get(&normalized) {
                return Some(mapped.clone());
            }
        }
        None
    }

    fn resolve_speaker_prefix(&self, trimmed: &str) -> Option<String> {
        let after_open = trimmed.strip_prefix('\u{3010}')?;
        let (speaker, rest) = after_open.split_once('\u{3011}')?;
        if speaker.is_empty() {
            return None;
        }
        let translated_speaker = self.resolve_speaker(speaker);
        if rest.is_empty() {
            return translated_speaker.map(|sp| format!("\u{3010}{sp}\u{3011}"));
        }
        let translated_rest = self.resolve_text_whole(rest);
        if translated_speaker.is_none() && translated_rest.is_none() {
            return None;
        }
        let out_speaker = translated_speaker.as_deref().unwrap_or(speaker);
        let out_rest = translated_rest.as_deref().unwrap_or(rest);
        Some(format!("\u{3010}{out_speaker}\u{3011}{out_rest}"))
    }
}

pub fn split_whitespace(text: &str) -> (&str, &str, &str) {
    let trimmed_start = text.trim_start();
    let lead_len = text.len() - trimmed_start.len();
    let trimmed = trimmed_start.trim_end();
    let trail_start = lead_len + trimmed.len();
    (&text[..lead_len], trimmed, &text[trail_start..])
}

fn collect_translated_values(
    speakers: &HashMap<String, String>,
    by_id: &HashMap<String, String>,
    by_text: &HashMap<String, String>,
) -> HashSet<String> {
    let mut set = HashSet::with_capacity(speakers.len() + by_id.len() + by_text.len());
    for (k, v) in speakers.iter().chain(by_id.iter()).chain(by_text.iter()) {
        if v.is_empty() || v == k {
            continue;
        }
        set.insert(v.clone());
        let trimmed = v.trim();
        if !trimmed.is_empty() && trimmed != v.as_str() {
            set.insert(trimmed.to_owned());
        }
        if v.contains("\r\n") {
            let norm = v.replace("\r\n", "\n");
            let norm_trim = norm.trim().to_owned();
            set.insert(norm);
            if !norm_trim.is_empty() {
                set.insert(norm_trim);
            }
        }
    }
    set
}

fn normalize_script_path(script: &str) -> String {
    let mut normalized = script.trim().replace('\\', "/");
    while let Some(rest) = normalized
        .strip_prefix("./")
        .or_else(|| normalized.strip_prefix('/'))
    {
        normalized = rest.to_owned();
    }
    normalized
}

fn is_disallowed_script_path(path: &str) -> bool {
    path.is_empty()
        || path
            .get(path.len().saturating_sub(5)..)
            .is_some_and(|ext| ext.eq_ignore_ascii_case(".json"))
}

fn push_unique_candidate(out: &mut Vec<String>, candidate: String) {
    if !is_disallowed_script_path(&candidate) && !out.iter().any(|existing| existing == &candidate) {
        out.push(candidate);
    }
}

fn script_name_candidates(script: &str) -> Vec<String> {
    let normalized = normalize_script_path(script);
    if is_disallowed_script_path(&normalized) {
        return Vec::new();
    }
    let mut out = Vec::new();
    push_unique_candidate(&mut out, normalized.clone());
    push_unique_candidate(&mut out, normalized.to_ascii_lowercase());

    if let Some((archive, raw_entry)) = normalized.rsplit_once(':') {
        let entry = normalize_script_path(raw_entry);
        if !is_disallowed_script_path(&entry) {
            push_unique_candidate(&mut out, entry.clone());
            push_unique_candidate(&mut out, entry.to_ascii_lowercase());
            let archive_norm = normalize_script_path(archive);
            if !archive_norm.is_empty() {
                let archive_path = format!("{archive_norm}/{entry}");
                push_unique_candidate(&mut out, archive_path.clone());
                push_unique_candidate(&mut out, archive_path.to_ascii_lowercase());
                if let Some((stem, _)) = archive_norm.rsplit_once('.')
                    && !stem.is_empty()
                {
                    let stem_path = format!("{stem}/{entry}");
                    push_unique_candidate(&mut out, stem_path.clone());
                    push_unique_candidate(&mut out, stem_path.to_ascii_lowercase());
                }
            }
            if let Some((_, basename)) = entry.rsplit_once('/') {
                push_unique_candidate(&mut out, basename.to_owned());
                push_unique_candidate(&mut out, basename.to_ascii_lowercase());
            }
        }
    } else if let Some((_, basename)) = normalized.rsplit_once('/') {
        push_unique_candidate(&mut out, basename.to_owned());
        push_unique_candidate(&mut out, basename.to_ascii_lowercase());
    }
    out
}

fn script_basename_lower(script: &str) -> Option<String> {
    let normalized = normalize_script_path(script);
    if is_disallowed_script_path(&normalized) {
        return None;
    }
    let tail = normalized
        .rsplit_once(':')
        .map(|(_, entry)| entry)
        .unwrap_or(&normalized);
    let tail = normalize_script_path(tail);
    let basename = tail
        .rsplit_once('/')
        .map(|(_, name)| name)
        .unwrap_or(&tail);
    if is_disallowed_script_path(basename) {
        None
    } else {
        Some(basename.to_ascii_lowercase())
    }
}

fn parse_line_or_offset_id(id: &str) -> Option<u64> {
    let trimmed = id.trim();
    if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        if !hex.is_empty() {
            return u64::from_str_radix(hex, 16).ok();
        }
        return None;
    }
    if let Some(rest) = trimmed
        .strip_prefix('L')
        .or_else(|| trimmed.strip_prefix('l'))
        .or_else(|| trimmed.strip_prefix("line:"))
        .or_else(|| trimmed.strip_prefix("LINE:"))
        .or_else(|| trimmed.strip_prefix("line_"))
        .or_else(|| trimmed.strip_prefix("LINE_"))
        && !rest.is_empty()
        && rest.bytes().all(|b| b.is_ascii_digit())
    {
        return rest.parse::<u64>().ok();
    }
    if !trimmed.is_empty() && trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return trimmed.parse::<u64>().ok();
    }
    None
}

fn id_key_candidates(id: &str) -> Vec<String> {
    let trimmed = id.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut push = |cand: String| {
        if !cand.is_empty() && !out.iter().any(|existing| existing == &cand) {
            out.push(cand);
        }
    };
    push(trimmed.to_owned());
    push(trimmed.to_ascii_lowercase());
    if let Some(value) = parse_line_or_offset_id(trimmed) {
        push(value.to_string());
        push(format!("l{value}"));
        push(format!("L{value}"));
        push(format!("0x{value:x}"));
        push(format!("0x{value:08x}"));
    } else if let Some((head, tail)) = trimmed.split_once(':')
        && let Some(line) = parse_line_or_offset_id(head)
        && !tail.is_empty()
        && tail.bytes().all(|b| b.is_ascii_digit())
    {
        push(format!("{line}:{tail}"));
        push(format!("l{line}:{tail}"));
        push(format!("L{line}:{tail}"));
    }
    out
}

fn split_scoped_by_id_key(key: &str) -> Option<(&str, &str)> {
    if let Some((script, id)) = key.split_once('\0') {
        // Multi-file `compileRetromTextHook` key: `<file.path>\0<entry.id>`.
        // If `entry.id` itself carries `<script>#<local_id>` (either repeating
        // `<file.path>` or embedding a non-`.json` script inside a `.json`
        // translation wrapper like `ch01.json\0scenario/01.s#42`), unwrap it.
        if let Some((id_script, local_id)) = id.rsplit_once('#')
            && !id_script.is_empty()
            && !local_id.is_empty()
            && (id_script.contains('/') || id_script.contains('\\') || id_script.contains('.'))
            && (normalize_script_path(id_script).eq_ignore_ascii_case(&normalize_script_path(script))
                || is_disallowed_script_path(&normalize_script_path(script)))
        {
            return Some((id_script, local_id));
        }
        return Some((script, id));
    }
    // Single-file ParaTranz/canonical key: `<canonical_script>#<line_or_id>`
    // (require path separator or file extension on the script side so arbitrary
    // bare `#` tokens cannot be misclassified as script-scoped keys).
    if let Some((script, id)) = key.rsplit_once('#')
        && !script.is_empty()
        && !id.is_empty()
        && (script.contains('/') || script.contains('\\') || script.contains('.'))
    {
        return Some((script, id));
    }
    None
}

fn build_scoped_id_index(
    by_id: &HashMap<String, String>,
) -> (HashMap<String, String>, HashMap<String, Option<String>>) {
    let mut scoped = HashMap::new();
    let mut basename_index: HashMap<String, Option<String>> = HashMap::new();
    let mut basename_owner: HashMap<String, String> = HashMap::new();

    // Sort keys so duplicate normalization ties are deterministic.
    let mut keys: Vec<&String> = by_id.keys().collect();
    keys.sort();
    for key in keys {
        let Some((raw_script, raw_id)) = split_scoped_by_id_key(key) else {
            continue;
        };
        let norm_script = normalize_script_path(raw_script);
        if is_disallowed_script_path(&norm_script) {
            continue;
        }
        let norm_script_lower = norm_script.to_ascii_lowercase();
        let norm_id_raw = raw_id.trim().to_ascii_lowercase();
        if norm_id_raw.is_empty() {
            continue;
        }
        let value = &by_id[key];
        let mut id_forms = vec![norm_id_raw.clone()];
        if let Some(num) = parse_line_or_offset_id(&norm_id_raw) {
            for form in [num.to_string(), format!("l{num}"), format!("0x{num:x}")] {
                if !id_forms.iter().any(|existing| existing == &form) {
                    id_forms.push(form);
                }
            }
        } else if let Some((head, tail)) = norm_id_raw.split_once(':')
            && let Some(line) = parse_line_or_offset_id(head)
            && !tail.is_empty()
            && tail.bytes().all(|b| b.is_ascii_digit())
        {
            for form in [format!("{line}:{tail}"), format!("l{line}:{tail}")] {
                if !id_forms.iter().any(|existing| existing == &form) {
                    id_forms.push(form);
                }
            }
        }
        let base_opt = script_basename_lower(&norm_script);
        for id_form in id_forms {
            let scoped_key = format!("{norm_script_lower}\0{id_form}");
            scoped.entry(scoped_key).or_insert_with(|| value.clone());
            if let Some(ref base) = base_opt {
                let base_key = format!("{base}\0{id_form}");
                match basename_owner.get(&base_key) {
                    None => {
                        basename_owner.insert(base_key.clone(), norm_script_lower.clone());
                        basename_index.insert(base_key, Some(value.clone()));
                    }
                    Some(prev_script) if prev_script != &norm_script_lower => {
                        basename_index.insert(base_key, None);
                    }
                    Some(_) => {}
                }
            }
        }
    }
    (scoped, basename_index)
}

fn read_section(bytes: &[u8], pos: &mut usize, label: &str) -> Result<HashMap<String, String>> {
    if *pos + 4 > bytes.len() {
        bail!("RTXTTHK1 truncated reading {label} count");
    }
    let count =
        u32::from_le_bytes(bytes[*pos..*pos + 4].try_into().expect("4-byte count")) as usize;
    *pos += 4;
    if count > MAX_SECTION_ENTRIES {
        bail!("RTXTTHK1 {label} entry count {count} exceeds limit");
    }
    let remaining_pairs = (bytes.len() - *pos) / 8;
    if count > remaining_pairs {
        bail!("RTXTTHK1 truncated reading {label} entries");
    }
    let mut map = HashMap::with_capacity(count);
    for index in 0..count {
        let key = read_utf8_string(bytes, pos, label, index, "key")?;
        let value = read_utf8_string(bytes, pos, label, index, "value")?;
        map.insert(key, value);
    }
    Ok(map)
}

fn read_utf8_string(
    bytes: &[u8],
    pos: &mut usize,
    label: &str,
    index: usize,
    field: &str,
) -> Result<String> {
    if *pos + 4 > bytes.len() {
        bail!("RTXTTHK1 truncated reading {label}[{index}] {field} length");
    }
    let len = u32::from_le_bytes(bytes[*pos..*pos + 4].try_into().expect("4-byte len")) as usize;
    *pos += 4;
    if len > MAX_STRING_BYTES {
        bail!("RTXTTHK1 {label}[{index}] {field} exceeds string byte limit");
    }
    let Some(end) = pos.checked_add(len) else {
        bail!("RTXTTHK1 offset overflow in {label}[{index}] {field}");
    };
    if end > bytes.len() {
        bail!("RTXTTHK1 {label}[{index}] {field} extends past payload end");
    }
    let text = std::str::from_utf8(&bytes[*pos..end])
        .map_err(|err| anyhow::anyhow!("RTXTTHK1 {label}[{index}] {field} is invalid UTF-8: {err}"))?;
    *pos = end;
    Ok(text.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_text_hook(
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
            for &(key, val) in section {
                out.extend_from_slice(&(key.len() as u32).to_le_bytes());
                out.extend_from_slice(key.as_bytes());
                out.extend_from_slice(&(val.len() as u32).to_le_bytes());
                out.extend_from_slice(val.as_bytes());
            }
        }
        out
    }

    #[test]
    fn parses_flags_sections_and_resolves_speakers_and_text() {
        let payload = encode_text_hook(
            TEXT_HOOK_FLAG_FONT_PRIORITY | TEXT_HOOK_FLAG_EXT_CJK,
            &[("アリス", "爱丽丝"), ("共有", "说话人译名")],
            &[("scenario/01.s#12", "按行号译文")],
            &[
                ("共有", "正文译名"),
                ("おはよう。", "早上好。"),
                ("一行目\n二行目", "第一行\n第二行"),
            ],
        );
        let hook = RetromTextHook::parse(&payload).expect("valid RTXTTHK1");
        assert!(hook.is_active());
        assert!(hook.font_priority());
        assert!(hook.needs_ext_cjk());
        assert_eq!(hook.speakers_len(), 2);
        assert_eq!(hook.by_id_len(), 1);
        assert_eq!(hook.by_text_len(), 3);

        // Precedence: resolve_text prefers by_text; resolve_speaker prefers speakers.
        assert_eq!(hook.resolve_text("共有").as_deref(), Some("正文译名"));
        assert_eq!(hook.resolve_speaker("共有").as_deref(), Some("说话人译名"));

        // Speaker brackets & whitespace preservation.
        assert_eq!(hook.resolve_text("【アリス】").as_deref(), Some("【爱丽丝】"));
        assert_eq!(
            hook.resolve_text("　【アリス】\n").as_deref(),
            Some("　【爱丽丝】\n")
        );
        assert_eq!(
            hook.resolve_speaker("  【アリス】 ").as_deref(),
            Some("  【爱丽丝】 ")
        );
        assert_eq!(
            hook.resolve_text("【アリス】おはよう。").as_deref(),
            Some("【爱丽丝】早上好。")
        );

        // CRLF normalization & multiline fallback.
        assert_eq!(
            hook.resolve_text("一行目\r\n二行目").as_deref(),
            Some("第一行\n第二行")
        );
        assert_eq!(
            hook.resolve_text("【アリス】\nおはよう。").as_deref(),
            Some("【爱丽丝】\n早上好。")
        );

        // Already-translated strings are never double-translated.
        assert!(hook.is_already_translated("早上好。"));
        assert_eq!(hook.resolve_text("早上好。"), None);
        assert_eq!(hook.resolve_speaker("爱丽丝"), None);
    }

    #[test]
    fn scoped_by_id_disambiguates_and_blocks_mtool_and_json_collisions() {
        let payload = encode_text_hook(
            TEXT_HOOK_FLAG_FONT_PRIORITY,
            &[("アリス", "爱丽丝（全局）")],
            &[
                // Bare sequential MTool IDs and `.json` files must NEVER match script-scoped queries.
                ("1", "MTool错位1"),
                ("42", "MTool错位42"),
                ("ManualTransFile.json\01", "MTool JSON 错位"),
                ("01.json\042", "GalTransl JSON 错位"),
                // Scoped QLIE script keys in both `<script>\0<line>` and `<script>#<line>` forms.
                ("scenario/01.s\042", "（沉默片刻）"),
                ("scenario/01.s#88", "（欲言又止）"),
                ("scenario\\sub\\02.s\0L15", "子目录第15行"),
                ("scenario/01.s\042:0", "选择第一项"),
                ("scenario/01.s#42:1", "选择第二项"),
                ("ch01.json\0scenario/01.s#L99:0", "包裹JSON内脚本选择"),
                // Ambiguous basename across two scripts must NOT leak across scripts.
                ("ch1/common.s\010", "第一章通用"),
                ("ch2/common.s\010", "第二章通用"),
            ],
            &[],
        );
        let hook = RetromTextHook::parse(&payload).expect("valid RTXTTHK1");
        assert!(!hook.needs_ext_cjk());
        assert!(hook.has_scoped_ids());
        assert_eq!(
            hook.original_speakers_for("爱丽丝（全局）").collect::<Vec<_>>(),
            vec!["アリス"]
        );

        // Exact + case-folded + L-prefixed matching.
        assert_eq!(
            hook.resolve_text_with_source(Some("scenario/01.s"), Some("42"), "……")
                .as_deref(),
            Some("（沉默片刻）")
        );
        assert_eq!(
            hook.resolve_text_with_source(Some("Scenario/01.S"), Some("L42"), "……")
                .as_deref(),
            Some("（沉默片刻）")
        );
        assert_eq!(
            hook.resolve_text_with_source(Some("scenario/01.s"), Some("88"), "……")
                .as_deref(),
            Some("（欲言又止）")
        );
        assert_eq!(
            hook.resolve_scoped_by_id("scenario/01.s", "42:0"),
            Some("选择第一项")
        );
        assert_eq!(
            hook.resolve_scoped_by_id("scenario/01.s", "42:1"),
            Some("选择第二项")
        );
        assert_eq!(
            hook.resolve_scoped_by_id("scenario/01.s", "99:0"),
            Some("包裹JSON内脚本选择")
        );

        // Unambiguous basename fallback matches subdir script cleanly.
        assert_eq!(
            hook.resolve_text_with_source(Some("02.s"), Some("15"), "原文")
                .as_deref(),
            Some("子目录第15行")
        );

        // Collision safety: bare MTool IDs and `.json` entries must never match.
        assert_eq!(
            hook.resolve_text_with_source(Some("scenario/other.s"), Some("1"), "原文"),
            None
        );
        assert_eq!(
            hook.resolve_text_with_source(Some("scenario/other.s"), Some("42"), "原文"),
            None
        );
        assert_eq!(
            hook.resolve_text_with_source(Some("ManualTransFile.json"), Some("1"), "原文"),
            None
        );
        assert_eq!(
            hook.resolve_text_with_source(Some("01.json"), Some("42"), "原文"),
            None
        );

        // Ambiguous basename matches only exact paths.
        assert_eq!(
            hook.resolve_text_with_source(Some("common.s"), Some("10"), "原文"),
            None
        );
        assert_eq!(
            hook.resolve_text_with_source(Some("ch1/common.s"), Some("10"), "原文")
                .as_deref(),
            Some("第一章通用")
        );
        assert_eq!(
            hook.resolve_text_with_source(Some("ch2/common.s"), Some("10"), "原文")
                .as_deref(),
            Some("第二章通用")
        );
    }

    #[test]
    fn rejects_all_malformed_rtxtthk1_payloads_fail_fast() {
        let assert_err = |bytes: &[u8], expected: &str| {
            let err = RetromTextHook::parse(bytes)
                .expect_err("malformed RTXTTHK1 must fail fast")
                .to_string();
            assert!(err.contains("RTXTTHK1"), "missing prefix: {err}");
            assert!(err.contains(expected), "expected {expected:?} in {err:?}");
        };

        assert_err(&[], "payload size 0 is out of bounds");
        assert_err(b"RTXTTHK1", "payload size 8 is out of bounds");

        let mut bad_magic = encode_text_hook(0, &[], &[], &[]);
        bad_magic[0..8].copy_from_slice(b"BADMAGIC");
        assert_err(&bad_magic, "invalid magic");

        let mut bad_ver = encode_text_hook(0, &[], &[], &[]);
        bad_ver[8..12].copy_from_slice(&2u32.to_le_bytes());
        assert_err(&bad_ver, "unsupported version 2");

        let mut trailing = encode_text_hook(0, &[], &[], &[]);
        trailing.push(0);
        assert_err(&trailing, "trailing bytes");

        let mut too_many = encode_text_hook(0, &[], &[], &[]);
        too_many[16..20].copy_from_slice(&2_000_001u32.to_le_bytes());
        assert_err(&too_many, "speakers entry count 2000001 exceeds limit");

        let mut forged = encode_text_hook(0, &[], &[], &[]);
        forged[16..20].copy_from_slice(&100u32.to_le_bytes());
        assert_err(&forged, "truncated reading speakers entries");

        let mut cut_count = encode_text_hook(0, &[("a", "b")], &[], &[]);
        cut_count.truncate(cut_count.len() - 2);
        assert_err(&cut_count, "truncated reading by_text count");

        let mut huge_str = encode_text_hook(0, &[], &[], &[("ab", "cd")]);
        huge_str[28..32].copy_from_slice(&(MAX_STRING_BYTES as u32 + 1).to_le_bytes());
        assert_err(&huge_str, "by_text[0] key exceeds string byte limit");

        let mut past_end = encode_text_hook(0, &[], &[], &[("ab", "cd")]);
        past_end.pop();
        assert_err(&past_end, "by_text[0] value extends past payload end");

        let mut bad_key = encode_text_hook(0, &[], &[], &[("ab", "cd")]);
        bad_key[32] = 0xff;
        assert_err(&bad_key, "by_text[0] key is invalid UTF-8");

        let mut bad_val = encode_text_hook(0, &[], &[], &[("ab", "cd")]);
        let last = bad_val.len() - 1;
        bad_val[last] = 0xff;
        assert_err(&bad_val, "by_text[0] value is invalid UTF-8");

        // Empty valid table parses cleanly as inactive while preserving flags.
        let empty = encode_text_hook(TEXT_HOOK_FLAG_FONT_PRIORITY, &[], &[], &[]);
        let parsed = RetromTextHook::parse(&empty).expect("empty valid table");
        assert!(!parsed.is_active());
        assert!(parsed.font_priority());
        assert!(!parsed.needs_ext_cjk());
    }
}

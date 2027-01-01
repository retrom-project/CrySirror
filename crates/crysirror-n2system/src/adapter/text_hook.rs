// SPDX-License-Identifier: MPL-2.0
//! N2System-specific Retrom `RTXTTHK1` text-hook interception preserving N2System
//! XML markup (`<VOICE>`, `<FONT>`, `<RUBY>`, `<SPAN>`, `<K>`, `<P>`, `<?>`,
//! `<PRE>`, `<VALUE>`, `<WAIT>`, `<Waittime=...>`, `<I>`, `<U>`, `<BR>`).
use crate::text::{self, Style};
use crysirror_translation::retrom_text_hook::{RetromTextHook, split_whitespace};

const QUOTE_PAIRS: &[(&str, &str)] = &[
    ("\u{300c}", "\u{300d}"), // 「...」
    ("\u{300e}", "\u{300f}"), // 『...』
    ("\u{ff08}", "\u{ff09}"), // （...）
    ("(", ")"),
    ("\"", "\""),
];

fn dummy_style() -> Style {
    Style {
        vertical_glyphs: false,
        font: "default".into(),
        size: 24,
        color: [255; 4],
        outline: None,
        bold: false,
        italic_font: None,
    }
}

fn peel_outer_quotes(text: &str) -> Option<(&'static str, &str, &'static str)> {
    for &(open, close) in QUOTE_PAIRS {
        let Some(inner) = text.strip_prefix(open).and_then(|s| s.strip_suffix(close)) else {
            continue;
        };
        if inner.is_empty() || inner.contains(close) {
            continue;
        }
        return Some((open, inner, close));
    }
    None
}

fn is_already_translated_n2(hook: &RetromTextHook, text: &str) -> bool {
    if text.is_empty() {
        return false;
    }
    if hook.is_already_translated(text) {
        return true;
    }
    let trimmed = text.trim();
    if let Some((_, inner, _)) = peel_outer_quotes(trimmed)
        && hook.is_already_translated(inner)
    {
        return true;
    }
    false
}

/// Extract a leading N2System XML tag (including `<<voice ...>` typo) at byte 0.
fn take_leading_tag(s: &str) -> Option<(&str, &str, String, bool)> {
    if !s.starts_with('<') {
        return None;
    }
    let body_start = if s.starts_with("<<")
        && s.as_bytes()
            .get(2)
            .is_some_and(|&b| b.is_ascii_alphabetic())
    {
        2
    } else {
        1
    };
    let close_rel = s[body_start..].find('>')?;
    let inner = &s[body_start..body_start + close_rel];
    if inner.is_empty() || inner.contains('\n') || inner.contains('\r') {
        return None;
    }
    let first = inner.as_bytes()[0];
    if !(first == b'/' || first == b'?' || first.is_ascii_alphabetic()) {
        return None;
    }
    let closing = first == b'/';
    let name_part = if closing { &inner[1..] } else { inner };
    let split = name_part.find(char::is_whitespace).unwrap_or(name_part.len());
    let name = name_part[..split].to_ascii_lowercase();
    let end = body_start + close_rel + 1;
    Some((&s[..end], &s[end..], name, closing))
}

fn is_known_n2_tag(name: &str) -> bool {
    matches!(
        name,
        "voice"
            | "font"
            | "span"
            | "ruby"
            | "i"
            | "u"
            | "br"
            | "k"
            | "p"
            | "?"
            | "wait"
            | "value"
            | "pre"
    ) || name.starts_with("waittime=")
}

fn is_control_or_empty_tag(name: &str) -> bool {
    matches!(name, "voice" | "k" | "p" | "?" | "wait" | "br") || name.starts_with("waittime=")
}

fn is_wrapper_tag(name: &str) -> bool {
    matches!(name, "font" | "span" | "i" | "u")
}

/// Strip leading `//...` comments, whitespace, and leading control tags (`<voice>`,
/// `<k>`, `<p>`, `<?>`, `<wait>`, `<br>`) + matching trailing control tags.
fn peel_outer_controls(raw: &str) -> (&str, &str, &str) {
    let mut start = 0usize;
    loop {
        let rest = &raw[start..];
        let ws = rest.len() - rest.trim_start_matches([' ', '\t', '\r', '\n']).len();
        if ws > 0 {
            start += ws;
            continue;
        }
        if rest.starts_with("//") {
            let nl = rest.find('\n').map_or(rest.len(), |n| n + 1);
            start += nl;
            continue;
        }
        if let Some((tag, _, name, closing)) = take_leading_tag(rest)
            && !closing
            && is_control_or_empty_tag(&name)
        {
            start += tag.len();
            continue;
        }
        break;
    }

    let mut end = raw.len();
    loop {
        let slice = &raw[start..end];
        let trimmed = slice.trim_end_matches([' ', '\t', '\r', '\n']);
        if trimmed.len() < slice.len() {
            end = start + trimmed.len();
            continue;
        }
        if slice.ends_with('>')
            && let Some(open_rel) = slice.rfind('<')
        {
            let candidate = &slice[open_rel..];
            if let Some((tag, rem, name, closing)) = take_leading_tag(candidate)
                && rem.is_empty()
                && !closing
                && is_control_or_empty_tag(&name)
            {
                end = start + open_rel;
                let _ = tag;
                continue;
            }
        }
        break;
    }

    (&raw[..start], &raw[start..end], &raw[end..])
}

/// Peel a single balanced outer wrapper tag (`<FONT ...>...</FONT>`,
/// `<SPAN ...>...</SPAN>`, `<I>...</I>`, `<U>...</U>`).
fn peel_balanced_wrapper(core: &str) -> Option<(&str, &str, &str)> {
    let (open_tag, after_open, name, closing) = take_leading_tag(core)?;
    if closing || !is_wrapper_tag(&name) {
        return None;
    }
    let expected_close = format!("</{name}>");
    if after_open.len() < expected_close.len() {
        return None;
    }
    let tail_start = after_open.len() - expected_close.len();
    if !after_open[tail_start..].eq_ignore_ascii_case(&expected_close) {
        return None;
    }
    let inner = &after_open[..tail_start];
    // Ensure the same wrapper tag isn't closed and reopened inside `inner`.
    if inner.to_ascii_lowercase().contains(&expected_close) {
        return None;
    }
    Some((open_tag, inner, &after_open[tail_start..]))
}

/// Replace `<RUBY text=...>base</RUBY>` with `base` for plain-text dictionary lookup.
fn strip_ruby_tags(input: &str) -> (String, bool) {
    if !input.contains('<') {
        return (input.to_owned(), false);
    }
    let mut out = String::with_capacity(input.len());
    let mut pos = 0usize;
    let mut changed = false;
    while pos < input.len() {
        let rest = &input[pos..];
        if let Some((tag, after, name, closing)) = take_leading_tag(rest)
            && !closing
            && name == "ruby"
        {
            if let Some(close_rel) = after.to_ascii_lowercase().find("</ruby>") {
                out.push_str(&after[..close_rel]);
                pos += tag.len() + close_rel + 7;
                changed = true;
                continue;
            }
        }
        let ch = rest.chars().next().unwrap();
        out.push(ch);
        pos += ch.len_utf8();
    }
    (out, changed)
}

/// Strip pure inline styling tags (`<FONT>`, `<SPAN>`, `<I>`, `<U>`, `<RUBY>`,
/// `<BR>`) to get plain text for dictionary fallback. Returns `None` if ANY
/// control or data tag (`<VOICE>`, `<K>`, `<P>`, `<?>`, `<WAIT>`, `<Waittime=...>`,
/// `<VALUE>`, `<PRE>`) is present so plain-text fallback can never drop voice,
/// click-wait, page-break, or variable-interpolation controls.
fn strip_inline_style_tags(input: &str) -> Option<(String, bool)> {
    if !input.contains('<') {
        return Some((input.to_owned(), false));
    }
    let mut out = String::with_capacity(input.len());
    let mut pos = 0usize;
    let mut stripped = false;
    while pos < input.len() {
        let rest = &input[pos..];
        if let Some((tag, _, name, _)) = take_leading_tag(rest)
            && is_known_n2_tag(&name)
        {
            if matches!(name.as_str(), "font" | "span" | "i" | "u" | "ruby" | "br") {
                if name == "br" {
                    out.push('\n');
                }
                pos += tag.len();
                stripped = true;
                continue;
            }
            // Control or data tag (`voice`, `k`, `p`, `?`, `wait`, `waittime=*`,
            // `value`, `pre`): abort plain-text fallback to prevent stripping it.
            return None;
        }
        let ch = rest.chars().next().unwrap();
        out.push(ch);
        pos += ch.len_utf8();
    }
    Some((out, stripped))
}

fn translate_plain_or_quoted(hook: &RetromTextHook, core: &str) -> Option<String> {
    if core.trim().is_empty() || is_already_translated_n2(hook, core) {
        return None;
    }
    if let Some(mapped) = hook.resolve_text(core) {
        return Some(mapped);
    }
    let (no_ruby, had_ruby) = strip_ruby_tags(core);
    if had_ruby && !no_ruby.trim().is_empty() && !is_already_translated_n2(hook, &no_ruby) {
        if let Some(mapped) = hook.resolve_text(&no_ruby) {
            return Some(mapped);
        }
        let (lead, trimmed, trail) = split_whitespace(&no_ruby);
        if let Some((open, inner, close)) = peel_outer_quotes(trimmed)
            && !is_already_translated_n2(hook, inner)
            && let Some(mapped) = hook.resolve_text(inner)
        {
            let wrapped = if mapped.starts_with(open) && mapped.ends_with(close) {
                mapped
            } else {
                format!("{open}{mapped}{close}")
            };
            return Some(format!("{lead}{wrapped}{trail}"));
        }
    }
    let (lead, trimmed, trail) = split_whitespace(core);
    if let Some((open, inner, close)) = peel_outer_quotes(trimmed)
        && !is_already_translated_n2(hook, inner)
        && let Some(mapped) = hook.resolve_text(inner)
    {
        let wrapped = if mapped.starts_with(open) && mapped.ends_with(close) {
            mapped
        } else {
            format!("{open}{mapped}{close}")
        };
        return Some(format!("{lead}{wrapped}{trail}"));
    }
    None
}

/// Split a markup string by inline control tags (`<VOICE>`, `<K>`, `<P>`, `<?>`,
/// `<WAIT>`, `<Waittime=...>`, `<VALUE>`, `<PRE>...</PRE>`) and translate each
/// surrounding text segment while keeping every control tag intact.
fn translate_segmented_controls(hook: &RetromTextHook, input: &str) -> Option<String> {
    if !input.contains('<') {
        return None;
    }
    let mut out = String::with_capacity(input.len());
    let mut seg_start = 0usize;
    let mut pos = 0usize;
    let mut changed = false;
    let mut saw_control = false;
    while pos < input.len() {
        let rest = &input[pos..];
        if let Some((tag, after, name, closing)) = take_leading_tag(rest)
            && !closing
            && (is_control_or_empty_tag(&name) || matches!(name.as_str(), "value" | "pre"))
        {
            saw_control = true;
            let seg = &input[seg_start..pos];
            if !seg.is_empty() {
                if let Some(mapped) = translate_core_markup(hook, seg, 0) {
                    out.push_str(&mapped);
                    changed = true;
                } else {
                    out.push_str(seg);
                }
            }
            if name == "pre"
                && let Some(close_rel) = after.to_ascii_lowercase().find("</pre>")
            {
                let pre_len = tag.len() + close_rel + 6;
                out.push_str(&rest[..pre_len]);
                pos += pre_len;
            } else {
                out.push_str(tag);
                pos += tag.len();
            }
            seg_start = pos;
            continue;
        }
        let ch = rest.chars().next().unwrap();
        pos += ch.len_utf8();
    }
    if !saw_control {
        return None;
    }
    let tail = &input[seg_start..];
    if !tail.is_empty() {
        if let Some(mapped) = translate_core_markup(hook, tail, 0) {
            out.push_str(&mapped);
            changed = true;
        } else {
            out.push_str(tail);
        }
    }
    changed.then_some(out)
}

fn translate_core_markup(hook: &RetromTextHook, core: &str, depth: u8) -> Option<String> {
    if depth > 8 || core.trim().is_empty() || is_already_translated_n2(hook, core) {
        return None;
    }
    if let Some((open_tag, inner, close_tag)) = peel_balanced_wrapper(core)
        && let Some(mapped) = translate_core_markup(hook, inner, depth + 1)
    {
        return Some(format!("{open_tag}{mapped}{close_tag}"));
    }
    if let Some(mapped) = translate_plain_or_quoted(hook, core) {
        return Some(mapped);
    }
    // Handle `【Speaker】` prefix with optional dialogue tail.
    let (lead, trimmed, trail) = split_whitespace(core);
    if let Some(after_open) = trimmed.strip_prefix('\u{3010}')
        && let Some((speaker, rest)) = after_open.split_once('\u{3011}')
        && !speaker.is_empty()
    {
        let mapped_speaker = hook.resolve_speaker(speaker);
        if rest.is_empty() {
            if let Some(sp) = mapped_speaker {
                return Some(format!("{lead}\u{3010}{sp}\u{3011}{trail}"));
            }
        } else {
            let mapped_rest = translate_core_markup(hook, rest, depth + 1);
            if mapped_speaker.is_some() || mapped_rest.is_some() {
                let sp = mapped_speaker.as_deref().unwrap_or(speaker);
                let body = mapped_rest.as_deref().unwrap_or(rest);
                return Some(format!("{lead}\u{3010}{sp}\u{3011}{body}{trail}"));
            }
        }
    }
    // Preserve inline control tags (`<VOICE>`, `<K>`, `<P>`, `<WAIT>`, `<VALUE>`, `<PRE>`).
    if let Some(segmented) = translate_segmented_controls(hook, core) {
        return Some(segmented);
    }
    // Fallback: strip pure styling tags (`<FONT>`, `<SPAN>`, `<I>`, `<U>`, `<RUBY>`,
    // `<BR>`) when the translation dictionary stores tag-stripped plain text.
    // `strip_inline_style_tags` returns `None` if any control/data tag is present.
    if core.contains('<')
        && let Some((plain, true)) = strip_inline_style_tags(core)
        && !plain.trim().is_empty()
        && !is_already_translated_n2(hook, &plain)
        && let Some(mapped) = translate_plain_or_quoted(hook, &plain)
    {
        return Some(mapped);
    }
    None
}

fn validate_markup(candidate: &str) -> bool {
    text::parse(candidate, dummy_style()).is_ok()
}

/// Translates an N2System XML dialogue/text markup string with optional module,
/// block name, chunk index, and 1-based line provenance for `by_id` lookup.
/// Preserves `<VOICE>`, `<FONT>`, `<RUBY>`, `<SPAN>`, `<K>`, `<P>`, `<?>`,
/// `<PRE>`, `<VALUE>`, and `<WAIT>` tags and validates output before returning.
pub(super) fn translate_n2_markup(
    hook: &RetromTextHook,
    raw: &str,
    module: Option<&str>,
    block: Option<&str>,
    chunk_index: Option<usize>,
    line: Option<u32>,
) -> Option<String> {
    if !hook.is_active() || raw.is_empty() {
        return None;
    }
    let (lead_ctrl, core, trail_ctrl) = peel_outer_controls(raw);

    // 1. Provenance-scoped `by_id` lookup (`<module>.nss#<block>:<idx>`,
    //    `nss/<module>.nss#<block>`, `<module>#<block>`, `<module>.nss#<line>`, etc.).
    if let Some(script) = module {
        let mut script_forms: Vec<String> = Vec::with_capacity(3);
        let trimmed_script = script.trim_start_matches('/');
        if !trimmed_script.is_empty() {
            if trimmed_script.ends_with(".nss") || trimmed_script.ends_with(".nsb") {
                script_forms.push(trimmed_script.to_owned());
            } else {
                script_forms.push(format!("nss/{trimmed_script}.nss"));
                script_forms.push(format!("{trimmed_script}.nss"));
                script_forms.push(trimmed_script.to_owned());
            }
        }
        let lookup_id = |id: &str| -> Option<&str> {
            for form in &script_forms {
                if let Some(hit) = hook.resolve_scoped_by_id(form, id) {
                    return Some(hit);
                }
            }
            for form in &script_forms {
                if let Some(hit) = hook.resolve_by_id(&format!("{form}#{id}")) {
                    return Some(hit);
                }
            }
            None
        };
        let mut by_id_hit: Option<&str> = None;
        if let Some(blk) = block {
            if let Some(idx) = chunk_index {
                by_id_hit = lookup_id(&format!("{blk}:{idx}"));
            }
            if by_id_hit.is_none() && chunk_index.unwrap_or(0) == 0 {
                by_id_hit = lookup_id(blk);
            }
        }
        if by_id_hit.is_none()
            && let Some(ln) = line
            && ln > 0
        {
            by_id_hit = lookup_id(&ln.to_string());
        }
        if let Some(mapped) = by_id_hit {
            let mapped_lower = mapped.to_ascii_lowercase();
            let prefix = if lead_ctrl.to_ascii_lowercase().contains("<voice")
                && !mapped_lower.contains("<voice")
            {
                lead_ctrl
            } else {
                ""
            };
            let suffix = if !trail_ctrl.trim().is_empty() && !mapped_lower.contains("<k>") && !mapped_lower.contains("<p>") {
                trail_ctrl
            } else {
                ""
            };
            let combined = format!("{prefix}{mapped}{suffix}");
            if validate_markup(&combined) {
                return Some(combined);
            }
        }
    }

    if core.trim().is_empty() {
        return None;
    }

    // 2. Full markup / peeled-control translation (`speakers` + `by_text`).
    if let Some(translated_core) = translate_core_markup(hook, core, 0) {
        let combined = format!("{lead_ctrl}{translated_core}{trail_ctrl}");
        if validate_markup(&combined) {
            return Some(combined);
        }
    }

    None
}

/// Translates a plain UI string (`Message` dialog title/body, `SetBacklog` text).
pub(super) fn translate_plain_text(hook: &RetromTextHook, raw: &str) -> Option<String> {
    if !hook.is_active() || raw.trim().is_empty() || is_already_translated_n2(hook, raw) {
        return None;
    }
    if let Some(mapped) = translate_plain_or_quoted(hook, raw) {
        return Some(mapped);
    }
    let (lead, trimmed, trail) = split_whitespace(raw);
    if let Some(after_open) = trimmed.strip_prefix('\u{3010}')
        && let Some((speaker, rest)) = after_open.split_once('\u{3011}')
        && !speaker.is_empty()
    {
        let mapped_speaker = hook.resolve_speaker(speaker);
        let mapped_rest = if rest.is_empty() {
            None
        } else {
            translate_plain_text(hook, rest)
        };
        if mapped_speaker.is_some() || mapped_rest.is_some() {
            let sp = mapped_speaker.as_deref().unwrap_or(speaker);
            let body = mapped_rest.as_deref().unwrap_or(rest);
            return Some(format!("{lead}\u{3010}{sp}\u{3011}{body}{trail}"));
        }
    }
    None
}

pub(super) fn translate_speaker(hook: &RetromTextHook, raw: &str) -> Option<String> {
    if !hook.is_active() || raw.trim().is_empty() {
        return None;
    }
    hook.resolve_speaker(raw)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crysirror_translation::retrom_text_hook::{TEXT_HOOK_MAGIC, TEXT_HOOK_VERSION};

    fn make_hook(by_text: &[(&str, &str)]) -> RetromTextHook {
        let mut out = Vec::new();
        out.extend_from_slice(TEXT_HOOK_MAGIC);
        out.extend_from_slice(&TEXT_HOOK_VERSION.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        for section in [&[][..], &[][..], by_text] {
            out.extend_from_slice(&(section.len() as u32).to_le_bytes());
            for &(k, v) in section {
                out.extend_from_slice(&(k.len() as u32).to_le_bytes());
                out.extend_from_slice(k.as_bytes());
                out.extend_from_slice(&(v.len() as u32).to_le_bytes());
                out.extend_from_slice(v.as_bytes());
            }
        }
        RetromTextHook::parse(&out).expect("parse test RTXTTHK1")
    }

    #[test]
    fn fallback_never_strips_inline_control_tags() {
        let hook = make_hook(&[("前半後半", "拼接后的中文翻译")]);
        for with_control in [
            "前半<WAIT time=200>後半",
            "前半<Waittime=100>後半",
            "前半<VOICE name=a src=v01>後半",
            "前半<K>後半",
            "前半<P>後半",
            "前半<?>後半",
        ] {
            assert_eq!(
                translate_n2_markup(&hook, with_control, None, None, None, None),
                None,
                "control tag must never be stripped in plain-text fallback: {with_control}"
            );
        }
        // Pure styling tags (<FONT>/<RUBY>/<SPAN>) still fall back cleanly while preserving <FONT>.
        let styled = "<FONT size=24><RUBY text=x>前半</RUBY><SPAN>後半</SPAN></FONT>";
        assert_eq!(
            translate_n2_markup(&hook, styled, None, None, None, None).as_deref(),
            Some("<FONT size=24>拼接后的中文翻译</FONT>")
        );
    }
}

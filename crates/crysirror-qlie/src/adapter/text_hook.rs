// SPDX-License-Identifier: MPL-2.0
//! QLIE-specific Retrom `RTXTTHK1` text-hook interception, QLIE markup
//! preservation, choice/speaker/backlog/save-metadata translation, and
//! `fontPriority` policy.
use super::*;
use crysirror_translation::retrom_text_hook::{RetromTextHook, split_whitespace};

const QUOTE_PAIRS: &[(&str, &str)] = &[
    ("\u{300c}", "\u{300d}"), // 「...」
    ("\u{300e}", "\u{300f}"), // 『...』
    ("\u{ff08}", "\u{ff09}"), // （...）
    ("(", ")"),
    ("\"", "\""),
];

fn is_known_qlie_tag_name(name: &str) -> bool {
    matches!(
        name,
        "f" | "rf"
            | "s"
            | "sp"
            | "c"
            | "rc"
            | "pi"
            | "pip"
            | "rs"
            | "rp"
            | "rpi"
            | "n"
            | "np"
            | "nn"
            | "nnp"
            | "p"
            | "pp"
            | "i"
            | "ip"
            | "st"
            | "lim"
            | "cc"
            | "w"
            | "spd"
            | "b"
            | "pc"
            | "pr"
            | "rb"
    )
}

/// Returns `true` for QLIE tags that only alter styling, cursor position, wait
/// timing, or line breaks (i.e. tags that do not emit literal text payloads).
fn is_outer_formatting_tag_name(name: &str) -> bool {
    is_known_qlie_tag_name(name) && !matches!(name, "pc" | "pr" | "rb" | "cc")
}

fn tag_name_lower(body: &str) -> String {
    body.split(',')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

/// Peels leading and trailing QLIE formatting tags (such as `[f,0]`, `[s,24,24]`,
/// `[c,$FFFFFFFF]`, `[pi,0,8]`, `[n]`, `[w,200]`) while leaving content tags
/// (`[pc,...]`, `[pr,...]`, `[rb,...]`, `[cc,...]`) inside the returned core.
pub(super) fn split_outer_qlie_tags(input: &str) -> (&str, &str, &str) {
    let mut start = 0usize;
    let bytes = input.as_bytes();
    while start < bytes.len() && bytes[start] == b'[' {
        let Some(rel_close) = input[start + 1..].find(']') else {
            break;
        };
        let body = &input[start + 1..start + 1 + rel_close];
        if !is_outer_formatting_tag_name(&tag_name_lower(body)) {
            break;
        }
        start += rel_close + 2;
    }

    let mut end = input.len();
    while end > start && bytes[end - 1] == b']' {
        let Some(open_pos) = input[start..end - 1].rfind('[') else {
            break;
        };
        let abs_open = start + open_pos;
        let body = &input[abs_open + 1..end - 1];
        if body.contains('[') || !is_outer_formatting_tag_name(&tag_name_lower(body)) {
            break;
        }
        end = abs_open;
    }

    (&input[..start], &input[start..end], &input[end..])
}

/// Peels one balanced outer quote pair (`「...」`, `『...』`, `（...）`, `(...)`,
/// `"..."`) ONLY when the closer does not appear earlier inside the inner text.
fn peel_outer_quotes(text: &str) -> Option<(&'static str, &str, &'static str)> {
    for &(open, close) in QUOTE_PAIRS {
        let Some(inner) = text.strip_prefix(open).and_then(|s| s.strip_suffix(close)) else {
            continue;
        };
        if inner.is_empty() {
            continue;
        }
        if open == close {
            if inner.contains(close) {
                continue;
            }
        } else if inner.contains(close) {
            continue;
        }
        return Some((open, inner, close));
    }
    None
}

fn is_already_translated_qlie(hook: &RetromTextHook, text: &str) -> bool {
    if text.is_empty() {
        return false;
    }
    if hook.is_already_translated(text) {
        return true;
    }
    if text.contains("[n]") && hook.is_already_translated(&text.replace("[n]", "\n")) {
        return true;
    }
    let trimmed = text.trim();
    if let Some(inner) = trimmed
        .strip_prefix('\u{3010}')
        .and_then(|rest| rest.strip_suffix('\u{3011}'))
        && !inner.is_empty()
        && !inner.contains('\u{3011}')
        && hook.is_already_translated(inner)
    {
        return true;
    }
    if let Some((_, inner, _)) = peel_outer_quotes(trimmed) {
        if hook.is_already_translated(inner) {
            return true;
        }
        if inner.contains("[n]") && hook.is_already_translated(&inner.replace("[n]", "\n")) {
            return true;
        }
    }
    false
}

/// Replaces `[rb,base,reading]` tags with `base` so plain-text dictionaries can
/// match ruby-annotated Japanese lines cleanly.
fn strip_ruby_tags(input: &str) -> (String, bool) {
    if !input.contains('[') {
        return (input.to_owned(), false);
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    let mut had_ruby = false;
    while let Some((prefix, after_open)) = rest.split_once('[') {
        let Some((body, after_tag)) = after_open.split_once(']') else {
            break;
        };
        out.push_str(prefix);
        if tag_name_lower(body) == "rb"
            && let Ok(args) = crate::program::arguments(body)
            && args.len() >= 2
        {
            out.push_str(&args[1]);
            had_ruby = true;
        } else {
            out.push('[');
            out.push_str(body);
            out.push(']');
        }
        rest = after_tag;
    }
    out.push_str(rest);
    (out, had_ruby)
}

/// Strips all known inline QLIE tags to plain text (`[rb,base,_]` -> `base`,
/// `[pc,text]`/`[pr,text]` -> `text`, `[n]` -> `\n`), leaving unknown bracketed
/// text verbatim.
fn strip_inline_qlie_tags(input: &str) -> (String, bool) {
    if !input.contains('[') {
        return (input.to_owned(), false);
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    let mut stripped = false;
    while let Some((prefix, after_open)) = rest.split_once('[') {
        let Some((body, after_tag)) = after_open.split_once(']') else {
            break;
        };
        out.push_str(prefix);
        let name = tag_name_lower(body);
        if !is_known_qlie_tag_name(&name) {
            out.push('[');
            out.push_str(body);
            out.push(']');
            rest = after_tag;
            continue;
        }
        stripped = true;
        match name.as_str() {
            "rb" | "pc" | "pr" => {
                if let Ok(args) = crate::program::arguments(body)
                    && let Some(base) = args.get(1)
                {
                    out.push_str(base);
                }
            }
            "n" | "np" | "nn" | "nnp" => out.push('\n'),
            "cc" => {
                if let Ok(args) = crate::program::arguments(body)
                    && let Some(code) = args.get(1).and_then(|v| crate::expression::parse_integer(v))
                    && let Some(ch) = char::from_u32(code as u32)
                {
                    out.push(ch);
                }
            }
            _ => {}
        }
        rest = after_tag;
    }
    out.push_str(rest);
    (out, stripped)
}

/// Converts line breaks in a translation into QLIE `[n]` markup tokens.
fn newlines_to_qlie_breaks(text: &str) -> String {
    if !text.contains('\n') && !text.contains('\r') {
        return text.to_owned();
    }
    text.replace("\r\n", "[n]")
        .replace('\n', "[n]")
        .replace('\r', "")
}

/// Sanitizes a translated string destined for an inline QLIE tag argument such
/// as `[pc,<arg>]` or `[pr,<arg>]` so tag delimiters cannot corrupt parsing.
fn sanitize_qlie_tag_arg(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            ',' => out.push('\u{ff0c}'),
            '[' => out.push('\u{ff3b}'),
            ']' => out.push('\u{ff3d}'),
            '\r' => {}
            '\n' => out.push(' '),
            other => out.push(other),
        }
    }
    out
}

/// Replaces ASCII commas outside `[...]` QLIE tags with fullwidth `，` so QLIE
/// comma-delimited statements (`\sub,...` and `^select,...`) never split a
/// translated string into extra arguments.
fn replace_commas_outside_tags(text: &str) -> String {
    if !text.contains(',') {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len() + 8);
    let mut in_tag = false;
    for ch in text.chars() {
        match ch {
            '[' => {
                in_tag = true;
                out.push(ch);
            }
            ']' => {
                in_tag = false;
                out.push(ch);
            }
            ',' if !in_tag => out.push('\u{ff0c}'),
            other => out.push(other),
        }
    }
    out
}

/// Replaces ASCII double quotes outside `[...]` QLIE tags with balanced curly
/// quotes so unquoted `\sub` / `^select` arguments cannot trip the parser.
fn replace_quotes_outside_tags(text: &str) -> String {
    if !text.contains('"') {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len() + 8);
    let mut in_tag = false;
    let mut open = true;
    for ch in text.chars() {
        match ch {
            '[' => {
                in_tag = true;
                out.push(ch);
            }
            ']' => {
                in_tag = false;
                out.push(ch);
            }
            '"' if !in_tag => {
                out.push(if open { '\u{201c}' } else { '\u{201d}' });
                open = !open;
            }
            other => out.push(other),
        }
    }
    out
}

/// Ensures a translated scenario text line can be safely preprocessed by
/// `rewrite_line` + `m.inject`:
/// - Converts `\r\n` / `\n` to `[n]` so `m.inject` never splits one line into
///   multiple instructions.
/// - Prevents leading characters (`\`, `/`, `@`, ASCII space/tab) that suppress
///   `rep`'s `et` prefix in `replacement.rs`.
/// - When `escape_sub_delimiters` is true (e.g. `et` is `\sub,...` rather than
///   `\subp,...`), converts ASCII `,` and `"` outside `[...]` tags so argument
///   splitting and expression parsing stay intact.
fn sanitize_scenario_text_line(text: &str, escape_sub_delimiters: bool) -> String {
    let mut out = newlines_to_qlie_breaks(text);
    if escape_sub_delimiters {
        out = replace_commas_outside_tags(&out);
        out = replace_quotes_outside_tags(&out);
    }
    if let Some(first) = out.chars().next() {
        let replacement = match first {
            '\\' => Some('\u{ff3c}'),
            '/' => Some('\u{ff0f}'),
            '@' => Some('\u{ff20}'),
            ' ' | '\t' => Some('\u{3000}'),
            _ => None,
        };
        if let Some(fullwidth) = replacement {
            let mut fixed = String::with_capacity(out.len() + 4);
            fixed.push(fullwidth);
            fixed.push_str(&out[first.len_utf8()..]);
            out = fixed;
        }
    }
    out
}

/// Splits a raw speaker field of the form `VoiceAlias＠DisplayName` (or
/// `VoiceAlias@DisplayName`) into `(voice_alias, delimiter, display_name)`.
fn split_voice_display_speaker(speaker: &str) -> Option<(&str, &str, &str)> {
    if let Some((voice, disp)) = speaker.split_once('\u{ff20}')
        && !voice.is_empty()
        && !disp.is_empty()
    {
        return Some((voice, "\u{ff20}", disp));
    }
    if let Some((voice, disp)) = speaker.split_once('@')
        && !voice.is_empty()
        && !disp.is_empty()
    {
        return Some((voice, "@", disp));
    }
    None
}

fn strip_speaker_brackets(s: &str) -> &str {
    let t = s.trim();
    t.strip_prefix('\u{3010}')
        .and_then(|rest| rest.strip_suffix('\u{3011}'))
        .unwrap_or(t)
}

/// Translates a speaker field (e.g. from `log` col 0 or inside `【...】`),
/// preserving any `VoiceAlias＠` prefix so voice lookup/replay stays intact.
pub(super) fn translate_speaker_field(hook: &RetromTextHook, raw: &str) -> Option<String> {
    if !hook.is_active() || raw.is_empty() || is_already_translated_qlie(hook, raw) {
        return None;
    }
    let (leading, trimmed, trailing) = split_whitespace(raw);
    if trimmed.is_empty() {
        return None;
    }
    if let Some((voice, delim, disp)) = split_voice_display_speaker(trimmed) {
        // QLIE `Misc_NameDivide` treats `Voice＠none` as a hidden-nameplate
        // sentinel for voiced monologues; never overwrite `none`.
        if disp.eq_ignore_ascii_case("none") || is_already_translated_qlie(hook, disp) {
            return None;
        }
        // Only translate the display portion (or an exact `by_text` entry for
        // the full `Voice＠Display` token), never falling back to `voice` which
        // would spoil mystery display aliases such as `【羽衣野　真穂＠対戦相手の少女】`
        // or `【アリス＠？？？】`.
        if let Some(mapped) = hook.resolve_speaker(disp) {
            return Some(format!("{leading}{voice}{delim}{mapped}{trailing}"));
        }
        if let Some(full) = hook
            .lookup_by_text(trimmed)
            .or_else(|| hook.lookup_by_text(&format!("\u{3010}{trimmed}\u{3011}")))
        {
            let full_inner = strip_speaker_brackets(&full);
            if full_inner.contains('\u{ff20}') || full_inner.contains('@') {
                return Some(format!("{leading}{full_inner}{trailing}"));
            }
            return Some(format!("{leading}{voice}{delim}{full_inner}{trailing}"));
        }
        if let Some(bracketed) = hook.lookup_by_text(&format!("\u{3010}{disp}\u{3011}")) {
            let mapped = strip_speaker_brackets(&bracketed);
            return Some(format!("{leading}{voice}{delim}{mapped}{trailing}"));
        }
        return None;
    }
    if let Some(mapped) = hook.resolve_speaker(raw) {
        return Some(mapped);
    }
    // Flat-kv MTool packs may only populate `by_text["【Speaker】"]`.
    if !trimmed.starts_with('\u{3010}')
        && let Some(bracketed) = hook.lookup_by_text(&format!("\u{3010}{trimmed}\u{3011}"))
    {
        let mapped = strip_speaker_brackets(&bracketed);
        return Some(format!("{leading}{mapped}{trailing}"));
    }
    None
}

fn translate_core_plain_or_quoted(hook: &RetromTextHook, core: &str) -> Option<String> {
    if core.trim().is_empty() || is_already_translated_qlie(hook, core) {
        return None;
    }
    if let Some(mapped) = hook.resolve_text(core) {
        return Some(mapped);
    }
    if core.contains("[n]") {
        let with_nl = core.replace("[n]", "\n");
        if !is_already_translated_qlie(hook, &with_nl)
            && let Some(mapped) = hook.resolve_text(&with_nl)
        {
            return Some(newlines_to_qlie_breaks(&mapped));
        }
    }
    let (no_ruby, had_ruby) = strip_ruby_tags(core);
    if had_ruby && !no_ruby.trim().is_empty() && !is_already_translated_qlie(hook, &no_ruby) {
        if let Some(mapped) = hook.resolve_text(&no_ruby) {
            return Some(mapped);
        }
        if no_ruby.contains("[n]") {
            let with_nl = no_ruby.replace("[n]", "\n");
            if let Some(mapped) = hook.resolve_text(&with_nl) {
                return Some(newlines_to_qlie_breaks(&mapped));
            }
        }
        let (lead, trimmed, trail) = split_whitespace(&no_ruby);
        if let Some((open, inner, close)) = peel_outer_quotes(trimmed)
            && !is_already_translated_qlie(hook, inner)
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
        && !is_already_translated_qlie(hook, inner)
    {
        let matched = hook.resolve_text(inner).or_else(|| {
            if inner.contains("[n]") {
                hook.resolve_text(&inner.replace("[n]", "\n"))
                    .map(|m| newlines_to_qlie_breaks(&m))
            } else {
                None
            }
        });
        if let Some(mapped) = matched {
            let wrapped = if mapped.starts_with(open) && mapped.ends_with(close) {
                mapped
            } else {
                format!("{open}{mapped}{close}")
            };
            return Some(format!("{lead}{wrapped}{trail}"));
        }
    }
    None
}

/// Translates `[pc,TEXT[,PCT]]` and `[pr,TEXT]` aligned-text tags inside a QLIE
/// markup string while preserving all other tags and text.
fn translate_aligned_tags(hook: &RetromTextHook, input: &str) -> Option<String> {
    if !input.contains('[') {
        return None;
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    let mut changed = false;
    while let Some((prefix, after_open)) = rest.split_once('[') {
        let Some((body, after_tag)) = after_open.split_once(']') else {
            break;
        };
        if !prefix.is_empty() {
            if let Some(mapped_prefix) = translate_qlie_core(hook, prefix) {
                out.push_str(&newlines_to_qlie_breaks(&mapped_prefix));
                changed = true;
            } else {
                out.push_str(prefix);
            }
        }
        let name = tag_name_lower(body);
        if matches!(name.as_str(), "pc" | "pr")
            && let Ok(args) = crate::program::arguments(body)
            && let Some(inner) = args.get(1)
            && let Some(mapped_inner) = translate_qlie_core(hook, inner)
        {
            changed = true;
            let safe = sanitize_qlie_tag_arg(&mapped_inner);
            out.push('[');
            out.push_str(args[0].trim());
            out.push(',');
            out.push_str(&safe);
            for extra in args.iter().skip(2) {
                out.push(',');
                out.push_str(extra);
            }
            out.push(']');
        } else {
            out.push('[');
            out.push_str(body);
            out.push(']');
        }
        rest = after_tag;
    }
    if !rest.is_empty() {
        if let Some(mapped_rest) = translate_qlie_core(hook, rest) {
            out.push_str(&newlines_to_qlie_breaks(&mapped_rest));
            changed = true;
        } else {
            out.push_str(rest);
        }
    }
    changed.then_some(out)
}

fn translate_qlie_core(hook: &RetromTextHook, core: &str) -> Option<String> {
    if core.trim().is_empty() || is_already_translated_qlie(hook, core) {
        return None;
    }
    if let Some(mapped) = translate_core_plain_or_quoted(hook, core) {
        return Some(mapped);
    }

    // Handle `【Speaker】` / `【Voice＠Display】` (with optional trailing dialogue).
    let (lead, trimmed, trail) = split_whitespace(core);
    if let Some(after_open) = trimmed.strip_prefix('\u{3010}')
        && let Some((speaker, rest)) = after_open.split_once('\u{3011}')
        && !speaker.is_empty()
    {
        let translated_speaker = translate_speaker_field(hook, speaker);
        if rest.is_empty() {
            if let Some(sp) = translated_speaker {
                return Some(format!("{lead}\u{3010}{sp}\u{3011}{trail}"));
            }
        } else {
            let translated_rest = translate_qlie_markup(hook, rest);
            if translated_speaker.is_some() || translated_rest.is_some() {
                let sp = translated_speaker.as_deref().unwrap_or(speaker);
                let body = translated_rest.as_deref().unwrap_or(rest);
                return Some(format!("{lead}\u{3010}{sp}\u{3011}{body}{trail}"));
            }
        }
    }

    // Handle `[n]`-separated multi-line segments cleanly, preserving per-line
    // formatting tags (e.g. `[i,60]ルート名[n]シーン名[n]テキスト`).
    if core.contains("[n]") {
        let mut changed = false;
        let mut segments = Vec::new();
        for seg in core.split("[n]") {
            if let Some(mapped) = translate_qlie_markup(hook, seg) {
                changed = true;
                segments.push(mapped);
            } else {
                segments.push(seg.to_owned());
            }
        }
        if changed {
            return Some(segments.join("[n]"));
        }
    }

    // Fallback when inline QLIE tags (e.g. `[w,200]`, `[c,...]`, `[f,...]`)
    // appear inside a dialogue line and the translation dictionary stores the
    // tag-stripped plain text.
    if core.contains('[') {
        let (plain, stripped) = strip_inline_qlie_tags(core);
        if stripped && !plain.trim().is_empty() && !is_already_translated_qlie(hook, &plain) {
            if let Some(mapped) = translate_core_plain_or_quoted(hook, &plain) {
                return Some(newlines_to_qlie_breaks(&mapped));
            }
        }
    }

    None
}

/// Translates a QLIE display string (`msg`/`btn`/`sbtn` `\o`/`\t`, `log` body,
/// save slot metadata) while preserving QLIE formatting/control tags.
pub(super) fn translate_qlie_markup(hook: &RetromTextHook, raw: &str) -> Option<String> {
    if !hook.is_active() || raw.is_empty() {
        return None;
    }
    let (lead_tags, core, trail_tags) = split_outer_qlie_tags(raw);
    if core.trim().is_empty() {
        return None;
    }

    // Check for inline aligned-text tags (`[pc,...]` / `[pr,...]`).
    let has_aligned_tag = {
        let bytes = core.as_bytes();
        bytes.windows(4).any(|w| {
            w[0] == b'['
                && (w[1] | 0x20) == b'p'
                && ((w[2] | 0x20) == b'c' || (w[2] | 0x20) == b'r')
                && w[3] == b','
        })
    };
    if has_aligned_tag {
        if let Some(translated_core) = translate_aligned_tags(hook, core) {
            return Some(format!("{lead_tags}{translated_core}{trail_tags}"));
        }
    }

    translate_qlie_core(hook, core).map(|translated| {
        format!(
            "{lead_tags}{}{trail_tags}",
            newlines_to_qlie_breaks(&translated)
        )
    })
}

/// Translates a plain UI string (native modal dialogs `dlgs` and window titles
/// `sys \tc`) where `\n` is a literal newline rather than QLIE `[n]`.
pub(super) fn translate_plain_ui_text(hook: &RetromTextHook, raw: &str) -> Option<String> {
    if !hook.is_active() || raw.trim().is_empty() || is_already_translated_qlie(hook, raw) {
        return None;
    }
    if let Some(mapped) = hook.resolve_text(raw) {
        return Some(mapped);
    }
    let (lead, trimmed, trail) = split_whitespace(raw);
    if let Some((open, inner, close)) = peel_outer_quotes(trimmed)
        && !is_already_translated_qlie(hook, inner)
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

fn is_non_choice_select_arg(raw: &str) -> bool {
    let trimmed = raw.trim().trim_matches('"');
    if trimmed.is_empty() {
        return true;
    }
    if crate::expression::parse_integer(trimmed).is_some() {
        return true;
    }
    if trimmed.starts_with('@') || trimmed.starts_with('$') || trimmed.starts_with('\\') {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    lower.starts_with("file:")
        || lower.ends_with(".s")
        || lower.ends_with(".png")
        || lower.ends_with(".b")
        || lower.ends_with(".ogg")
        || lower.ends_with(".wav")
}

/// Splits comma-delimited `^select` arguments while respecting both quoted
/// strings (`"..."`) and QLIE markup tags (`[...]`).
fn split_select_args(rest: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut in_quotes = false;
    let mut in_tag = false;
    for (idx, ch) in rest.char_indices() {
        match ch {
            '"' if !in_tag => in_quotes = !in_quotes,
            '[' if !in_quotes => in_tag = true,
            ']' if !in_quotes => in_tag = false,
            ',' if !in_quotes && !in_tag => {
                parts.push(&rest[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    parts.push(&rest[start..]);
    parts
}

/// Translates choice labels inside a `^select,...` scenario macro line while
/// preserving numeric/timing arguments, quoting style, and argument count.
fn translate_select_macro(
    hook: &RetromTextHook,
    script: &str,
    line_no: usize,
    op_prefix: &str,
    args: &[&str],
) -> Option<String> {
    if args.is_empty() {
        return None;
    }
    let candidate_indices: Vec<usize> = args
        .iter()
        .enumerate()
        .filter(|(_, arg)| !is_non_choice_select_arg(arg))
        .map(|(i, _)| i)
        .collect();
    if candidate_indices.is_empty() {
        return None;
    }
    let single_choice = candidate_indices.len() == 1;
    let mut new_args: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
    let mut changed = false;

    for (choice_idx, &arg_idx) in candidate_indices.iter().enumerate() {
        let raw_arg = args[arg_idx];
        let trimmed = raw_arg.trim();
        let was_quoted =
            trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"');
        let inner = if was_quoted {
            &trimmed[1..trimmed.len() - 1]
        } else {
            raw_arg
        };
        if inner.trim().is_empty() || is_already_translated_qlie(hook, inner) {
            continue;
        }
        let id_choice = format!("{line_no}:{choice_idx}");
        let id_arg = format!("{line_no}:{arg_idx}");
        let id_line = line_no.to_string();

        let mapped = hook
            .resolve_scoped_by_id(script, &id_choice)
            .map(str::to_owned)
            .or_else(|| {
                (arg_idx != choice_idx)
                    .then(|| hook.resolve_scoped_by_id(script, &id_arg).map(str::to_owned))
                    .flatten()
            })
            .or_else(|| {
                single_choice
                    .then(|| hook.resolve_scoped_by_id(script, &id_line).map(str::to_owned))
                    .flatten()
            })
            .or_else(|| translate_qlie_markup(hook, inner));

        if let Some(translated) = mapped {
            changed = true;
            let safe = replace_quotes_outside_tags(&replace_commas_outside_tags(
                &newlines_to_qlie_breaks(&translated),
            ));
            new_args[arg_idx] = if was_quoted {
                format!("\"{safe}\"")
            } else {
                safe
            };
        }
    }

    changed.then(|| format!("{op_prefix},{}", new_args.join(",")))
}

/// Splits a raw line on ASCII `,` outside `[...]` QLIE tags.
fn split_csv_outside_tags(line: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut in_tag = false;
    for (idx, ch) in line.char_indices() {
        match ch {
            '[' => in_tag = true,
            ']' => in_tag = false,
            ',' if !in_tag => {
                parts.push(&line[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    parts.push(&line[start..]);
    parts
}

fn looks_like_voice_id_or_empty(s: &str) -> bool {
    let t = s.trim();
    t.is_empty()
        || t.eq_ignore_ascii_case("none")
        || t.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'/' | b'\\')
        })
}

fn looks_like_inline_speaker_prefix(prefix: &str) -> bool {
    let trimmed = prefix.trim();
    if trimmed.is_empty() || trimmed.chars().count() > 32 {
        return false;
    }
    !trimmed.chars().any(|c| {
        matches!(
            c,
            '[' | ']'
                | ','
                | '、'
                | '。'
                | '！'
                | '？'
                | '!'
                | '?'
                | '「'
                | '」'
                | '『'
                | '』'
                | '【'
                | '】'
                | '\\'
                | '/'
        )
    })
}

fn looks_like_resource_or_control_line(trimmed: &str) -> bool {
    if trimmed.is_empty() {
        return true;
    }
    if trimmed.starts_with(['^', '\\', '@', '/', ';', '%', '\u{ff05}']) {
        return true;
    }
    if trimmed.is_ascii() {
        let lower = trimmed.to_ascii_lowercase();
        if [
            ".png", ".bmp", ".jpg", ".jpeg", ".ogg", ".wav", ".ogv", ".b", ".s", ".txt", ".dat",
        ]
        .iter()
        .any(|ext| lower.ends_with(ext))
        {
            return true;
        }
    }
    false
}

/// Translates a preprocessed QLIE scenario line inside `expand_line` using
/// canonical `(script, line)` provenance (`by_id`) followed by `speakers` and
/// `by_text` lookup, without corrupting QLIE control commands, voice tags, or
/// replacement-rule delimiters.
pub(super) fn translate_scenario_instruction(
    hook: &RetromTextHook,
    script: &str,
    ins: &Instruction,
    escape_sub_delimiters: bool,
) -> Option<String> {
    if !hook.is_active() {
        return None;
    }
    if ins.op == "blank" {
        return None;
    }
    if ins.op.eq_ignore_ascii_case("^select") {
        let arg_refs: Vec<&str> = ins.args.iter().map(String::as_str).collect();
        return translate_select_macro(hook, script, ins.line, &ins.op, &arg_refs);
    }
    if ins.op != "text" {
        // Never rewrite non-select `^...` macros (`^bg`, `^iload`, `^cadd`, `^mload`, etc.).
        return None;
    }

    let raw = ins.args.first().map(String::as_str).unwrap_or("");
    let (_, trimmed, _) = split_whitespace(raw);
    if trimmed.len() > 8
        && trimmed.as_bytes()[..7].eq_ignore_ascii_case(b"^select")
        && trimmed.as_bytes()[7] == b','
    {
        let args = split_select_args(&trimmed[8..]);
        return translate_select_macro(hook, script, ins.line, &trimmed[..7], &args);
    }
    if looks_like_resource_or_control_line(trimmed) || is_already_translated_qlie(hook, raw) {
        return None;
    }

    let line_id = ins.line.to_string();

    // 1. Standalone speaker bracket line: `【Speaker】` or `【VoiceAlias＠DisplayName】`.
    if let Some(inner) = trimmed
        .strip_prefix('\u{3010}')
        .and_then(|s| s.strip_suffix('\u{3011}'))
        && !inner.is_empty()
        && !inner.contains('\u{3011}')
    {
        if let Some((voice, delim, disp)) = split_voice_display_speaker(inner) {
            // Preserve QLIE's `【Voice＠none】` hidden-nameplate sentinel on voiced monologues.
            if disp.eq_ignore_ascii_case("none") {
                return None;
            }
            let mapped = hook
                .resolve_scoped_by_id(script, &line_id)
                .map(|m| strip_speaker_brackets(m).to_owned())
                .or_else(|| {
                    (!is_already_translated_qlie(hook, disp))
                        .then(|| {
                            hook.resolve_speaker(disp)
                                .or_else(|| {
                                    hook.lookup_by_text(trimmed)
                                        .map(|m| strip_speaker_brackets(&m).to_owned())
                                })
                                .or_else(|| {
                                    hook.lookup_by_text(inner)
                                        .map(|m| strip_speaker_brackets(&m).to_owned())
                                })
                                .or_else(|| {
                                    hook.lookup_by_text(&format!("\u{3010}{disp}\u{3011}"))
                                        .map(|m| strip_speaker_brackets(&m).to_owned())
                                })
                        })
                        .flatten()
                })?;
            let formatted = if mapped.contains('\u{ff20}') || mapped.contains('@') {
                format!("\u{3010}{mapped}\u{3011}")
            } else {
                format!("\u{3010}{voice}{delim}{mapped}\u{3011}")
            };
            return Some(sanitize_scenario_text_line(&formatted, escape_sub_delimiters));
        }
        let mapped = hook
            .resolve_scoped_by_id(script, &line_id)
            .map(|m| strip_speaker_brackets(m).to_owned())
            .or_else(|| {
                (!is_already_translated_qlie(hook, inner))
                    .then(|| {
                        hook.resolve_speaker(inner).or_else(|| {
                            hook.lookup_by_text(trimmed)
                                .map(|m| strip_speaker_brackets(&m).to_owned())
                        })
                    })
                    .flatten()
            })?;
        let formatted = format!("\u{3010}{mapped}\u{3011}");
        return Some(sanitize_scenario_text_line(&formatted, escape_sub_delimiters));
    }

    // 2. Scoped `by_id` match on `(canonical_script, 1-based line)` for exact disambiguation.
    if let Some(mapped) = hook.resolve_scoped_by_id(script, &line_id) {
        return Some(sanitize_scenario_text_line(mapped, escape_sub_delimiters));
    }

    // 3. QLIE-markup-aware `by_text` / `speakers` lookup on the whole line.
    if let Some(mapped) = translate_qlie_markup(hook, raw) {
        return Some(sanitize_scenario_text_line(&mapped, escape_sub_delimiters));
    }

    // 4. Inline `Speaker「Dialogue」` / `Speaker『Dialogue』` / `Speaker（Dialogue）`
    //    (ImoScripter `FormatCharaCode` convention).
    for &(open, close) in &[
        ("\u{300c}", "\u{300d}"),
        ("\u{300e}", "\u{300f}"),
        ("\u{ff08}", "\u{ff09}"),
    ] {
        if let Some((prefix, after_open)) = trimmed.split_once(open)
            && !prefix.is_empty()
            && trimmed.ends_with(close)
            && looks_like_inline_speaker_prefix(prefix)
        {
            let body_with_quotes = &trimmed[prefix.len()..];
            let sp_mapped = translate_speaker_field(hook, prefix);
            let body_mapped = translate_qlie_markup(hook, body_with_quotes);
            let _ = after_open;
            if sp_mapped.is_some() || body_mapped.is_some() {
                let sp = sp_mapped.as_deref().unwrap_or(prefix);
                let body = body_mapped.as_deref().unwrap_or(body_with_quotes);
                return Some(sanitize_scenario_text_line(
                    &format!("{sp}{body}"),
                    escape_sub_delimiters,
                ));
            }
        }
    }

    // 5. `Imo_FormatModeSingle` CSV line (`voice,speaker,dialogue` or `speaker,dialogue`).
    if raw.contains(',') {
        let parts = split_csv_outside_tags(raw);
        if parts.len() == 3 && looks_like_voice_id_or_empty(parts[0]) {
            let sp_mapped = translate_speaker_field(hook, parts[1]);
            let body_mapped = translate_qlie_markup(hook, parts[2]);
            if sp_mapped.is_some() || body_mapped.is_some() {
                let sp = sp_mapped
                    .as_deref()
                    .map(replace_commas_outside_tags)
                    .unwrap_or_else(|| parts[1].to_owned());
                let body = body_mapped
                    .as_deref()
                    .map(|s| replace_commas_outside_tags(&newlines_to_qlie_breaks(s)))
                    .unwrap_or_else(|| parts[2].to_owned());
                return Some(format!("{},{},{}", parts[0], sp, body));
            }
        } else if parts.len() == 2 {
            let sp_mapped = translate_speaker_field(hook, parts[0]);
            let body_mapped = translate_qlie_markup(hook, parts[1]);
            if sp_mapped.is_some() || (parts[0].trim().is_empty() && body_mapped.is_some()) {
                let sp = sp_mapped
                    .as_deref()
                    .map(replace_commas_outside_tags)
                    .unwrap_or_else(|| parts[0].to_owned());
                let body = body_mapped
                    .as_deref()
                    .map(|s| replace_commas_outside_tags(&newlines_to_qlie_breaks(s)))
                    .unwrap_or_else(|| parts[1].to_owned());
                return Some(format!("{sp},{body}"));
            }
        }
    }

    None
}

impl QlieVm {
    #[inline]
    pub(super) fn text_hook_font_priority(&self) -> bool {
        self.text_hook.as_ref().is_some_and(|h| h.font_priority())
    }

    pub(super) fn translate_display_markup(&mut self, text: &str) -> String {
        let Some(hook) = self.text_hook.as_ref() else {
            return text.to_owned();
        };
        if let Some(mapped) = translate_qlie_markup(hook, text) {
            self.text_hook_hits = self.text_hook_hits.saturating_add(1);
            mapped
        } else {
            text.to_owned()
        }
    }

    pub(super) fn translate_plain_text(&mut self, text: &str) -> String {
        let Some(hook) = self.text_hook.as_ref() else {
            return text.to_owned();
        };
        if let Some(mapped) = translate_plain_ui_text(hook, text) {
            self.text_hook_hits = self.text_hook_hits.saturating_add(1);
            mapped
        } else {
            text.to_owned()
        }
    }

    pub(super) fn translate_log_speaker(&mut self, speaker: &str) -> String {
        let Some(hook) = self.text_hook.as_ref() else {
            return speaker.to_owned();
        };
        if let Some(mapped) = translate_speaker_field(hook, speaker) {
            self.text_hook_hits = self.text_hook_hits.saturating_add(1);
            mapped
        } else {
            speaker.to_owned()
        }
    }

    pub(super) fn translate_scenario_line_hook(
        &mut self,
        script: &str,
        ins: &Instruction,
        escape_sub_delimiters: bool,
    ) -> Option<String> {
        let hook = self.text_hook.as_ref()?;
        let mapped = translate_scenario_instruction(hook, script, ins, escape_sub_delimiters)?;
        self.text_hook_hits = self.text_hook_hits.saturating_add(1);
        Some(mapped)
    }

    /// Resolves a voice character alias against `voicedata.txt` / `voicedata.dat`
    /// while falling back to original speaker names if the active text hook
    /// translated the speaker name passed to `cfg \?cv*`.
    pub(super) fn find_voice_actor_index(
        &self,
        aliases: &BTreeMap<usize, Vec<String>>,
        raw_name: &str,
    ) -> Option<usize> {
        let lower = raw_name.to_lowercase();
        // 1. Exact alias match (excluding wildcard `*`).
        if let Some((index, _)) = aliases
            .iter()
            .find(|(_, v)| v.iter().any(|s| s == &lower && s != "*"))
        {
            return Some(*index);
        }
        // 2. Reverse-lookup original speaker names when text hook translated `raw_name`.
        if let Some(hook) = self.text_hook.as_ref() {
            let candidate = split_voice_display_speaker(raw_name)
                .map(|(voice, _, _)| voice)
                .unwrap_or(raw_name);
            let candidate_lower = candidate.to_lowercase();
            if candidate_lower != lower
                && let Some((index, _)) = aliases
                    .iter()
                    .find(|(_, v)| v.iter().any(|s| s == &candidate_lower && s != "*"))
            {
                return Some(*index);
            }
            for original in hook.original_speakers_for(raw_name) {
                let orig_lower = original.to_lowercase();
                if let Some((index, _)) = aliases
                    .iter()
                    .find(|(_, v)| v.iter().any(|s| s == &orig_lower && s != "*"))
                {
                    return Some(*index);
                }
            }
        }
        // 3. Native wildcard `*` fallback.
        aliases
            .iter()
            .find(|(_, v)| v.iter().any(|s| s == "*"))
            .map(|(i, _)| *i)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::program::Program;
    use crysirror_core::{
        Error, Result as CoreResult,
        path::VfsPath,
        service::{FileSystem, FontLibrary, FontMetrics, HostServices},
        state::{ClientId, Command},
    };
    use crysirror_translation::retrom_text_hook::{
        TEXT_HOOK_FLAG_FONT_PRIORITY, TEXT_HOOK_MAGIC, TEXT_HOOK_VERSION,
    };

    fn build_hook(
        flags: u32,
        speakers: &[(&str, &str)],
        by_id: &[(&str, &str)],
        by_text: &[(&str, &str)],
    ) -> Arc<RetromTextHook> {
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
        Arc::new(RetromTextHook::parse(&out).expect("valid test RTXTTHK1"))
    }

    #[test]
    fn preserves_qlie_tags_alignment_ruby_quotes_and_prevents_double_translation() {
        let hook = build_hook(
            TEXT_HOOK_FLAG_FONT_PRIORITY,
            &[("アリス", "爱丽丝")],
            &[],
            &[
                ("ゲームを終了しますか？", "确定要退出游戏吗？"),
                ("おはよう", "早上好"),
                ("彼は学校へ向かった。", "他去了学校。"),
                ("ウインドウプレビュー", "窗口预览"),
                ("フレームデザインを選択してください", "请选择边框样式"),
                ("重要なお知らせ", "重要通知"),
                ("一行目\n二行目", "第一行\n第二行"),
            ],
        );

        // Centered dialog tag `[pc,...]` preserves surrounding tags and updates inner text.
        assert_eq!(
            translate_qlie_markup(
                &hook,
                "[f,7][s,24,24][c,$FFFFFFFF][pc,ゲームを終了しますか？]"
            )
            .as_deref(),
            Some("[f,7][s,24,24][c,$FFFFFFFF][pc,确定要退出游戏吗？]")
        );

        // Outer quotes preserved when dictionary matches inner text.
        assert_eq!(
            translate_qlie_markup(&hook, "[f,0][c,$FFFFFFFF]「おはよう」[n]").as_deref(),
            Some("[f,0][c,$FFFFFFFF]「早上好」[n]")
        );
        // Double translation is blocked after quote wrapping.
        assert_eq!(
            translate_qlie_markup(&hook, "[f,0][c,$FFFFFFFF]「早上好」[n]"),
            None
        );

        // Ruby-stripped fallback preserves leading style tags.
        assert_eq!(
            translate_qlie_markup(&hook, "[f,2][c,$FFFFFFFF]彼は[rb,学校,がっこう]へ向かった。")
                .as_deref(),
            Some("[f,2][c,$FFFFFFFF]他去了学校。")
        );

        // Backlog speaker formatting preserves spaces, tags, and trailing `[n]`.
        assert_eq!(
            translate_qlie_markup(&hook, "[f,1][c,$FFffffff]  【アリス】[n]").as_deref(),
            Some("[f,1][c,$FFffffff]  【爱丽丝】[n]")
        );
        assert_eq!(
            translate_qlie_markup(&hook, "[f,1][c,$FFffffff]  【爱丽丝】[n]"),
            None
        );

        // `[n]`-joined multi-line whole match and per-segment match.
        assert_eq!(
            translate_qlie_markup(&hook, "[f,0]一行目[n]二行目").as_deref(),
            Some("[f,0]第一行[n]第二行")
        );
        assert_eq!(
            translate_qlie_markup(&hook, "[f,0]第一行[n]第二行"),
            None
        );
        assert_eq!(
            translate_qlie_markup(
                &hook,
                "[f,0][pi,0,4]ウインドウプレビュー[n]フレームデザインを選択してください"
            )
            .as_deref(),
            Some("[f,0][pi,0,4]窗口预览[n]请选择边框样式")
        );

        // Inline wait/style tag fallback matches plain text while keeping outer tags.
        assert_eq!(
            translate_qlie_markup(&hook, "[f,0][w,200]重要な[c,$FFFF0000]お知らせ[c]").as_deref(),
            Some("[f,0][w,200]重要通知[c]")
        );

        // Pure formatting tags produce zero hits and stay untouched.
        assert_eq!(
            translate_qlie_markup(
                &hook,
                "[f,0][s,24,24][c,$FFFFFFFF][pi,0,0][rs,10,10][rpi,0,0][rp,0,-8]"
            ),
            None
        );
    }

    #[test]
    fn scenario_line_disambiguates_by_id_translates_select_and_protects_control_lines() {
        let hook = build_hook(
            TEXT_HOOK_FLAG_FONT_PRIORITY,
            &[
                ("アリス", "爱丽丝"),
                ("枚方初音", "枚方初音（译）"),
                ("対戦相手の少女", "对手少女"),
            ],
            &[
                ("scenario/01.s#3", "「第一次沉默」"),
                ("scenario/01.s\05", "「第二次沉默」"),
                ("scenario/01.s#7:0", "去食堂，顺便买面包"),
                ("scenario/01.s#7:1", "留在教室"),
            ],
            &[
                ("「……」", "「默认沉默」"),
                ("店の仕事を優先する", "优先店里的工作"),
                ("ほのかの看病をしにいく", "去照顾穗乃香"),
                ("【舞原　友紘】", "【舞原 友纮】"),
            ],
        );

        let src = concat!(
            "@@Main\n",
            "【アリス】\n",                 // line 2
            "「……」\n",                    // line 3 -> by_id #3
            "％voice_001％\n",              // line 4 -> voice tag untouched
            "「……」\n",                    // line 5 -> by_id #5
            "^iload,BG1,bg_room.png\n",     // line 6 -> non-select macro untouched
            "^select,食堂へ行く,教室に残る\n", // line 7 -> by_id #7:0 / #7:1
            "^select,0,,ほのかの看病をしにいく,店の仕事を優先する\n", // line 8 -> timeout arg preserved
            "【アリス＠none】\n",            // line 9 -> voiced monologue sentinel untouched
            "【アリス＠？？？】\n",          // line 10 -> mystery alias must not be spoiled
            "【アリス＠対戦相手の少女】\n",   // line 11 -> display alias translated, voice preserved
            "【舞原　友紘】\n",              // line 12 -> flat-kv by_text["【Speaker】"] matched
            "「……」\n",                    // line 13 -> by_text fallback
        );
        let program = Program::parse_text("scenario/01.s", src).unwrap();

        let translated: Vec<Option<String>> = program
            .code
            .iter()
            .map(|ins| translate_scenario_instruction(&hook, "scenario/01.s", ins, true))
            .collect();

        assert_eq!(translated[0].as_deref(), Some("【爱丽丝】"));
        assert_eq!(translated[1].as_deref(), Some("「第一次沉默」"));
        assert_eq!(translated[2], None, "voice tag must never be translated");
        assert_eq!(translated[3].as_deref(), Some("「第二次沉默」"));
        assert_eq!(translated[4], None, "^iload macro must never be translated");
        assert_eq!(
            translated[5].as_deref(),
            Some("^select,去食堂，顺便买面包,留在教室")
        );
        assert_eq!(
            translated[6].as_deref(),
            Some("^select,0,,去照顾穗乃香,优先店里的工作")
        );
        assert_eq!(
            translated[7], None,
            "【Voice＠none】 hidden-nameplate sentinel must never be overwritten"
        );
        assert_eq!(
            translated[8], None,
            "untranslated mystery alias must not be spoiled by voice speaker fallback"
        );
        assert_eq!(
            translated[9].as_deref(),
            Some("【アリス＠对手少女】")
        );
        assert_eq!(
            translated[10].as_deref(),
            Some("【舞原 友纮】")
        );
        assert_eq!(translated[11].as_deref(), Some("「默认沉默」"));

        // Speaker field (backlog / inline) enforces the exact same sentinel, non-spoiler, and flat-kv rules.
        assert_eq!(translate_speaker_field(&hook, "枚方初音＠none"), None);
        assert_eq!(translate_speaker_field(&hook, "アリス＠？？？"), None);
        assert_eq!(
            translate_speaker_field(&hook, "アリス＠対戦相手の少女").as_deref(),
            Some("アリス＠对手少女")
        );
        assert_eq!(
            translate_speaker_field(&hook, "舞原　友紘").as_deref(),
            Some("舞原 友纮")
        );
    }

    struct MockFonts;
    impl FontLibrary for MockFonts {
        fn begin(
            &self,
            _: crysirror_core::service::FontLoadSpec,
        ) -> CoreResult<crysirror_core::service::FontJob> {
            Err(Error::Unsupported("test"))
        }
        fn status(
            &self,
            _: crysirror_core::service::FontJob,
        ) -> CoreResult<crysirror_core::service::FontLoadState> {
            Err(Error::Unsupported("test"))
        }
        fn resolve(&self, name: &str) -> CoreResult<Option<crysirror_core::service::FontInfo>> {
            let alias = match name {
                "default" => "default",
                "Rounded Mgen+ 1c regular" | "rounded-mgenplus-1c-regular" => {
                    "rounded-mgenplus-1c-regular"
                }
                _ => return Ok(None),
            };
            Ok(Some(crysirror_core::service::FontInfo {
                handle: crysirror_core::service::FontHandle {
                    owner: ClientId(1),
                    id: 1,
                },
                logical_alias: alias.into(),
                alias: alias.into(),
                digest: String::new(),
                revision: 1,
                families: vec![alias.into()],
                collection_faces: 1,
                face_index: 0,
                byte_len: 0,
            }))
        }
        fn is_loaded(&self, _: &str) -> CoreResult<bool> {
            Ok(true)
        }
        fn release_job(&self, _: crysirror_core::service::FontJob) -> CoreResult<()> {
            Ok(())
        }
        fn release_font(&self, _: crysirror_core::service::FontHandle) -> CoreResult<()> {
            Ok(())
        }
        fn resolve_alias(&self, name: &str) -> CoreResult<Option<String>> {
            Ok(match name {
                "default" => Some("default".into()),
                "Rounded Mgen+ 1c regular" | "rounded-mgenplus-1c-regular" => {
                    Some("rounded-mgenplus-1c-regular".into())
                }
                _ => None,
            })
        }
        fn aliases(&self) -> CoreResult<Vec<String>> {
            Ok(vec!["default".into(), "rounded-mgenplus-1c-regular".into()])
        }
    }

    #[derive(Default)]
    struct TestHost {
        batches: Vec<serde_json::Value>,
    }
    impl FileSystem for TestHost {
        fn read(&mut self, _: ClientId, _: &VfsPath) -> CoreResult<Vec<u8>> {
            Err(Error::NotFound)
        }
        fn write_atomic(&mut self, _: ClientId, _: &VfsPath, _: &[u8]) -> CoreResult<()> {
            Ok(())
        }
    }
    impl HostServices for TestHost {
        fn now_ms(&self) -> u64 {
            0
        }
        fn submit(&mut self, _: ClientId, _: &[Command]) -> CoreResult<()> {
            Ok(())
        }
        fn submit_engine(&mut self, _: ClientId, _: u32, data: &[u8]) -> CoreResult<()> {
            self.batches.push(serde_json::from_slice(data).unwrap());
            Ok(())
        }
        fn font_library(&mut self, _: ClientId) -> CoreResult<Arc<dyn FontLibrary>> {
            Ok(Arc::new(MockFonts))
        }
        fn font_metrics(&self, _: &str, _: f32, _: char) -> CoreResult<FontMetrics> {
            Ok(FontMetrics {
                ascent: 18.,
                descent: 6.,
                advance: 24.,
            })
        }
    }

    #[test]
    fn voice_actor_lookup_backlog_save_metadata_and_font_priority_work_end_to_end() {
        let hook = build_hook(
            TEXT_HOOK_FLAG_FONT_PRIORITY,
            &[("アリス", "爱丽丝")],
            &[],
            &[
                ("おはよう。", "早上好。"),
                ("プロローグ", "序章"),
                ("終了しますか？", "要退出吗？"),
                ("はい", "是"),
                ("ゲームタイトル", "游戏标题"),
            ],
        );
        let src = concat!(
            "@@top\n",
            "\t\\fn,0,\"Rounded Mgen+ 1c regular\"\n",
            "\t\\?cv,\"爱丽丝\"\n",
            "\t\\o,\"[f,0]おはよう。\"\n",
            "\t\\a,\"アリス\",\"おはよう。\",\"voice_01.ogg\",\"jump_01\"\n",
            "\t\\n2,0,\"プロローグ\"\n",
            "\t\\d1,\"終了しますか？\",\"確認\",\"はい\"\n",
            "\t\\tc,\"ゲームタイトル\"\n",
        );
        let program = Arc::new(Program::parse_text("startup.s", src).unwrap());
        let mut machine = Machine::new(
            BTreeMap::from([("startup.s".into(), program.clone())]),
            "startup.s",
        )
        .unwrap();
        for (name, kind) in [
            ("cfg", "cfg"),
            ("msg0", "msg"),
            ("log", "log"),
            ("sys", "sys"),
            ("dlgs", "dlgs"),
        ] {
            machine.object_types.insert(name.into(), kind.into());
        }
        let mut vm = QlieVm::new(
            ClientId(1),
            Config {
                script: "startup.s".into(),
                canvas: [1280, 720],
                assets: BTreeMap::new(),
                parameters: Vec::new(),
                executable: None,
                loose_overrides: Vec::new(),
                pc_system_data_path: None,
            },
        )
        .unwrap()
        .with_text_hook(Some(hook));
        vm.text.insert(
            "system/voice/voicedata.txt".into(),
            "act[0]=アリス\nact[31]=*\n".into(),
        );
        let mut host = TestHost::default();

        // 1. cfg \fn with fontPriority prioritizes "default" over JP font.
        machine.scope = "cfg".into();
        vm.selection = vec!["cfg".into()];
        assert!(vm.object_method(&mut host, &mut machine, &program.code[0]).unwrap());
        assert_eq!(
            vm.objects["cfg"].properties.get("font_alias/0"),
            Some(&vec![Value::Text("default".into())])
        );

        // 2. cfg \?cv reverse-maps translated speaker "爱丽丝" -> act[0] (not wildcard 31!).
        assert!(vm.object_method(&mut host, &mut machine, &program.code[1]).unwrap());
        assert_eq!(machine.value("ResultInt[0]").unwrap(), Value::Int(0));

        // 3. msg \o translates text and uses "default" font for glyphs.
        machine.scope = "msg0".into();
        vm.selection = vec!["msg0".into()];
        assert!(vm.object_method(&mut host, &mut machine, &program.code[2]).unwrap());
        let msg = vm.objects["msg0"].message.as_ref().unwrap();
        assert_eq!(msg.text, "[f,0]早上好。");
        assert!(
            msg.glyphs_iter_fonts().all(|f| f == Some("default")),
            "fontPriority must render every glyph using default SC font"
        );

        // 4. log \a translates speaker + body while keeping voice & ext columns intact.
        machine.scope = "log".into();
        vm.selection = vec!["log".into()];
        assert!(vm.object_method(&mut host, &mut machine, &program.code[3]).unwrap());
        let stored: Vec<Value> = serde_json::from_str(&vm.objects["log"].lines[0]).unwrap();
        assert_eq!(stored[0].text(), "爱丽丝");
        assert_eq!(stored[1].text(), "早上好。");
        assert_eq!(stored[2].text(), "voice_01.ogg");
        assert_eq!(stored[3].text(), "jump_01");

        // 5. sys \n2 translates save slot metadata preview string.
        machine.scope = "sys".into();
        vm.selection = vec!["sys".into()];
        assert!(vm.object_method(&mut host, &mut machine, &program.code[4]).unwrap());
        assert_eq!(
            vm.objects["sys"].properties.get("meta/0"),
            Some(&vec![Value::Text("序章".into())])
        );

        // 6. dlgs \d1 translates choice dialog prompt and button captions.
        machine.scope = "dlgs".into();
        vm.selection = vec!["dlgs".into()];
        assert!(!vm.object_method(&mut host, &mut machine, &program.code[5]).unwrap());
        let dialog_ui = host.batches.last().unwrap();
        let ui_json = dialog_ui.to_string();
        assert!(ui_json.contains("要退出吗？"), "missing translated prompt: {ui_json}");
        assert!(ui_json.contains("\"是\""), "missing translated button: {ui_json}");

        // 7. sys \tc translates window title.
        machine.scope = "sys".into();
        vm.selection = vec!["sys".into()];
        assert!(vm.object_method(&mut host, &mut machine, &program.code[6]).unwrap());
        assert_eq!(vm.global_strings.get("tc").map(String::as_str), Some("游戏标题"));

        // 8. Diagnostics reflect loaded hook, fontPriority, and hits.
        let diag: serde_json::Value = serde_json::from_slice(&vm.diagnostics()).unwrap();
        assert_eq!(diag["text_hook_loaded"], true);
        assert_eq!(diag["text_hook_font_priority"], true);
        assert!(diag["text_hook_hits"].as_u64().unwrap() >= 5);
    }

    #[test]
    fn without_text_hook_default_font_and_text_behavior_is_unchanged() {
        let program = Arc::new(
            Program::parse_text(
                "startup.s",
                "@@top\n\t\\fn,0,\"Rounded Mgen+ 1c regular\"\n\t\\o,\"[f,0]おはよう。\"\n",
            )
            .unwrap(),
        );
        let mut machine = Machine::new(
            BTreeMap::from([("startup.s".into(), program.clone())]),
            "startup.s",
        )
        .unwrap();
        machine.object_types.insert("cfg".into(), "cfg".into());
        machine.object_types.insert("msg0".into(), "msg".into());
        let mut vm = QlieVm::new(
            ClientId(1),
            Config {
                script: "startup.s".into(),
                canvas: [1280, 720],
                assets: BTreeMap::new(),
                parameters: Vec::new(),
                executable: None,
                loose_overrides: Vec::new(),
                pc_system_data_path: None,
            },
        )
        .unwrap();
        let mut host = TestHost::default();

        machine.scope = "cfg".into();
        vm.selection = vec!["cfg".into()];
        assert!(vm.object_method(&mut host, &mut machine, &program.code[0]).unwrap());
        assert_eq!(
            vm.objects["cfg"].properties.get("font_alias/0"),
            Some(&vec![Value::Text("rounded-mgenplus-1c-regular".into())])
        );

        machine.scope = "msg0".into();
        vm.selection = vec!["msg0".into()];
        assert!(vm.object_method(&mut host, &mut machine, &program.code[1]).unwrap());
        let msg = vm.objects["msg0"].message.as_ref().unwrap();
        assert_eq!(msg.text, "[f,0]おはよう。");
        assert!(msg
            .glyphs_iter_fonts()
            .all(|f| f == Some("rounded-mgenplus-1c-regular")));
    }

    #[test]
    fn expand_line_injects_sanitized_translations_and_legacy_log_and_sys_n_work() {
        let hook = build_hook(
            TEXT_HOOK_FLAG_FONT_PRIORITY,
            &[("アリス", "爱丽丝")],
            &[
                ("scenario/ch1.s#5", "Wait, \"Alice\"!\nNext line"),
                ("scenario/ch1.s#6:0", "Go left, now"),
                ("scenario/ch1.s#6:1", "Stay right"),
            ],
            &[("おはよう", "早上好"), ("第一章", "第1章")],
        );
        let src = concat!(
            "@@top\n",                                                 // line 1
            "\t\\et,\"\\sub,@@!text,self,\"\n",                        // line 2
            "\t\\a,\"^select\",\"\\sub,@@!select,self\"\n",            // line 3
            "【アリス】\n",                                             // line 4
            "「待って、アリス！」\n",                                    // line 5 -> by_id with comma, quotes, newline
            "^select,左へ行く,右に残る\n",                               // line 6 -> by_id choices
            "@@!text\n",                                               // line 7
            "\t\\gvar,str,got_text\n",
            "\t\\cal,got_text=ParamStr[0]\n",
            "\t\\ret\n",
            "@@!select\n",
            "\t\\gvar,str,opt0,opt1\n",
            "\t\\cal,opt0=ParamStr[0]\n",
            "\t\\cal,opt1=ParamStr[1]\n",
            "\t\\ret\n",
        );
        let program = Arc::new(Program::parse_text("scenario/ch1.s", src).unwrap());
        let mut machine = Machine::new(
            BTreeMap::from([("scenario/ch1.s".into(), program.clone())]),
            "scenario/ch1.s",
        )
        .unwrap();
        machine.object_types.insert("rep".into(), "rep".into());
        machine.object_types.insert("log".into(), "log".into());
        machine.object_types.insert("sys".into(), "sys".into());
        machine.frame.selection = vec!["rep".into()];
        machine.scope = "rep".into();
        let mut vm = QlieVm::new(
            ClientId(1),
            Config {
                script: "scenario/ch1.s".into(),
                canvas: [1280, 720],
                assets: BTreeMap::new(),
                parameters: Vec::new(),
                executable: None,
                loose_overrides: Vec::new(),
                pc_system_data_path: None,
            },
        )
        .unwrap()
        .with_text_hook(Some(hook));
        let mut host = TestHost::default();

        // Register rep \et and \a rules.
        assert!(vm.object_method(&mut host, &mut machine, &program.code[0]).unwrap());
        assert!(vm.object_method(&mut host, &mut machine, &program.code[1]).unwrap());

        let run_handler = |machine: &mut Machine| {
            let injected = machine.current().unwrap().unwrap();
            let args = injected.args.clone();
            assert_eq!(injected.op, "sub");
            assert!(machine.control(&injected).unwrap());
            loop {
                let step = machine.current().unwrap().unwrap();
                let op = step.op.clone();
                assert!(machine.control(&step).unwrap());
                if op == "ret" {
                    while machine.current().unwrap().is_none() && machine.return_call().unwrap() {}
                    break;
                }
            }
            args
        };

        // Line 4 (`【アリス】`) expands cleanly to `【爱丽丝】`.
        assert!(vm.expand_line(&mut machine, &program.code[2]).unwrap());
        let args_speaker = run_handler(&mut machine);
        assert_eq!(args_speaker[2], "【爱丽丝】");
        assert_eq!(machine.value("got_text").unwrap().text(), "【爱丽丝】");

        // Line 5 (`by_id` containing `,`, `"`, `\n`) stays a single `\sub` argument with `[n]`!
        assert!(vm.expand_line(&mut machine, &program.code[3]).unwrap());
        let args_line = run_handler(&mut machine);
        assert_eq!(args_line.len(), 3);
        assert_eq!(
            machine.value("got_text").unwrap().text(),
            "Wait， \u{201c}Alice\u{201d}![n]Next line"
        );

        // Line 6 (`^select` with comma in choice 0) stays 2 choice args!
        assert!(vm.expand_line(&mut machine, &program.code[4]).unwrap());
        let args_select = run_handler(&mut machine);
        assert_eq!(
            args_select,
            vec!["@@!select", "self", "Go left， now", "Stay right"]
        );
        assert_eq!(machine.value("opt0").unwrap().text(), "Go left， now");
        assert_eq!(machine.value("opt1").unwrap().text(), "Stay right");

        // Legacy `log \o` + `sys \n` translate speaker, body, and save preview while preserving voice column.
        let aux = Arc::new(
            Program::parse_text(
                "aux.s",
                "@@top\n\t\\o,\"アリス\",\"おはよう\",\"voice_01.ogg\",0,0\n\t\\?o,0\n\t\\n,\"[f,0]第一章\",\"[f,0]おはよう\"\n",
            )
            .unwrap(),
        );
        let mut aux_m =
            Machine::new(BTreeMap::from([("aux.s".into(), aux.clone())]), "aux.s").unwrap();
        aux_m.object_types.insert("log".into(), "log".into());
        aux_m.object_types.insert("sys".into(), "sys".into());

        aux_m.scope = "log".into();
        vm.selection = vec!["log".into()];
        assert!(vm.object_method(&mut host, &mut aux_m, &aux.code[0]).unwrap());
        assert!(vm.object_method(&mut host, &mut aux_m, &aux.code[1]).unwrap());
        assert_eq!(aux_m.value("ResultStr[0]").unwrap().text(), "爱丽丝");
        assert_eq!(aux_m.value("ResultStr[1]").unwrap().text(), "早上好");
        assert_eq!(aux_m.value("ResultStr[2]").unwrap().text(), "voice_01.ogg");

        aux_m.scope = "sys".into();
        vm.selection = vec!["sys".into()];
        assert!(vm.object_method(&mut host, &mut aux_m, &aux.code[2]).unwrap());
        assert_eq!(
            vm.objects["sys"].properties.get("meta/0"),
            Some(&vec![Value::Text("第1章".into())])
        );
        assert_eq!(
            vm.objects["sys"].properties.get("meta/1"),
            Some(&vec![Value::Text("早上好".into())])
        );
    }
}

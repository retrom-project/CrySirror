// SPDX-License-Identifier: MPL-2.0
// N2 markup policy follows NitroSharp Syntax/Markup/MarkupParser.cs e3869842
// and legacy Text/Dialogue.cs 36701328 (MIT). Font measurement, group placement,
// retained glyph coverage and reveal timing are shared CrySirror services.
use anyhow::{Result, bail, ensure};
use crysirror_core::service::TextMeasurement;
use crysirror_text::grid::{
    CellCursor, CellGlyph, CellGroup, CellLayoutOptions, layout_cell_groups,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value as Json, json};
use std::collections::BTreeMap;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Style {
    #[serde(default)]
    pub vertical_glyphs: bool,
    pub font: String,
    pub size: u16,
    pub color: [u8; 4],
    pub outline: Option<[u8; 4]>,
    pub bold: bool,
    pub italic_font: Option<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Part {
    Text(String, Style),
    Ruby(String, String, Style),
    Halt,
    NoBreak,
    Wait(u64),
    Voice {
        character: String,
        source: String,
        stop: bool,
    },
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Page {
    #[serde(default)]
    pub vertical_glyphs: bool,
    #[serde(default)]
    pub auto_width: bool,
    #[serde(default)]
    pub style: Option<Style>,
    pub parts: Vec<Part>,
    pub bounds: [u32; 2],
    pub spacing: [i32; 2],
    pub margin: [i32; 2],
    pub shown: usize,
    pub disable_animation: bool,
    pub line_read: bool,
    pub thread: Option<u32>,
    pub order: i32,
    pub revision: u64,
}

pub fn color(text: &str) -> Result<[u8; 4]> {
    let trimmed = text.trim();
    let hex = trimmed
        .strip_prefix('#')
        .or_else(|| trimmed.strip_prefix("0x"))
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed);
    if !hex.is_empty() && hex.len() <= 8 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        if let Ok(rgb) = u32::from_str_radix(hex, 16) {
            return Ok([(rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8, 255]);
        }
    }
    Ok(match trimmed.to_ascii_lowercase().as_str() {
        "black" => [0, 0, 0, 255],
        "white" | "whited" => [255; 4],
        "gray" | "grey" => [128, 128, 128, 255],
        "red" => [255, 0, 0, 255],
        "green" => [0, 128, 0, 255],
        "blue" => [0, 0, 255, 255],
        "yellow" => [255, 255, 0, 255],
        "cyan" | "aqua" => [0, 255, 255, 255],
        "magenta" | "fuchsia" => [255, 0, 255, 255],
        "orange" => [255, 165, 0, 255],
        "purple" => [128, 0, 128, 255],
        "pink" => [255, 192, 203, 255],
        _ => bail!("N2System markup color {text}"),
    })
}

pub fn parse(markup: &str, style: Style) -> Result<Vec<Part>> {
    parse_with_lookup(markup, style, &|_| None)
}

pub fn parse_with_lookup(
    markup: &str,
    style: Style,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Result<Vec<Part>> {
    ensure!(markup.len() <= 1024 * 1024, "N2System markup byte capacity");
    let mut parser = Parser {
        text: markup,
        at: 0,
        count: 0,
        lookup,
    };
    parser.content(None, style, 0)
}

struct Parser<'a> {
    text: &'a str,
    at: usize,
    count: usize,
    lookup: &'a dyn Fn(&str) -> Option<String>,
}

fn looks_like_markup_tag(rest: &str) -> Option<(usize, usize)> {
    // Collapse accidental double `<<voice ...>` into `<voice ...>`.
    let (prefix_skip, body_start) = if rest.starts_with("<<")
        && rest
            .as_bytes()
            .get(2)
            .is_some_and(|&b| b.is_ascii_alphabetic())
    {
        (1usize, 2usize)
    } else {
        (0usize, 1usize)
    };
    let tail_rel = rest[body_start..].find('>')?;
    let inner = &rest[body_start..body_start + tail_rel];
    if inner.is_empty() || inner.contains('\n') || inner.contains('\r') {
        return None;
    }
    let first = inner.as_bytes()[0];
    if first == b'/' || first == b'?' || first.is_ascii_alphabetic() {
        Some((prefix_skip, body_start + tail_rel))
    } else {
        None
    }
}

impl Parser<'_> {
    fn content(&mut self, end: Option<&str>, mut style: Style, depth: u32) -> Result<Vec<Part>> {
        ensure!(depth <= 64, "N2System markup nesting capacity");
        let mut parts = Vec::new();
        while self.at < self.text.len() {
            self.count += 1;
            ensure!(self.count <= 65536, "N2System markup element capacity");
            let rest = &self.text[self.at..];
            if !rest.starts_with('<') {
                let mut text = String::new();
                while self.at < self.text.len() && !self.text[self.at..].starts_with('<') {
                    let rest = &self.text[self.at..];
                    if rest.starts_with("//") {
                        self.at += rest.find('\n').map_or(rest.len(), |n| n + 1);
                        continue;
                    }
                    let c = rest.chars().next().unwrap();
                    self.at += c.len_utf8();
                    if matches!(c, '&' | '\\') && self.text[self.at..].starts_with(['.', ',']) {
                        let c = self.text[self.at..].chars().next().unwrap();
                        self.at += c.len_utf8();
                        text.push(normalize_display_char(c));
                    } else {
                        text.push(normalize_display_char(c));
                    }
                }
                if !text.is_empty() {
                    parts.push(Part::Text(text, style.clone()));
                }
                continue;
            }
            let Some((prefix_skip, close_at)) = looks_like_markup_tag(rest) else {
                // Literal `<` inside emoticons such as `(>﹏<)` or stray angle brackets.
                self.at += 1;
                if let Some(Part::Text(prev, prev_style)) = parts.last_mut()
                    && prev_style.font == style.font
                    && prev_style.size == style.size
                    && prev_style.color == style.color
                    && prev_style.outline == style.outline
                    && prev_style.bold == style.bold
                {
                    prev.push('<');
                } else {
                    parts.push(Part::Text("<".into(), style.clone()));
                }
                continue;
            };
            let mut tag = &rest[1 + prefix_skip..close_at];
            self.at += close_at + 1;
            let closing = tag.starts_with('/');
            if closing {
                tag = &tag[1..];
            }
            let split = tag.find(char::is_whitespace).unwrap_or(tag.len());
            let name = tag[..split].to_ascii_lowercase();
            if closing {
                if end == Some(name.as_str()) {
                    return Ok(parts);
                }
                // Tolerate stray or crossed closing tags (e.g. orphan `</RUBY>`
                // or `</FONT>` split across a blank-line page break).
                continue;
            }
            // Handle fused `<Waittime=1000>` (missing space between `wait` and `time=`).
            if let Some(ms_str) = name.strip_prefix("waittime=") {
                let ms = ms_str.trim_matches('"').parse::<u64>().unwrap_or(0);
                parts.push(Part::Wait(ms));
                continue;
            }
            let attributes = attributes(&tag[split..])?;
            let old = style.clone();
            match name.as_str() {
                "font" => {
                    if let Some(size) = attributes.get("size") {
                        if let Ok(parsed) = size.parse::<u16>()
                            && (1..=512).contains(&parsed)
                        {
                            style.size = parsed;
                        }
                    }
                    if let Some(value) = attributes.get("incolor") {
                        if let Ok(c) = color(value) {
                            style.color = c;
                        }
                    }
                    if let Some(value) = attributes.get("outcolor") {
                        if let Ok(c) = color(value) {
                            style.outline = Some(c);
                        }
                    }
                    parts.extend(self.content(Some("font"), style.clone(), depth + 1)?);
                }
                "span" => {
                    // Reference markup uses `value`; some scripts write `SPAN size=0`.
                    // Size 0 leaves the inherited size untouched.
                    if let Some(raw_size) = attributes.get("value").or_else(|| attributes.get("size"))
                        && let Ok(size) = raw_size.parse::<u16>()
                        && size != 0
                        && (1..=512).contains(&size)
                    {
                        style.size = size;
                    }
                    parts.extend(self.content(Some("span"), style.clone(), depth + 1)?);
                }
                "ruby" => {
                    let reading: String = attributes
                        .get("text")
                        .cloned()
                        .unwrap_or_default()
                        .chars()
                        .map(normalize_display_char)
                        .collect();
                    let children = self.content(Some("ruby"), style.clone(), depth + 1)?;
                    let mut base = String::new();
                    let mut trailing_controls = Vec::new();
                    for child in children {
                        match child {
                            Part::Text(text, _) => base.push_str(&text),
                            other => trailing_controls.push(other),
                        }
                    }
                    if !base.is_empty() || !reading.is_empty() {
                        parts.push(Part::Ruby(base, reading, style.clone()));
                    }
                    parts.extend(trailing_controls);
                }
                "i" => {
                    if let Some(font) = &style.italic_font {
                        style.font = font.clone();
                    }
                    parts.extend(self.content(Some("i"), style.clone(), depth + 1)?);
                }
                "u" => parts.extend(self.content(Some("u"), style.clone(), depth + 1)?),
                "br" => parts.push(Part::Text("\n".into(), style.clone())),
                "k" | "p" => parts.push(Part::Halt),
                "?" => parts.push(Part::NoBreak),
                "wait" => {
                    let ms = attributes
                        .get("time")
                        .and_then(|s| s.parse::<u64>().ok())
                        .unwrap_or(0);
                    parts.push(Part::Wait(ms));
                }
                "value" => {
                    if let Some(var_name) = attributes.get("name")
                        && let Some(resolved) = (self.lookup)(var_name)
                        && !resolved.is_empty()
                    {
                        let normalized: String =
                            resolved.chars().map(normalize_display_char).collect();
                        parts.push(Part::Text(normalized, style.clone()));
                    }
                }
                "voice" => {
                    let character = attributes
                        .get("name")
                        .or_else(|| attributes.get("names"))
                        .cloned()
                        .unwrap_or_default();
                    let source = attributes.get("src").cloned().unwrap_or_default();
                    let stop = attributes.get("mode").is_some_and(|m| m.eq_ignore_ascii_case("off"));
                    if !character.is_empty() || !source.is_empty() || stop {
                        parts.push(Part::Voice {
                            character,
                            source,
                            stop,
                        });
                    }
                }
                "pre" => {
                    let rest = &self.text[self.at..];
                    if let Some(closing) = rest.to_ascii_lowercase().find("</pre>") {
                        let normalized: String = rest[..closing]
                            .chars()
                            .map(normalize_display_char)
                            .collect();
                        parts.push(Part::Text(normalized, style.clone()));
                        self.at += closing + 6;
                    } else {
                        let normalized: String = rest.chars().map(normalize_display_char).collect();
                        parts.push(Part::Text(normalized, style.clone()));
                        self.at = self.text.len();
                    }
                }
                _ => {
                    // Ignore unknown/unrecognized inline control tags safely rather
                    // than aborting dialogue playback.
                }
            }
            style = old;
        }
        // Auto-close any unclosed formatting element at chunk boundary (e.g. `<FONT>`
        // spanning across a blank-line dialogue page split).
        Ok(parts)
    }
}

fn next_attribute_start(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i].is_ascii_whitespace() {
            let mut j = i;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            let key_start = j;
            while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                j += 1;
            }
            if j > key_start && bytes.get(j) == Some(&b'=') {
                return Some(i);
            }
            i = j.max(i + 1);
        } else {
            i += 1;
        }
    }
    None
}

fn attributes(mut text: &str) -> Result<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    while !text.trim().is_empty() {
        text = text.trim_start();
        let Some(equal) = text.find('=') else {
            break;
        };
        let key = text[..equal].trim().to_ascii_lowercase();
        text = text[equal + 1..].trim_start();
        let (value, rest) = if let Some(quoted) = text.strip_prefix('"') {
            if let Some(end) = quoted.find('"') {
                (&quoted[..end], &quoted[end + 1..])
            } else {
                (quoted, "")
            }
        } else {
            // Allow unquoted attribute values containing spaces (e.g.
            // `<RUBY text=Ｒｏｍａｎｔｉｃ Ｐｏｗｅｒ>`) by consuming up to
            // the next `key=` attribute start or the end of the tag.
            let end = next_attribute_start(text).unwrap_or(text.len());
            (text[..end].trim_end(), &text[end..])
        };
        if out.len() < 32 && !key.is_empty() {
            out.entry(key).or_insert_with(|| value.into());
        }
        text = rest;
    }
    Ok(out)
}

/// Shift-JIS ideographic space (`0x81 0x40`) decodes to `U+4E02` (`丂`) when
/// hybrid Japanese/Chinese fan-translated scripts are read as GBK/GB18030.
/// Map it back to the standard ideographic space (`U+3000`) for display.
#[inline]
pub fn normalize_display_char(c: char) -> char {
    if c == '\u{4e02}' { '\u{3000}' } else { c }
}

pub struct Layout {
    pub glyphs: Vec<Json>,
    pub size: [u32; 2],
    pub text: String,
    pub lines: u32,
    pub reveal_positions: Vec<f32>,
    pub cursor_end: Option<[f32; 2]>,
}
/// Native runs describe formatting and ruby clusters; the shared cell-group
/// service owns wrapping and bounds. Metrics/kerning are the host's immutable
/// font view. This function produces logical glyphs, never a composed screen.
pub fn layout(page: &Page, measurement: &dyn TextMeasurement) -> Result<Layout> {
    let mut groups = Vec::new();
    let mut styles = Vec::new();
    let mut text = String::new();
    let mut max_size = 1;
    let mut nowrap = false;
    let mut reveal_positions = Vec::new();
    let mut character_position = 0usize;
    for part in page.parts.iter().take(page.shown) {
        match part {
            Part::NoBreak => nowrap = true,
            Part::Text(value, style) => {
                max_size = max_size.max(i32::from(style.size));
                for c in value.chars() {
                    if c == '\r' {
                        continue;
                    }
                    if c == '\n' {
                        groups.push(CellGroup {
                            glyphs: vec![],
                            advance: 0,
                            reset_before: None,
                            automatic_wrap: false,
                            break_before: false,
                            break_after: true,
                        });
                        text.push(c);
                        continue;
                    }
                    let metrics = measurement.measure_simple(
                        &style.font,
                        style.size as f32,
                        &c.to_string(),
                    )?;
                    groups.push(CellGroup {
                        glyphs: vec![CellGlyph {
                            character: c,
                            position: [0, metrics.ascent.ceil() as i32],
                        }],
                        advance: metrics.advance.ceil() as i32 + page.spacing[0],
                        reset_before: None,
                        automatic_wrap: !nowrap,
                        break_before: false,
                        break_after: false,
                    });
                    styles.push(style.clone());
                    reveal_positions.push(character_position as f32);
                    character_position += 1;
                    text.push(c);
                }
            }
            Part::Ruby(base, reading, style) => {
                let b = measurement.measure_simple(&style.font, style.size as f32, base)?;
                let ruby_size = (style.size / 2).max(1);
                let r = measurement.measure_simple(&style.font, ruby_size as f32, reading)?;
                let width = b.advance.max(r.advance);
                let mut glyphs = Vec::new();
                let ruby_start = character_position;
                let base_count = base.chars().count();
                let ruby_count = reading.chars().count();
                for g in measurement.position_simple(&style.font, style.size, base)? {
                    glyphs.push(CellGlyph {
                        character: g.character,
                        position: [
                            ((width - b.advance) / 2. + g.baseline[0]).round() as i32,
                            g.baseline[1].round() as i32,
                        ],
                    });
                    styles.push(style.clone());
                    reveal_positions.push(character_position as f32);
                    character_position += 1;
                }
                let mut ruby = style.clone();
                ruby.size = ruby_size;
                for (index, g) in measurement
                    .position_simple(&style.font, ruby_size, reading)?
                    .into_iter()
                    .enumerate()
                {
                    glyphs.push(CellGlyph {
                        character: g.character,
                        position: [
                            ((width - r.advance) / 2. + g.baseline[0]).round() as i32,
                            (g.baseline[1] - f32::from(style.size) * 0.6).round() as i32,
                        ],
                    });
                    styles.push(ruby.clone());
                    reveal_positions.push(
                        ruby_start as f32
                            + index as f32 / ruby_count.saturating_sub(1).max(1) as f32
                                * base_count.saturating_sub(1) as f32,
                    );
                }
                groups.push(CellGroup {
                    glyphs,
                    advance: width.ceil() as i32 + page.spacing[0],
                    reset_before: None,
                    automatic_wrap: !nowrap,
                    break_before: false,
                    break_after: false,
                });
                text.push_str(base);
                max_size = max_size.max(i32::from(style.size));
            }
            Part::Voice { .. } | Part::Halt | Part::Wait(_) => {}
        }
        ensure!(styles.len() <= 65536, "N2System positioned glyph capacity");
    }
    let options = CellLayoutOptions {
        bounds: [page.bounds[0].min(32767) as i32, 32767],
        size: max_size,
        // LoadText's positive line-spacing argument is an absolute baseline
        // pitch, rather than extra space added to the selected font size.
        spacing: [
            0,
            if page.spacing[1] > 0 {
                page.spacing[1] - max_size
            } else {
                0
            },
        ],
        half_width: false,
        half_spacing: false,
        hanging: 0,
        forbidden_line_start: String::new(),
        indent_pairs: Vec::new(),
        cell_widths: Vec::new(),
    };
    let mut cursor = CellCursor::at_start();
    let laid = layout_cell_groups(&groups, &options, &mut cursor, false)?;
    ensure!(
        laid.consumed_groups == groups.len(),
        "N2System text layout vertical capacity"
    );
    let mut glyphs = Vec::new();
    let mut extent = [1u32; 2];
    let mut cursor_end = None;
    for (glyph, style) in laid.glyphs.into_iter().zip(styles) {
        let baseline = [
            glyph.position[0] + page.margin[0],
            glyph.position[1] + page.margin[1],
        ];
        extent[0] = extent[0].max((baseline[0] + i32::from(style.size)).max(0) as u32);
        extent[1] = extent[1].max((baseline[1] + i32::from(style.size) / 3).max(0) as u32);
        let outline = style
            .outline
            .map(|color| json!({"radius":1,"color":color,"kernel":"disk"}));
        glyphs.push(json!({"character":glyph.character,"baseline":baseline,"font":style.font,"size":style.size,
            "color":style.color,"bold":style.bold,"style":{"bold":style.bold,"outline":outline,"upright_in_clockwise_line":style.vertical_glyphs}}));
    }
    if !groups.is_empty() {
        cursor_end = Some([
            (cursor.position[0] + page.margin[0]).max(0) as f32,
            (cursor.position[1] + page.margin[1]).max(0) as f32,
        ]);
    }
    Ok(Layout {
        glyphs,
        size: extent,
        text,
        reveal_positions,
        lines: if groups.is_empty() {
            0
        } else {
            (cursor.position[1] / (options.size + options.spacing[1])) as u32 + 1
        },
        cursor_end,
    })
}

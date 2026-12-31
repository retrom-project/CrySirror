//! Native message escape/state policy. Shared cell layout, glyph coverage and
//! retained reveal clocks perform the reusable text work.
use super::*;
use crysirror_core::image_processing::GlyphCoverageQuality;
use crysirror_scene::layer::{
    GlyphOutline, GlyphOutlineKernel, GlyphShadow, LayerSpec, PositionedGlyph, PositionedGlyphStyle,
};
use crysirror_text::grid::{
    layout_cells_with_width_and_indent, CellCursor, CellIndentPolicy, CellLayoutOptions,
};
//5051A4 ->4FF2B4 builds the original sixteen face/style passes. The
//eight radius-one neighbours plus four radius-two cardinals are exactly
//the shared integer Disk2 kernel, rather than a square radius-two border.
pub(super) fn native_glyph_style(flags: i32, aa: i32, color: i32) -> Result<PositionedGlyphStyle> {
    ensure!(
        flags & !15 == 0,
        "unsupported QLIE native font style bits {flags:#x}"
    );
    let color = color as u32;
    Ok(PositionedGlyphStyle {
        gradient: None,
        upright_in_clockwise_line:false,
        underline:false,
        strikeout:false,
        bold: flags & 1 != 0,
        italic: false,
        raster: match aa {
            0 => GlyphCoverageQuality::Binary { threshold: 128 },
            1 => GlyphCoverageQuality::Supersample { factor: 2 },
            2 => GlyphCoverageQuality::Supersample { factor: 4 },
            3 => GlyphCoverageQuality::Supersample { factor: 8 },
            _ => bail!("unsupported QLIE font antialias mode {aa}"),
        },
        outline: if flags & 4 != 0 {
            Some(GlyphOutline {
                radius: if flags & 8 != 0 { 2 } else { 1 },
                kernel: if flags & 8 != 0 {
                    GlyphOutlineKernel::Disk
                } else {
                    GlyphOutlineKernel::Square
                },
                color: [(color >> 16) as u8, (color >> 8) as u8, color as u8, 255],
            })
        } else {
            None
        },
        shadow: if flags & 2 != 0 {
            Some(GlyphShadow {
                offset: [3., 3.],
                color: [0, 0, 0, 102],
            })
        } else {
            None
        },
    })
}
#[derive(Clone, Serialize, Deserialize)]
struct FontSlot {
    alias: String,
    style: PositionedGlyphStyle,
}
#[derive(Clone, Serialize, Deserialize)]
struct Style {
    font: String,
    font_slot: i32,
    glyph_style: Option<PositionedGlyphStyle>,
    ruby_font: Option<String>,
    ruby_style: Option<PositionedGlyphStyle>,
    size: [i32; 2],
    color: [u8; 4],
    pitch: [i32; 2],
    ruby_size: [i32; 2],
    ruby_position: [i32; 2],
    ruby_pitch: [i32; 2],
    ruby_color: [u8; 4],
    bold: bool,
    bold_override: Option<bool>,
    interval: u64,
    #[serde(default)]
    inline_style: i32,
    #[serde(default)]
    prev_inline_style: i32,
    #[serde(default)]
    prev_size: Option<[i32; 2]>,
    #[serde(default)]
    prev_pitch: Option<[i32; 2]>,
    #[serde(default)]
    prev_color: Option<[u8; 4]>,
    #[serde(default)]
    prev_ruby_color: Option<[u8; 4]>,
    #[serde(default)]
    prev_ruby_size: Option<[i32; 2]>,
    #[serde(default)]
    prev_ruby_position: Option<[i32; 2]>,
    #[serde(default)]
    prev_ruby_pitch: Option<[i32; 2]>,
    #[serde(default)]
    prev_font: Option<(String, i32, Option<PositionedGlyphStyle>, bool, Option<bool>)>,
    #[serde(default)]
    prev_ruby_font: Option<(Option<String>, Option<PositionedGlyphStyle>)>,
}
impl Default for Style {
    fn default() -> Self {
        Self {
            font: "default".into(),
            font_slot: 0,
            glyph_style: None,
            ruby_font: None,
            ruby_style: None,
            size: [24, 24],
            color: [255; 4],
            pitch: [0, 8],
            ruby_size: [10, 10],
            ruby_position: [0, -8],
            ruby_pitch: [0, 0],
            ruby_color: [255; 4],
            bold: false,
            bold_override: None,
            interval: 30,
            inline_style: 0,
            prev_inline_style: 0,
            prev_size: None,
            prev_pitch: None,
            prev_color: None,
            prev_ruby_color: None,
            prev_ruby_size: None,
            prev_ruby_position: None,
            prev_ruby_pitch: None,
            prev_font: None,
            prev_ruby_font: None,
        }
    }
}
#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Message {
    style: Style,
    defaults: Style,
    area: [i32; 4],
    margin: [i32; 2],
    cursor: CellCursor,
    glyphs: Vec<PositionedGlyph>,
    #[serde(default)]
    min_top_y: i32,
    pub(super) layer: u32,
    pub(super) created: bool,
    pub(super) bound_parent: Option<u32>,
    initial: usize,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    waits: BTreeMap<usize, u64>,
    #[serde(default)]
    elapsed_ms: u64,
    auto_scroll: bool,
    click: u32,
    kinsoku_begin: String,
    kinsoku_end: String,
    kinsoku_length: i32,
    indent: String,
    #[serde(default)]
    indent_width: i32,
    #[serde(default)]
    drawn_bounds: Option<[i32; 4]>,
    #[serde(default)]
    pixel_limit: i32,
    #[serde(default)]
    pixel_limit_count: i32,
    /// Text added since the page was cleared (+ED0), read by `gt`.
    #[serde(default)]
    pub(super) text: String,
    #[serde(default)]
    pub(super) pictures: glyph_pictures::GlyphPictures,
    /// Picture glyphs held back until their sheets are published again.
    #[serde(skip)]
    pub(super) stashed_images: Vec<(usize, crysirror_scene::layer::GlyphImage)>,
    #[serde(skip)]
    pub(super) remap: BTreeMap<String, String>,
}
impl Message {
    /// TMLSaveData keeps the reveal position (MesPos/State): a page saved
    /// mid-reveal continues revealing from the glyphs already shown.
    pub(super) fn resume_at(&mut self, paint: &crysirror_scene::layer::Paint, fallback: usize) {
        let status = paint.glyph_reveal_status();
        if !self.waits.is_empty()
            && status.as_ref().is_some_and(|s| !s.complete)
            && let crysirror_scene::layer::Paint::GlyphRun { reveal: Some(clock), .. } = paint
        {
            self.elapsed_ms = clock.elapsed_ms;
            return;
        }
        self.waits.clear();
        self.elapsed_ms = 0;
        self.initial = status.map_or(fallback, |s| s.visible).min(self.glyphs.len());
    }

    // Snow Woman y01-01.s uses [w,200][spd,100]. Interpret w as a
    // millisecond hold at the current boundary. Native timing is unverified.
    fn reveal(&self) -> Result<serde_json::Value> {
        let interval = self.style.interval;
        if self.waits.is_empty() {
            return Ok(json!({"interval_ms":interval,"initial_visible":self.initial}));
        }
        fn gcd(mut a: u64, mut b: u64) -> u64 {
            while b != 0 { (a,b) = (b,a % b); }
            a
        }
        let tick = self.waits.values().copied().fold(interval, gcd);
        let total = self.glyphs.len();
        ensure!(tick > 0 && tick <= 86_400_000 && self.initial <= total
            && self.waits.keys().all(|i| (self.initial..=total).contains(i)), "invalid QLIE wait clock");
        let mut steps = Vec::new();
        let mut initial = self.initial;
        for pos in self.initial..=total {
            let hold = self.waits.get(&pos).copied().unwrap_or(0) / tick;
            let advance = if pos == total { 0 } else { interval / tick };
            let count = hold.checked_add(advance).context("QLIE wait overflow")?;
            ensure!(count <= (65536 - steps.len()) as u64, "QLIE message clock budget");
            steps.resize(steps.len() + count as usize, pos);
            if pos != total {
                if let Some(last) = steps.last_mut() {
                    *last = pos + 1;
                } else {
                    initial = pos + 1;
                }
            }
        }
        Ok(json!({"interval_ms":tick,"initial_visible":initial,
            "prefix_steps":steps,"elapsed_ms":self.elapsed_ms}))
    }
    pub(super) fn reset_for_restore(&mut self) {
        // Picture sheets are republished by the rebuild; until then their
        // scalars draw with the font.
        if !self.pictures.all_live() {
            for (i, g) in self.glyphs.iter_mut().enumerate() {
                if let Some(image) = g.image.take() {
                    self.stashed_images.push((i, image));
                }
            }
        }
        self.initial = self.initial.min(self.glyphs.len());
        self.created = false;
        self.bound_parent = None;
    }
    pub(super) fn glyphs_mut(&mut self) -> &mut Vec<PositionedGlyph> {
        &mut self.glyphs
    }
    #[cfg(test)]
    pub(super) fn glyphs_iter_fonts(&self) -> impl Iterator<Item = Option<&str>> {
        self.glyphs.iter().map(|g| g.font.as_deref())
    }
    pub(super) fn surface_size(&self) -> [f32; 2] {
        [
            (self.area[2] - self.area[0]).max(1) as f32,
            (self.area[3] - self.area[1]).max(1) as f32,
        ]
    }
    /// Pixels of negative-Y overhang (e.g. Line-1 ruby `[rp,0,-18]` exceeding
    /// `area[1] + margin[1]`) that must remain unclipped above `*MesSurface` y=0.
    pub(super) fn top_overhang(&self) -> f32 {
        if self.min_top_y >= 0 {
            return 0.0;
        }
        let surface_top = self.area[1] + self.margin[1] + self.min_top_y;
        if surface_top < 0 {
            (-surface_top + 4).min(256) as f32
        } else {
            0.0
        }
    }
    pub(super) fn new(layer: u32, canvas: [u32; 2]) -> Self {
        Self {
            style: Style::default(),
            defaults: Style::default(),
            area: [0, 0, canvas[0] as i32, canvas[1] as i32],
            margin: [0, 0],
            cursor: CellCursor::at_start(),
            glyphs: Vec::new(),
            min_top_y: 0,
            layer,
            created: false,
            bound_parent: None,
            initial: 0,
            waits: BTreeMap::new(),
            elapsed_ms: 0,
            auto_scroll: false,
            click: 0,
            kinsoku_begin: String::new(),
            kinsoku_end: String::new(),
            kinsoku_length: 0,
            indent: String::new(),
            indent_width: 0,
            drawn_bounds: None,
            pixel_limit: 0,
            pixel_limit_count: 0,
            text: String::new(),
            pictures: Default::default(),
            stashed_images: Vec::new(),
            remap: BTreeMap::new(),
        }
    }
}
fn integer(a: &[Value], i: usize, default: i32) -> Result<i32> {
    a.get(i)
        .map(Value::integer)
        .transpose()
        .map(|v| v.unwrap_or(default))
}
fn glyphs(
    h: &dyn HostServices,
    library: Option<&dyn crysirror_core::service::FontLibrary>,
    message: &mut Message,
    text: &str,
    apply_indent: bool,
) -> Result<()> {
    let cell_w = message.style.size[0].clamp(1, 512);
    let line_h = message.style.size[1].clamp(1, 512);
    let avail_w = (message.area[2] - message.area[0] - message.margin[0] * 2).clamp(1, 32767);
    let avail_h = (message.area[3] - message.area[1] - message.margin[1] * 2).clamp(1, 32767);
    // Native QLIE reserves `kwl * size[0]` INSIDE the message area width so
    // normal lines soft-wrap at `avail_w - reserve` while forbidden-line-start
    // glyphs (`kwb`) can hang into the reserved right margin without ever
    // crossing the `*MesSurface` right clip edge.
    let raw_hang = message.kinsoku_length.max(0).saturating_mul(cell_w).min(512);
    let (soft_w, hanging) = if raw_hang > 0 && avail_w > cell_w {
        let reserve = raw_hang.min(avail_w - cell_w);
        (avail_w - reserve, reserve)
    } else {
        (avail_w, 0)
    };
    let picture_widths = message.pictures.cell_widths(cell_w);
    let options = CellLayoutOptions {
        bounds: [soft_w, avail_h],
        size: line_h,
        spacing: message.style.pitch,
        half_width: true,
        half_spacing: false,
        hanging,
        forbidden_line_start: message.kinsoku_begin.clone(),
        indent_pairs: Vec::new(),
        cell_widths: picture_widths.clone(),
    };
    let base_indent = if !apply_indent || message.indent_width == 0 {
        0
    } else if message.indent_width < 0 {
        cell_w
    } else {
        message.indent_width.min(32767)
    };
    let indent_policy = if apply_indent {
        Some(CellIndentPolicy {
            base_indent,
            hanging_openers: &message.indent,
        })
    } else {
        None
    };
    // Native QLIE passes negative LOGFONT height (EM pixels) to GDI CreateFont.
    // Convert EM height to `ab_glyph` line-height scale and typographic ascent
    // so CJK glyphs fill their declared `[size[0], size[1]]` cell cleanly.
    let em = line_h as f32;
    let em_metrics =
        library.and_then(|lib| lib.outline_em_metrics(&message.style.font, em).ok());
    let raster_size = em_metrics
        .as_ref()
        .map(|m| m.line_height.clamp(1.0, 512.0))
        .unwrap_or(em);
    // Per-glyph CJK fallback chain: when an overlay or game-bundled font lacks a
    // glyph (glyph_id == 0), fall back to `"default"` / `"crysirror-fallback"`
    // per character instead of rendering tofu (`□`).
    let mut fallback_fonts: Vec<(String, Option<crysirror_core::service::OutlineEmMetrics>)> =
        Vec::new();
    if let Some(lib) = library {
        for cand in ["default", "crysirror-fallback"] {
            if cand != message.style.font
                && !fallback_fonts.iter().any(|(a, _)| a == cand)
                && lib.resolve_alias(cand).ok().flatten().as_deref() == Some(cand)
            {
                let metrics = lib.outline_em_metrics(cand, em).ok();
                fallback_fonts.push((cand.to_owned(), metrics));
            }
        }
    }
    let mut remaining = text;
    while !remaining.is_empty() {
        let cursor = message.cursor.clone();
        let layout = layout_cells_with_width_and_indent(
            remaining,
            &options,
            cell_w,
            indent_policy,
            &mut message.cursor,
            &message.kinsoku_end,
        )
        .with_context(|| format!("QLIE message layout {remaining:?} at {cursor:?}"))?;
        let inline_style = message.style.inline_style;
        let effective_bold = message.style.bold || (inline_style & 1 != 0);
        let underline = inline_style & 4 != 0;
        let strikeout = inline_style & 8 != 0;
        for glyph in layout.glyphs {
            if message.pixel_limit > 0
                && message.pixel_limit_count + cell_w > message.pixel_limit
            {
                return Ok(());
            }
            let image = message.pictures.image(
                glyph.character,
                glyph.position,
                message.style.size,
                message.style.color,
            );
            let mut chosen_font = message.style.font.as_str();
            let mut chosen_em = em_metrics.as_ref();
            if image.is_none()
                && !fallback_fonts.is_empty()
                && !glyph.character.is_whitespace()
                && !glyph.character.is_control()
                && let Some(lib) = library
                && lib.glyph_id(chosen_font, glyph.character).is_ok_and(|id| id == 0)
            {
                for (fb_alias, fb_em) in &fallback_fonts {
                    if lib.glyph_id(fb_alias, glyph.character).is_ok_and(|id| id != 0) {
                        chosen_font = fb_alias.as_str();
                        chosen_em = fb_em.as_ref();
                        break;
                    }
                }
            }
            let glyph_raster_size = chosen_em
                .map(|m| m.line_height.clamp(1.0, 512.0))
                .unwrap_or(raster_size);
            let ascent = match chosen_em {
                Some(m) => m.typographic_ascent,
                None => h.font_metrics(chosen_font, em, glyph.character)?.ascent,
            };
            let style = if let Some(mut style) = message.style.glyph_style {
                style.bold = effective_bold;
                style.underline = underline;
                style.strikeout = strikeout;
                Some(style)
            } else if underline || strikeout {
                let mut style = native_glyph_style(0, 2, 0)?;
                style.bold = effective_bold;
                style.underline = underline;
                style.strikeout = strikeout;
                Some(style)
            } else {
                None
            };
            message.glyphs.push(PositionedGlyph {
                image,
                style,
                font: Some(chosen_font.to_owned()),
                character: glyph.character,
                baseline: [glyph.position[0] as f32, glyph.position[1] as f32 + ascent],
                size: Some(glyph_raster_size),
                color: Some(message.style.color),
                bold: Some(effective_bold),
                horizontal_scale: Some(cell_w as f32 / em),
                crop: None,
                font_width: None,
                cell_width: None,
            });
            if apply_indent {
                let gw = picture_widths
                    .iter()
                    .find(|(c, _)| *c == glyph.character)
                    .map(|(_, w)| *w)
                    .unwrap_or_else(|| {
                        if glyph.character.is_ascii()
                            || ('\u{ff61}'..='\u{ff9f}').contains(&glyph.character)
                        {
                            (cell_w / 2).max(1)
                        } else {
                            cell_w
                        }
                    });
                let gx0 = glyph.position[0];
                let gy0 = glyph.position[1];
                let gx1 = gx0.saturating_add(gw);
                let gy1 = gy0.saturating_add(line_h);
                message.drawn_bounds = Some(match message.drawn_bounds {
                    Some([x0, y0, x1, y1]) => [x0.min(gx0), y0.min(gy0), x1.max(gx1), y1.max(gy1)],
                    None => [gx0, gy0, gx1, gy1],
                });
            }
            if message.pixel_limit > 0 {
                let glyph_width = if crysirror_text::legacy_width::is_single_column(glyph.character)
                {
                    cell_w / 2
                } else {
                    cell_w
                };
                message.pixel_limit_count += glyph_width + message.style.pitch[0];
            }
        }
        remaining = &remaining[layout.consumed..];
        if !remaining.is_empty() {
            if message.auto_scroll {
                let shift = (line_h + message.style.pitch[1]).max(1);
                for g in &mut message.glyphs {
                    g.baseline[1] -= shift as f32;
                }
                if let Some(bounds) = &mut message.drawn_bounds {
                    bounds[1] -= shift;
                    bounds[3] -= shift;
                }
                message.cursor.position[1] -= shift;
            } else {
                // Native message boxes clip text that does not fit when
                // auto-scroll is disabled. Aborting the VM here turns an
                // overflowing save-menu label into a fatal I/O error.
                return Ok(());
            }
        }
    }
    ensure!(message.glyphs.len() <= 65536, "QLIE message glyph budget");
    Ok(())
}
fn markup_with_patch(
    patch: crysirror_translation::qlie::Patch,
    h: &dyn HostServices,
    library: Option<&dyn crysirror_core::service::FontLibrary>,
    message: &mut Message,
    text: &str,
    fonts: &BTreeMap<i32, FontSlot>,
    context: &str,
) -> Result<()> {
    let mut rest = text;
    while let Some((prefix, after_open)) = rest.split_once('[') {
        let Some((body, after_tag)) = after_open.split_once(']') else {
            break;
        };
        glyphs(h, library, message, prefix, true)?;
        let args = crate::program::arguments(body)?;
        let tag = args
            .first()
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();
        // Native Delphi QLIE parses markup tag integer arguments with
        // `StrToIntDef(arg, default)`: missing, non-numeric, or 32-bit
        // overflowing literals (e.g. a 9-hex-digit color typo like
        // `[c,$FF4433330]`) fall back to the tag's default instead of
        // aborting message rendering.
        let n_def = |i: usize, default: i32| {
            args.get(i)
                .and_then(|v| crate::expression::parse_integer(v))
                .unwrap_or(default)
        };
        match tag.as_str() {
            "f" => {
                if args.len() < 2 {
                    if let Some((font, font_slot, glyph_style, bold, bold_override)) =
                        message.style.prev_font.clone()
                    {
                        message.style.font = font;
                        message.style.font_slot = font_slot;
                        message.style.glyph_style = glyph_style;
                        message.style.bold = bold;
                        message.style.bold_override = bold_override;
                    } else {
                        message.style.font = message.defaults.font.clone();
                        message.style.font_slot = message.defaults.font_slot;
                        message.style.glyph_style = message.defaults.glyph_style;
                        message.style.bold = message.defaults.bold;
                        message.style.bold_override = message.defaults.bold_override;
                    }
                } else {
                    let index = n_def(1, 0);
                    let slot = fonts
                        .get(&index)
                        .cloned()
                        .with_context(|| format!("QLIE font {index} is not configured"))?;
                    message.style.prev_font = Some((
                        message.style.font.clone(),
                        message.style.font_slot,
                        message.style.glyph_style,
                        message.style.bold,
                        message.style.bold_override,
                    ));
                    message.style.font = slot.alias;
                    message.style.font_slot = index;
                    message.style.bold = slot.style.bold;
                    message.style.bold_override = None;
                    message.style.glyph_style = Some(slot.style);
                }
            }
            "rf" => {
                if args.len() < 2 {
                    if let Some((ruby_font, ruby_style)) = message.style.prev_ruby_font.clone() {
                        message.style.ruby_font = ruby_font;
                        message.style.ruby_style = ruby_style;
                    } else {
                        message.style.ruby_font = message.defaults.ruby_font.clone();
                        message.style.ruby_style = message.defaults.ruby_style;
                    }
                } else {
                    let index = n_def(1, 0);
                    let slot = fonts
                        .get(&index)
                        .cloned()
                        .with_context(|| format!("QLIE ruby font {index} is not configured"))?;
                    message.style.prev_ruby_font =
                        Some((message.style.ruby_font.clone(), message.style.ruby_style));
                    message.style.ruby_font = Some(slot.alias);
                    message.style.ruby_style = Some(slot.style);
                }
            }
            "s" => {
                if args.len() < 2 {
                    message.style.size = message.style.prev_size.unwrap_or(message.defaults.size);
                } else {
                    message.style.prev_size = Some(message.style.size);
                    let w = n_def(1, 24).clamp(1, 512);
                    let h_sz = n_def(2, w).clamp(1, 512);
                    message.style.size = [w, h_sz];
                }
            }
            "c" | "rc" => {
                if args.len() < 2 {
                    if tag == "c" {
                        message.style.color =
                            message.style.prev_color.unwrap_or(message.defaults.color);
                    } else {
                        message.style.ruby_color = message
                            .style
                            .prev_ruby_color
                            .unwrap_or(message.defaults.ruby_color);
                    }
                } else {
                    let c = n_def(1, -1) as u32;
                    let color = [(c >> 16) as u8, (c >> 8) as u8, c as u8, (c >> 24) as u8];
                    if tag == "c" {
                        message.style.prev_color = Some(message.style.color);
                        message.style.color = color;
                    } else {
                        message.style.prev_ruby_color = Some(message.style.ruby_color);
                        message.style.ruby_color = color;
                    }
                }
            }
            "pi" => {
                if args.len() < 2 {
                    message.style.pitch =
                        message.style.prev_pitch.unwrap_or(message.defaults.pitch);
                } else {
                    message.style.prev_pitch = Some(message.style.pitch);
                    message.style.pitch = [n_def(1, 0), n_def(2, 0)];
                }
            }
            "rs" => {
                if args.len() < 2 {
                    message.style.ruby_size = message
                        .style
                        .prev_ruby_size
                        .unwrap_or(message.defaults.ruby_size);
                } else {
                    message.style.prev_ruby_size = Some(message.style.ruby_size);
                    let w = n_def(1, 10).clamp(1, 512);
                    let h_sz = n_def(2, w).clamp(1, 512);
                    message.style.ruby_size = [w, h_sz];
                }
            }
            "rp" => {
                if args.len() < 2 {
                    message.style.ruby_position = message
                        .style
                        .prev_ruby_position
                        .unwrap_or(message.defaults.ruby_position);
                } else {
                    message.style.prev_ruby_position = Some(message.style.ruby_position);
                    message.style.ruby_position = [n_def(1, 0), n_def(2, -8)];
                }
            }
            "rpi" => {
                if args.len() < 2 {
                    message.style.ruby_pitch = message
                        .style
                        .prev_ruby_pitch
                        .unwrap_or(message.defaults.ruby_pitch);
                } else {
                    message.style.prev_ruby_pitch = Some(message.style.ruby_pitch);
                    message.style.ruby_pitch = [n_def(1, 0), n_def(2, 0)];
                }
            }
            "n" => {
                if args.len() >= 2 {
                    let dy = n_def(1, 0);
                    if dy >= 1 {
                        message.cursor.position[0] = 0;
                        message.cursor.position[1] += dy;
                        message.cursor.indent = 0;
                        message.cursor.line_head = true;
                    } else {
                        glyphs(h, library, message, "\n", true)?;
                    }
                } else {
                    glyphs(h, library, message, "\n", true)?;
                }
            }
            "p" => {
                let x = n_def(1, 0);
                let y = n_def(2, 0);
                message.cursor.position = [x, y];
                message.cursor.indent = 0;
                message.cursor.line_head = x == 0;
            }
            // 69E7AC [i,n]: advance the current line X (+3624) by n,
            // clamped at the line start; omitted n is ignored.
            "i" => {
                if args.len() >= 2 {
                    message.cursor.position[0] =
                        (message.cursor.position[0] + n_def(1, 0)).max(0);
                    if message.cursor.position[0] > 0 {
                        message.cursor.line_head = false;
                    }
                }
            }
            "st" => {
                if args.len() >= 2 {
                    message.style.prev_inline_style = message.style.inline_style;
                    message.style.inline_style = n_def(1, 0);
                } else {
                    message.style.inline_style = message.style.prev_inline_style;
                }
            }
            "lim" => {
                if args.len() >= 2 {
                    message.pixel_limit = n_def(1, 0).max(0);
                    message.pixel_limit_count = 0;
                }
            }
            "ip" => {
                if args.len() >= 2 {
                    let pct = n_def(1, 100);
                    let dx = ((message.style.size[0] + message.style.pitch[0]) * pct) / 100;
                    message.cursor.position[0] = (message.cursor.position[0] + dx).max(0);
                    if message.cursor.position[0] > 0 {
                        message.cursor.line_head = false;
                    }
                }
            }
            "pp" => {
                if args.len() >= 3 {
                    let w = (message.area[2] - message.area[0]).max(0);
                    let h_area = (message.area[3] - message.area[1]).max(0);
                    let x = (w * n_def(1, 0)) / 100;
                    let y = (h_area * n_def(2, 0)) / 100;
                    message.cursor.position = [x, y];
                    message.cursor.indent = 0;
                    message.cursor.line_head = x == 0;
                } else {
                    message.cursor.position = [0, 0];
                    message.cursor.indent = 0;
                    message.cursor.line_head = true;
                }
            }
            "np" => {
                if args.len() >= 2 {
                    let pct = n_def(1, 100);
                    let dy = ((message.style.size[1] + message.style.pitch[1]) * pct) / 100;
                    if dy >= 1 {
                        message.cursor.position[0] = 0;
                        message.cursor.position[1] += dy;
                        message.cursor.indent = 0;
                        message.cursor.line_head = true;
                    } else {
                        glyphs(h, library, message, "\n", true)?;
                    }
                } else {
                    glyphs(h, library, message, "\n", true)?;
                }
            }
            "nn" | "nnp" => {
                let dy = if args.len() >= 2 {
                    let v = n_def(1, 0);
                    if tag == "nnp" {
                        ((message.style.size[1] + message.style.pitch[1]) * v) / 100
                    } else {
                        v
                    }
                } else {
                    0
                };
                if dy >= 1 {
                    message.cursor.position[0] = 0;
                    message.cursor.position[1] += dy;
                    message.cursor.indent = 0;
                    message.cursor.line_head = true;
                } else {
                    glyphs(h, library, message, "\n", true)?;
                }
                message.cursor.position[0] = 0;
                message.cursor.indent = 0;
                message.cursor.line_head = true;
            }
            "sp" => {
                if args.len() >= 3 {
                    let px = n_def(1, 100);
                    let py = n_def(2, 100);
                    message.style.prev_size = Some(message.style.size);
                    message.style.size = [
                        ((message.style.size[0] * px) / 100).clamp(4, 512),
                        ((message.style.size[1] * py) / 100).clamp(4, 512),
                    ];
                } else if let Some(prev) = message.style.prev_size {
                    message.style.size = prev;
                }
            }
            "pip" => {
                if args.len() >= 3 {
                    let px = n_def(1, 32);
                    let py = n_def(2, 32);
                    message.style.prev_pitch = Some(message.style.pitch);
                    message.style.pitch = [
                        (message.style.pitch[0] * px) / 100,
                        (message.style.pitch[1] * py) / 100,
                    ];
                } else if let Some(prev) = message.style.prev_pitch {
                    message.style.pitch = prev;
                }
            }
            "pc" | "pr" => {
                let text = args.get(1).context("QLIE aligned text argument")?;
                let mut preview = message.clone();
                preview.cursor.position[0] = 0;
                preview.cursor.line_head = false;
                preview.glyphs.clear();
                glyphs(h, library, &mut preview, text, false)?;
                let width = preview.cursor.position[0];
                let percent = if tag == "pr" { 100 } else { n_def(2, 50) };
                message.cursor.position[0] =
                    (((message.area[2] - message.area[0] - message.margin[0] * 2 - width)
                        * percent)
                        / 100
                        - 2)
                    .max(0);
                message.cursor.line_head = false;
                glyphs(h, library, message, text, false)?;
            }
            "cc" => {
                let character =
                    char::from_u32(n_def(1, 95) as u32).context("QLIE inline character code")?;
                glyphs(h, library, message, &character.to_string(), true)?;
            }
            "w" => {
                ensure!(args.len() == 2, "QLIE [w] expects one duration");
                let ms = n_def(1, 0);
                ensure!((0..=86_400_000).contains(&ms), "invalid QLIE [w] duration");
                if ms != 0 {
                    let hold = message.waits.entry(message.glyphs.len()).or_default();
                    *hold = hold.checked_add(ms as u64).filter(|&v| v <= 86_400_000)
                        .context("QLIE message wait duration")?;
                }
            }
            "spd" => {
                message.style.interval = n_def(1, message.defaults.interval as i32).max(0) as u64
            }
            "b" => {
                let bold = n_def(1, 1) != 0;
                message.style.bold = bold;
                message.style.bold_override = Some(bold);
            }
            "rb" => {
                let Some((base, reading)) = patch.ruby(&args)? else {
                    rest = after_tag;
                    continue;
                };
                let start = message.cursor.clone();
                let style = message.style.clone();
                let before_len = message.glyphs.len();
                glyphs(h, library, message, base, true)?;
                let after = message.cursor.clone();
                let base_start_x = message
                    .glyphs
                    .get(before_len)
                    .map(|g| g.baseline[0].round() as i32)
                    .unwrap_or(start.position[0]);
                let base_wrapped_before_start = after.position[1] != start.position[1]
                    && message
                        .glyphs
                        .get(before_len)
                        .is_some_and(|g| g.baseline[0].round() as i32 <= after.position[0]);
                let base_start_y = if base_wrapped_before_start {
                    after.position[1]
                } else {
                    start.position[1]
                };
                let base_width = after.position[0] - base_start_x;
                let ruby_width = reading.chars().count() as i32 * style.ruby_size[0];
                message.cursor = start;
                message.cursor.position[0] =
                    base_start_x + (base_width - ruby_width) / 2 + style.ruby_position[0];
                // 69FDFC: a ruby run starting left of the line origin is
                // shifted right to start at zero, keeping its width.
                message.cursor.position[0] = message.cursor.position[0].max(0);
                // Native `[rp,x,y]` is already the signed Y offset from the base
                // line top (e.g. `[pi,0,18][rp,0,-18][rs,18,18]` places an 18px
                // ruby inside `[base_y - 18 .. base_y]`, without double-subtracting
                // `ruby_size[1]`).
                message.cursor.position[1] = base_start_y + style.ruby_position[1];
                message.min_top_y = message.min_top_y.min(message.cursor.position[1]);
                // Shared cell layout retains signed origins, including ruby
                // and inline pictures above the message's top edge.
                message.style.size = style.ruby_size;
                message.style.font = style
                    .ruby_font
                    .clone()
                    .unwrap_or_else(|| style.font.clone());
                message.style.glyph_style = style.ruby_style.or(style.glyph_style);
                if let Some(style) = message.style.glyph_style {
                    message.style.bold = style.bold;
                }
                message.style.pitch = style.ruby_pitch;
                message.style.color = style.ruby_color;
                glyphs(h, library, message, reading, false)?;
                message.style = style;
                message.cursor = after;
            }
            _ => bail!("unsupported QLIE message tag [{body}] at {context}"),
        }
        rest = after_tag;
    }
    glyphs(h, library, message, rest, true)
}
impl QlieVm {
    pub(super) fn publish_message(&mut self, h: &mut dyn HostServices, id: &str) -> Result<()> {
        self.put_parent(h, id)?;
        let o = &self.objects[id];
        let message = o.message.as_ref().unwrap();
        let x = message.area[0] + message.margin[0];
        let y = message.area[1] + message.margin[1];
        let rect = [
            x,
            y,
            (message.area[2] - x).max(1),
            (message.area[3] - y).max(1),
        ];
        let paint = json!({"kind":"glyph_run","font":message.style.font,"size":message.style.size[1],"glyphs":message.glyphs,"reveal":message.reveal()?});
        let cmd = if message.created {
            json!({"op":"set_paint","id":message.layer,"paint":paint})
        } else {
            json!({"op":"put","layer":{"id":message.layer,"parent":message.bound_parent.unwrap_or(o.layer),"visible":o.bundle.is_none()||message.bound_parent.is_some(),"rect":rect,"order":[o.position[2],0],"tie_order":u64::from(o.layer)<<32,"paint":paint}})
        };
        let mut commands = vec![cmd];
        if message.created {
            commands.push(json!({"op":"set_rect","id":message.layer,"rect":rect}));
        }
        self.submit(h, json!({"layers":commands}))?;
        self.objects
            .get_mut(id)
            .unwrap()
            .message
            .as_mut()
            .unwrap()
            .created = true;
        Ok(())
    }
    pub(super) fn message_method(
        &mut self,
        h: &mut dyn HostServices,
        m: &mut Machine,
        id: &str,
        ins: &Instruction,
        a: &[Value],
    ) -> Result<bool> {
        if self.objects[id].message.is_none() {
            let layer = self.next_layer;
            self.next_layer += 1;
            let mut message = Message::new(layer, self.config.canvas);
            let speed = self
                .objects
                .get("cfg")
                .and_then(|o| o.properties.get("ms"))
                .and_then(|v| v.first())
                .and_then(|v| v.integer().ok())
                .unwrap_or(30)
                .max(0) as u64;
            message.style.interval = speed;
            message.defaults.interval = speed;
            self.objects.get_mut(id).unwrap().message = Some(message);
        }
        let op = ins.op.as_str();
        match op {
            "o" | "t" | "n" => {
                let text = if op == "n" {
                    "[n]".into()
                } else {
                    let raw = if op == "t" {
                        ins.args.first().cloned().unwrap_or_default()
                    } else {
                        a.first().map(Value::text).unwrap_or_default()
                    };
                    self.translate_display_markup(&raw)
                };
                let (layer, created, previous_initial) = {
                    let message = self.objects[id].message.as_ref().unwrap();
                    (message.layer, message.created, message.initial)
                };
                let previous_paint = if created {
                    let spec: LayerSpec = serde_json::from_slice(&h.query_engine(
                        self.client,
                        crysirror_core::service::EngineQuery::Layer(layer),
                    )?)?;
                    // A message whose engine layer is no longer a glyph run
                    // keeps its current reveal position instead of jumping
                    // back to hidden.
                    Some(spec.paint)
                } else {
                    None
                };
                let mut fonts = BTreeMap::new();
                let library = h.font_library(self.client)?;
                let has_font_tag = {
                    let bytes = text.as_bytes();
                    bytes
                        .windows(2)
                        .any(|w| w[0] == b'[' && (w[1] | 0x20) == b'f')
                        || bytes.windows(3).any(|w| {
                            w[0] == b'[' && (w[1] | 0x20) == b'r' && (w[2] | 0x20) == b'f'
                        })
                };
                let current_slot = self.objects[id].message.as_ref().unwrap().style.font_slot;
                let slots: Vec<i32> = if has_font_tag {
                    (0..16).collect()
                } else {
                    vec![current_slot]
                };
                let cfg = self.objects.get("cfg");
                let default_alias = library.resolve_alias("default")?;
                let font_priority = self.text_hook_font_priority();
                for index in slots {
                    let number = |key: &str, default: i32| {
                        cfg.and_then(|o| o.properties.get(&format!("{key}/{index}")))
                            .and_then(|v| v.first())
                            .and_then(|v| v.integer().ok())
                            .unwrap_or(default)
                    };
                    let requested = cfg
                        .and_then(|o| {
                            o.properties
                                .get(&format!("font_alias/{index}"))
                                .or_else(|| o.properties.get(&format!("fn2/{index}")))
                        })
                        .and_then(|v| v.first())
                        .map(Value::text)
                        .unwrap_or_else(|| "default".into());
                    let alias = if font_priority {
                        match default_alias.clone() {
                            Some(alias) => Some(alias),
                            None => library.resolve_alias(&requested)?,
                        }
                    } else {
                        library
                            .resolve_alias(&requested)?
                            .or_else(|| default_alias.clone())
                    }
                    .context("QLIE font slot and fallback unavailable")?;
                    fonts.insert(
                        index,
                        FontSlot {
                            alias,
                            style: native_glyph_style(
                                number("fst2", 1),
                                number("faa2", 2),
                                number("fsc2", 0),
                            )?,
                        },
                    );
                }
                let msg = self.objects.get_mut(id).unwrap().message.as_mut().unwrap();
                if let Some(slot) = fonts.get(&msg.style.font_slot) {
                    msg.style.font = slot.alias.clone();
                    msg.style.glyph_style = Some(slot.style);
                    msg.style.bold = msg.style.bold_override.unwrap_or(slot.style.bold);
                }
                if let Some(paint) = previous_paint {
                    msg.resume_at(&paint, previous_initial);
                }
                if msg.text.len() + text.len() <= 1 << 20 {
                    msg.text.push_str(&text);
                }
                let before = msg.glyphs.len();
                let context = format!(
                    "{}:{} pc={} \\{}",
                    m.frame.path, ins.line, m.frame.pc, ins.op
                );
                markup_with_patch(
                    self.translation,
                    h,
                    Some(library.as_ref()),
                    msg,
                    &text,
                    &fonts,
                    &context,
                )?;
                let added = msg.glyphs.len().saturating_sub(before);
                let auto = self.objects[id]
                    .properties
                    .get("ap")
                    .and_then(|v| v.first())
                    .and_then(|v| v.integer().ok())
                    .unwrap_or(0)
                    != 0;
                if auto && added > 0 {
                    let interval = self
                        .objects
                        .get("cfg")
                        .and_then(|o| o.properties.get("mtw"))
                        .and_then(|v| v.first())
                        .and_then(|v| v.integer().ok())
                        .unwrap_or(40)
                        .max(0);
                    if let Some(sys) = self.objects.get_mut("sys") {
                        let old = sys
                            .properties
                            .get("ap")
                            .and_then(|v| v.first())
                            .and_then(|v| v.integer().ok())
                            .unwrap_or(0);
                        sys.properties.insert(
                            "ap".into(),
                            vec![Value::Int(
                                old.saturating_add((added as i32).saturating_mul(interval)),
                            )],
                        );
                    }
                }
                self.publish_message(h, id)?;
            }
            "cc" => {
                let msg = self.objects.get_mut(id).unwrap().message.as_mut().unwrap();
                msg.defaults = msg.style.clone();
                msg.glyphs.clear();
                msg.waits.clear();
                msg.elapsed_ms = 0;
                msg.text.clear();
                msg.cursor = CellCursor::at_start();
                msg.min_top_y = 0;
                msg.drawn_bounds = None;
                msg.initial = 0;
                msg.click = 0;
                msg.pixel_limit = 0;
                msg.pixel_limit_count = 0;
                self.publish_message(h, id)?;
            }
            "ts" => {
                let msg = self.objects.get_mut(id).unwrap().message.as_mut().unwrap();
                msg.area = if a.len() == 2 {
                    [0, 0, integer(a, 0, 0)?, integer(a, 1, 0)?]
                } else {
                    ensure!(a.len() == 4, "QLIE text area ABI");
                    [
                        integer(a, 0, 0)?,
                        integer(a, 1, 0)?,
                        integer(a, 2, 0)?,
                        integer(a, 3, 0)?,
                    ]
                };
                ensure!(
                    msg.area[2] > msg.area[0] && msg.area[3] > msg.area[1],
                    "QLIE message area"
                );
            }
            "tp" => {
                let x = integer(a, 0, 0)?;
                let y = integer(a, 1, 0)?;
                let msg = self.objects.get_mut(id).unwrap().message.as_mut().unwrap();
                msg.cursor.position = [x, y];
                msg.cursor.indent = 0;
                msg.cursor.line_head = x == 0;
            }
            "?tp" => {
                for (i, value) in self.objects[id]
                    .message
                    .as_ref()
                    .unwrap()
                    .cursor
                    .position
                    .into_iter()
                    .enumerate()
                {
                    m.result(i, Value::Int(value));
                }
            }
            "?tmg" => {
                for (i, value) in self.objects[id]
                    .message
                    .as_ref()
                    .unwrap()
                    .margin
                    .into_iter()
                    .enumerate()
                {
                    m.result(i, Value::Int(value));
                }
            }
            "?tda" => {
                for (i, value) in self.objects[id]
                    .message
                    .as_ref()
                    .unwrap()
                    .drawn_bounds
                    .unwrap_or([0, 0, 0, 0])
                    .into_iter()
                    .enumerate()
                {
                    m.result(i, Value::Int(value));
                }
            }
            "tmg" => {
                self.objects
                    .get_mut(id)
                    .unwrap()
                    .message
                    .as_mut()
                    .unwrap()
                    .margin = [integer(a, 0, 0)?, integer(a, 1, 0)?]
            }
            "as" => {
                self.objects
                    .get_mut(id)
                    .unwrap()
                    .message
                    .as_mut()
                    .unwrap()
                    .auto_scroll = integer(a, 0, 0)? != 0
            }
            "nsw" => {
                self.objects
                    .get_mut(id)
                    .unwrap()
                    .message
                    .as_mut()
                    .unwrap()
                    .indent = a.first().map(Value::text).unwrap_or_default();
            }
            "kwb" | "kwe" => {
                let text = match a.first() {
                    Some(Value::Int(0)) | None => String::new(),
                    Some(value) => value.text(),
                };
                let msg = self.objects.get_mut(id).unwrap().message.as_mut().unwrap();
                if op == "kwb" {
                    msg.kinsoku_begin = text;
                } else {
                    msg.kinsoku_end = text;
                }
            }
            "kwl" => {
                self.objects
                    .get_mut(id)
                    .unwrap()
                    .message
                    .as_mut()
                    .unwrap()
                    .kinsoku_length = integer(a, 0, 0)?
            }
            "ns" => {
                self.objects
                    .get_mut(id)
                    .unwrap()
                    .message
                    .as_mut()
                    .unwrap()
                    .indent_width = integer(a, 0, 0)?;
            }
            "ap" => {
                self.objects
                    .get_mut(id)
                    .unwrap()
                    .properties
                    .insert(op.into(), a.to_vec());
            }
            // 6F7484 queries of the message settings: ?as +3750, ?ap +3751,
            // ?kwb/?kwe +3556/+3560, ?kwl +3736, ?kwd +3752, ?nsw +3564,
            // ?ns +3728, ?tlt +3749, ?ts the text area size.
            "?as" => {
                let on = self.objects[id].message.as_ref().unwrap().auto_scroll;
                m.result(0, Value::Int(i32::from(on)));
            }
            "?ap" => {
                let on = self.objects[id]
                    .properties
                    .get("ap")
                    .and_then(|v| v.first())
                    .and_then(|v| v.integer().ok())
                    .unwrap_or(0)
                    == 1;
                m.result(0, Value::Int(i32::from(on)));
            }
            "?kwb" | "?kwe" | "?nsw" => {
                let msg = self.objects[id].message.as_ref().unwrap();
                let text = match op {
                    "?kwb" => msg.kinsoku_begin.clone(),
                    "?kwe" => msg.kinsoku_end.clone(),
                    _ => msg.indent.clone(),
                };
                m.result_text(0, text);
            }
            "?kwl" => {
                let length = self.objects[id].message.as_ref().unwrap().kinsoku_length;
                m.result(0, Value::Int(length));
            }
            "?ns" => {
                let width = self.objects[id].message.as_ref().unwrap().indent_width;
                m.result(0, Value::Int(width));
            }
            // kwd,v (+3752) and tlt,v (69E420, +3749) are kept settings.
            "kwd" | "tlt" => {
                let value = if op == "kwd" {
                    i32::from(integer(a, 0, 0)? == 1)
                } else {
                    integer(a, 0, 0)? & 0xFF
                };
                self.objects
                    .get_mut(id)
                    .unwrap()
                    .properties
                    .insert(format!("msg/{op}"), vec![Value::Int(value)]);
            }
            "?kwd" | "?tlt" => {
                let value = self.objects[id]
                    .properties
                    .get(&format!("msg/{}", &op[1..]))
                    .and_then(|v| v.first())
                    .cloned()
                    .unwrap_or(Value::Int(0));
                m.result(0, value);
            }
            "?ts" => {
                let area = self.objects[id].message.as_ref().unwrap().area;
                m.result(0, Value::Int(area[2] - area[0]));
                m.result(1, Value::Int(area[3] - area[1]));
            }
            "mc" | "sk" => {
                let msg = self.objects.get_mut(id).unwrap().message.as_mut().unwrap();
                msg.click = msg.click.saturating_add(1);
                let layer = msg.layer;
                if msg.created {
                    self.submit(h, json!({"layers":[{"op":"complete_reveal","id":layer}]}))?;
                }
            }
            "?mc" => {
                let msg = self.objects[id].message.as_ref().unwrap();
                let pending = if msg.created {
                    let layer: LayerSpec = serde_json::from_slice(&h.query_engine(
                        self.client,
                        crysirror_core::service::EngineQuery::Layer(msg.layer),
                    )?)?;
                    layer
                        .paint
                        .glyph_reveal_status()
                        .is_some_and(|s| !s.complete)
                } else {
                    false
                };
                m.result(0, Value::Int(i32::from(pending)));
            }
            _ => return Ok(false),
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crysirror_core::{
        Error, Result as CoreResult,
        path::VfsPath,
        service::{FileSystem, FontMetrics, HostServices},
        state::{ClientId, Command},
    };

    fn markup(
        h: &dyn HostServices,
        message: &mut Message,
        text: &str,
        fonts: &BTreeMap<i32, FontSlot>,
        context: &str,
    ) -> Result<()> {
        markup_with_patch(Default::default(), h, None, message, text, fonts, context)
    }

    #[derive(Default)]
    struct MsgHost;
    impl FileSystem for MsgHost {
        fn read(&mut self, _: ClientId, _: &VfsPath) -> CoreResult<Vec<u8>> {
            Err(Error::NotFound)
        }
        fn write_atomic(&mut self, _: ClientId, _: &VfsPath, _: &[u8]) -> CoreResult<()> {
            Ok(())
        }
    }
    impl HostServices for MsgHost {
        fn now_ms(&self) -> u64 {
            0
        }
        fn submit(&mut self, _: ClientId, _: &[Command]) -> CoreResult<()> {
            Ok(())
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
    fn waits_hold_exact_prefixes_resume_mid_pause_and_allow_skip() {
        use crysirror_scene::layer::{Paint, GlyphReveal};
        let mut msg = Message::new(1, [800, 600]);
        markup(&MsgHost, &mut msg, "[w,200][spd,100]A[W,25][w,25]B[w,40]", &BTreeMap::new(), "test").unwrap();
        let mut clock: GlyphReveal = serde_json::from_value(msg.reveal().unwrap()).unwrap();
        clock.validate(2).unwrap();
        for (ms, visible, complete) in [(299,0,false),(300,1,false),(449,1,false),(450,2,false),(489,2,false),(490,2,true)] {
            clock.elapsed_ms = ms;
            let status = clock.status(2);
            assert_eq!((status.visible,status.complete), (visible,complete));
        }
        clock.elapsed_ms = 325;
        let paint: Paint = serde_json::from_value(json!({"kind":"glyph_run","font":"default","size":24,"glyphs":msg.glyphs,"reveal":clock})).unwrap();
        msg.resume_at(&paint, 0);
        let restored: Message = serde_json::from_slice(&serde_json::to_vec(&msg).unwrap()).unwrap();
        let mut resumed: GlyphReveal = serde_json::from_value(restored.reveal().unwrap()).unwrap();
        assert_eq!(resumed, clock);
        resumed.forced_complete = true;
        assert!(resumed.status(2).complete);
    }

    #[test]
    fn instant_text_still_observes_explicit_waits() {
        let mut msg = Message::new(1, [800,600]);
        markup(&MsgHost, &mut msg, "[spd,0]A[w,50]BC", &BTreeMap::new(), "test").unwrap();
        let mut clock: crysirror_scene::layer::GlyphReveal = serde_json::from_value(msg.reveal().unwrap()).unwrap();
        clock.validate(3).unwrap();
        assert_eq!(clock.visible_count(3), 1);
        clock.elapsed_ms = 50;
        assert_eq!(clock.visible_count(3), 3);
        assert!(markup(&MsgHost, &mut msg, "[w,-1]", &BTreeMap::new(), "test").is_err());
    }

    #[test]
    fn st_and_case_insensitive_inline_style_tags_update_and_restore_glyph_styles() {
        let host = MsgHost;
        let fonts = BTreeMap::new();
        let mut msg = Message::new(1, [800, 600]);
        markup(
            &host,
            &mut msg,
            "[st,4]A[st,8]B[ST,1]C[st]D[ST,0]E",
            &fonts,
            "test",
        )
        .unwrap();
        assert_eq!(msg.glyphs.len(), 5);
        assert!(msg.glyphs[0].style.unwrap().underline);
        assert!(!msg.glyphs[0].style.unwrap().strikeout);
        assert!(msg.glyphs[1].style.unwrap().strikeout);
        assert!(!msg.glyphs[1].style.unwrap().underline);
        assert_eq!(msg.glyphs[2].bold, Some(true));
        // [st] restores previous inline_style (8 = strikeout from [st,8])
        assert!(msg.glyphs[3].style.unwrap().strikeout);
        assert_eq!(msg.glyphs[4].bold, Some(false));
        assert!(msg.glyphs[4].style.is_none());
    }

    #[test]
    fn lim_tag_truncates_emission_cleanly_at_pixel_budget() {
        let host = MsgHost;
        let fonts = BTreeMap::new();
        let mut msg = Message::new(1, [400, 100]);
        msg.style.size = [24, 24];
        msg.style.pitch = [0, 0];
        markup(&host, &mut msg, "[lim,48]あいうえお", &fonts, "test").unwrap();
        assert_eq!(msg.glyphs.len(), 2);
        assert_eq!(msg.glyphs[0].character, 'あ');
        assert_eq!(msg.glyphs[1].character, 'い');
    }

    #[test]
    fn positioning_sizing_and_pitch_percent_tags_match_native_behavior() {
        let host = MsgHost;
        let fonts = BTreeMap::new();
        let mut msg = Message::new(1, [1000, 400]);
        msg.style.size = [20, 40];
        msg.style.pitch = [10, 20];

        markup(&host, &mut msg, "[ip,50]", &fonts, "test").unwrap();
        // (20 + 10) * 50 / 100 = 15
        assert_eq!(msg.cursor.position, [15, 0]);

        markup(&host, &mut msg, "[pp,50,25]", &fonts, "test").unwrap();
        assert_eq!(msg.cursor.position, [500, 100]);

        markup(&host, &mut msg, "[pp]", &fonts, "test").unwrap();
        assert_eq!(msg.cursor.position, [0, 0]);

        markup(&host, &mut msg, "[np,50]", &fonts, "test").unwrap();
        // (40 + 20) * 50 / 100 = 30
        assert_eq!(msg.cursor.position, [0, 30]);

        markup(&host, &mut msg, "[nn,12]", &fonts, "test").unwrap();
        assert_eq!(msg.cursor.position, [0, 42]);

        markup(&host, &mut msg, "[nnp,50]", &fonts, "test").unwrap();
        assert_eq!(msg.cursor.position, [0, 72]);

        markup(&host, &mut msg, "[sp,50,150]", &fonts, "test").unwrap();
        assert_eq!(msg.style.size, [10, 60]);
        markup(&host, &mut msg, "[sp]", &fonts, "test").unwrap();
        assert_eq!(msg.style.size, [20, 40]);

        markup(&host, &mut msg, "[pip,50,50]", &fonts, "test").unwrap();
        assert_eq!(msg.style.pitch, [5, 10]);
        markup(&host, &mut msg, "[pip]", &fonts, "test").unwrap();
        assert_eq!(msg.style.pitch, [10, 20]);
    }

    #[test]
    fn message_and_style_round_trip_serde_json() {
        let mut msg = Message::new(5, [1280, 720]);
        msg.style.inline_style = 5;
        msg.pixel_limit = 200;
        let json = serde_json::to_string(&msg).unwrap();
        let decoded: Message = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.style.inline_style, 5);
        assert_eq!(decoded.pixel_limit, 200);
    }

    #[test]
    fn ruby_tolerance_requires_translation_opt_in() {
        let host = MsgHost;
        let fonts = BTreeMap::new();
        let mut msg = Message::new(1, [800, 600]);
        assert!(markup(&host, &mut msg, "[rb,x]", &fonts, "test").is_err());
        assert!(markup(&host, &mut msg, "[rb,x,y,z]", &fonts, "test").is_err());
        let patch = serde_json::from_str(r#"{"relaxed_ruby":true}"#).unwrap();
        markup_with_patch(
            patch,
            &host,
            None,
            &mut msg,
            "A[rb]B[rb,only_one]C[rb,D,e,ignored]F",
            &fonts,
            "test",
        )
        .unwrap();
        let chars: String = msg.glyphs.iter().map(|g| g.character).collect();
        assert_eq!(chars, "ABCDeF");
    }

    #[test]
    fn no_arg_style_tags_restore_previous_and_preserve_narrow_cell_widths() {
        let host = MsgHost;
        let fonts = BTreeMap::new();
        let mut msg = Message::new(1, [400, 120]);
        // Simulates magical_dears Save slot: [s,16,16]...[s,11,16]+s1+[s][n][i,60]+s5
        markup(
            &host,
            &mut msg,
            "[s,16,16]A[s,11,16]あB[s][n][i,60]2026",
            &fonts,
            "test",
        )
        .unwrap();
        assert_eq!(msg.style.size, [16, 16], "[s] must restore prior [16,16], not [24,24]");
        assert_eq!(msg.glyphs[0].size, Some(16.0));
        // 'あ' at [s,11,16] starts at x=8 (half of 16), 'B' starts at x=8+11=19 (cell_w=11).
        assert_eq!(msg.glyphs[1].baseline[0], 8.0);
        assert_eq!(msg.glyphs[2].baseline[0], 19.0);
        // '2' after [s][n][i,60] renders at size 16, starting at x=60.
        assert_eq!(msg.glyphs[3].character, '2');
        assert_eq!(msg.glyphs[3].baseline[0], 60.0);
        assert_eq!(msg.glyphs[3].size, Some(16.0));
    }

    #[test]
    fn ns_indent_kinsoku_margin_and_tda_drawn_bounds_match_native_qlie() {
        let host = MsgHost;
        let fonts = BTreeMap::new();
        let mut msg = Message::new(1, [920, 240]);
        msg.margin = [2, 2]; // avail_w = 916
        msg.style.size = [24, 24];
        msg.style.pitch = [0, 8];
        msg.kinsoku_begin = "。、っ".into();
        msg.kinsoku_length = 3; // reserves 3 * 24 = 72 inside 916 -> soft_w = 844
        msg.indent_width = -1; // base_indent = size[0] = 24
        msg.indent = "「（".into();

        // Narration with leading U+3000: Line 1 starts at 24 (base_indent),
        // U+3000 occupies [24..48], first kanji at x=48; wrapped Line 2 starts at x=24.
        let line = "　".to_owned() + &"あ".repeat(36) + "っ。";
        markup(&host, &mut msg, &line, &fonts, "test").unwrap();
        assert_eq!(msg.glyphs[0].baseline[0], 24.0);
        assert_eq!(msg.glyphs[1].baseline[0], 48.0);
        // Every glyph stays inside avail_w (916) without exceeding right clip edge!
        let bounds = msg.drawn_bounds.unwrap();
        assert!(
            bounds[2] <= 916,
            "hanging glyphs must stay inside avail_w=916, got max_x={}",
            bounds[2]
        );
        // Two lines => height = 24 + 8 + 24 = 56 (not static area height 240!).
        assert_eq!(bounds[3], 56);
    }

    #[test]
    fn outline_em_metrics_scale_qlie_glyphs_to_em_height() {
        struct EmFontLib;
        impl crysirror_core::service::FontLibrary for EmFontLib {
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
            fn resolve(&self, _: &str) -> CoreResult<Option<crysirror_core::service::FontInfo>> {
                Ok(None)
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
            fn aliases(&self) -> CoreResult<Vec<String>> {
                Ok(vec!["default".into()])
            }
            fn outline_em_metrics(
                &self,
                _: &str,
                em: f32,
            ) -> CoreResult<crysirror_core::service::OutlineEmMetrics> {
                Ok(crysirror_core::service::OutlineEmMetrics {
                    line_height: em * 1.4,
                    ascent: em * 1.15,
                    typographic_ascent: em * 0.88,
                    typographic_descent: em * 0.12,
                    cell_ascent: em * 1.15,
                    cell_descent: em * 0.25,
                })
            }
        }
        struct EmHost;
        impl FileSystem for EmHost {
            fn read(&mut self, _: ClientId, _: &VfsPath) -> CoreResult<Vec<u8>> { Err(Error::NotFound) }
            fn write_atomic(&mut self, _: ClientId, _: &VfsPath, _: &[u8]) -> CoreResult<()> { Ok(()) }
        }
        impl HostServices for EmHost {
            fn now_ms(&self) -> u64 { 0 }
            fn submit(&mut self, _: ClientId, _: &[Command]) -> CoreResult<()> { Ok(()) }
            fn font_library(
                &mut self,
                _: ClientId,
            ) -> CoreResult<Arc<dyn crysirror_core::service::FontLibrary>> {
                Ok(Arc::new(EmFontLib))
            }
        }

        let mut msg = Message::new(1, [400, 100]);
        msg.style.size = [24, 24];
        let lib = EmFontLib;
        markup_with_patch(
            Default::default(),
            &EmHost,
            Some(&lib),
            &mut msg,
            "あ",
            &BTreeMap::new(),
            "test",
        )
        .unwrap();
        assert!((msg.glyphs[0].size.unwrap() - 33.6).abs() < 0.01);
        assert!((msg.glyphs[0].baseline[1] - 24.0 * 0.88).abs() < 0.01);
    }

    #[test]
    fn per_glyph_cjk_fallback_selects_crysirror_fallback_for_missing_glyphs() {
        struct FallbackFontLib;
        impl crysirror_core::service::FontLibrary for FallbackFontLib {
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
            fn resolve(&self, _: &str) -> CoreResult<Option<crysirror_core::service::FontInfo>> {
                Ok(None)
            }
            fn resolve_alias(&self, name: &str) -> CoreResult<Option<String>> {
                Ok(matches!(name, "default" | "crysirror-fallback").then(|| name.to_owned()))
            }
            fn glyph_id(&self, alias: &str, ch: char) -> CoreResult<u32> {
                Ok(match (alias, ch) {
                    ("default", '中') => 42,
                    ("default", _) => 0,
                    ("crysirror-fallback", _) => 99,
                    _ => 0,
                })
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
            fn outline_em_metrics(
                &self,
                alias: &str,
                em: f32,
            ) -> CoreResult<crysirror_core::service::OutlineEmMetrics> {
                let scale = if alias == "crysirror-fallback" { 1.25 } else { 1.4 };
                Ok(crysirror_core::service::OutlineEmMetrics {
                    line_height: em * scale,
                    ascent: em,
                    typographic_ascent: em * 0.85,
                    typographic_descent: em * 0.15,
                    cell_ascent: em,
                    cell_descent: em * 0.2,
                })
            }
        }
        struct NoopHost;
        impl FileSystem for NoopHost {
            fn read(&mut self, _: ClientId, _: &VfsPath) -> CoreResult<Vec<u8>> { Err(Error::NotFound) }
            fn write_atomic(&mut self, _: ClientId, _: &VfsPath, _: &[u8]) -> CoreResult<()> { Ok(()) }
        }
        impl HostServices for NoopHost {
            fn now_ms(&self) -> u64 { 0 }
            fn submit(&mut self, _: ClientId, _: &[Command]) -> CoreResult<()> { Ok(()) }
        }

        let mut msg = Message::new(1, [400, 100]);
        msg.style.size = [24, 24];
        let lib = FallbackFontLib;
        markup_with_patch(
            Default::default(),
            &NoopHost,
            Some(&lib),
            &mut msg,
            "中あ",
            &BTreeMap::new(),
            "test",
        )
        .unwrap();
        assert_eq!(msg.glyphs.len(), 2);
        assert_eq!(msg.glyphs[0].font.as_deref(), Some("default"));
        assert!((msg.glyphs[0].size.unwrap() - 33.6).abs() < 0.01);
        assert_eq!(msg.glyphs[1].font.as_deref(), Some("crysirror-fallback"));
        assert!((msg.glyphs[1].size.unwrap() - 30.0).abs() < 0.01);
    }

    #[test]
    fn ruby_vertical_offset_uses_rp_directly_without_double_subtracting_ruby_size() {
        struct RubyHost;
        impl FileSystem for RubyHost {
            fn read(&mut self, _: ClientId, _: &VfsPath) -> CoreResult<Vec<u8>> {
                Err(Error::NotFound)
            }
            fn write_atomic(&mut self, _: ClientId, _: &VfsPath, _: &[u8]) -> CoreResult<()> {
                Ok(())
            }
        }
        impl HostServices for RubyHost {
            fn now_ms(&self) -> u64 {
                0
            }
            fn submit(&mut self, _: ClientId, _: &[Command]) -> CoreResult<()> {
                Ok(())
            }
            fn font_metrics(
                &self,
                _: &str,
                size: f32,
                _: char,
            ) -> CoreResult<crysirror_core::service::FontMetrics> {
                Ok(crysirror_core::service::FontMetrics {
                    advance: size,
                    ascent: size * 0.85,
                    descent: size * 0.15,
                })
            }
        }
        // Reproduces Tayutama Zero (`[s,42,42][pi,0,18][rp,0,-18][rs,18,18]`):
        // Line 1 occupies y=[0..42], inter-line pitch gap is y=[42..60],
        // Line 2 occupies y=[60..102]. Line 2's 18px ruby must sit cleanly in
        // y=[42..60] without overlapping Line 1.
        let mut msg = Message::new(1, [1200, 300]);
        let host = RubyHost;
        markup(
            &host,
            &mut msg,
            "[s,42,42][pi,0,18][rp,0,-18][rs,18,18][rb,景玄,けいげん][n][rb,綺久羅美守毘売,きくらみかみのひめ]",
            &BTreeMap::new(),
            "ruby-test",
        )
        .unwrap();
        let line1_base = msg.glyphs.iter().find(|g| g.character == '景').unwrap();
        let line1_ruby = msg.glyphs.iter().find(|g| g.character == 'け').unwrap();
        let line2_base = msg.glyphs.iter().find(|g| g.character == '綺').unwrap();
        let line2_ruby = msg.glyphs.iter().find(|g| g.character == 'き').unwrap();

        let base_ascent = host.font_metrics("default", 42.0, '景').unwrap().ascent;
        let ruby_ascent = host.font_metrics("default", 18.0, 'き').unwrap().ascent;
        let line1_top = (line1_base.baseline[1] - base_ascent).round() as i32;
        let line1_ruby_top = (line1_ruby.baseline[1] - ruby_ascent).round() as i32;
        let line2_top = (line2_base.baseline[1] - base_ascent).round() as i32;
        let line2_ruby_top = (line2_ruby.baseline[1] - ruby_ascent).round() as i32;

        assert_eq!(line1_top, 0);
        assert_eq!(line1_ruby_top, -18, "line-1 ruby top must be base_y + rp_y (-18), not -36");
        assert_eq!(line2_top, 60);
        assert_eq!(
            line2_ruby_top, 42,
            "line-2 ruby top must start right at line1 bottom (42), fitting inside the 18px gap"
        );
        assert!(line2_ruby_top >= line1_top + 42);
        assert!(line2_ruby_top + 18 <= line2_top);

        // With TextAreaMarginY=4, Line-1 ruby at y=-18 overhangs 14px (+4px outline pad = 18px)
        // above `*MesSurface` y=0 so `top_overhang()` keeps Line-1 rubies unclipped.
        msg.margin = [4, 4];
        assert_eq!(msg.top_overhang(), 18.0);
        // A message without negative-Y rubies reports zero top overhang.
        let mut plain = Message::new(2, [1200, 300]);
        plain.margin = [4, 4];
        markup(&host, &mut plain, "普通テキスト", &BTreeMap::new(), "plain-test").unwrap();
        assert_eq!(plain.top_overhang(), 0.0);
    }

    #[test]
    fn message_tag_integers_use_delphi_strtointdef_fallback_on_overflow_and_typos() {
        let host = MsgHost;
        let mut fonts = BTreeMap::new();
        fonts.insert(
            0,
            FontSlot {
                alias: "default".into(),
                style: Default::default(),
            },
        );
        let mut msg = Message::new(1, [800, 600]);
        // Reproduces real commercial 9-hex-digit color typo `[c,$FF4433330]` plus
        // malformed integer arguments across style/layout tags.
        markup(
            &host,
            &mut msg,
            "[f,bad][pi,bad,7][s,16,bad][c,$FF4433330][rc,$123456789][rs,bad,bad][rp,bad,bad][rpi,bad,bad][p,bad,bad][spd,bad][b,bad][w,bad][cc,bad][pc,A,bad]B",
            &fonts,
            "typo-test",
        )
        .unwrap();
        assert_eq!(msg.style.color, [255, 255, 255, 255]);
        assert_eq!(msg.style.ruby_color, [255, 255, 255, 255]);
        assert_eq!(msg.style.size, [16, 16]);
        assert_eq!(msg.style.pitch, [0, 7]);
        assert_eq!(msg.style.ruby_size, [10, 10]);
        assert_eq!(msg.style.ruby_position, [0, -8]);
        assert_eq!(msg.style.ruby_pitch, [0, 0]);
        assert!(msg.style.bold);
        let chars: String = msg.glyphs.iter().map(|g| g.character).collect();
        assert_eq!(chars, "_AB");
    }
}

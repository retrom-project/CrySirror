// SPDX-License-Identifier: MPL-2.0
use super::*;
use crate::text::{self, Page, Part};

const WAIT_ICON_LAYER_ID: u32 = u32::MAX - 7;

#[derive(Clone, Debug, Default)]
pub(super) struct WaitIconState {
    pub parent: Option<u32>,
    pattern: String,
    frames: Vec<String>,
    size: [u32; 2],
    last_frame: Option<usize>,
    last_rect: [f32; 4],
    last_vertical: bool,
}

fn expand_icon_frames(pattern: &str, resolve: impl Fn(&str) -> Result<String>) -> Vec<String> {
    let trimmed = pattern.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    if let Some((fmt_part, count_str)) = trimmed.rsplit_once('#')
        && let Ok(count) = count_str.trim().parse::<usize>()
        && (1..=256).contains(&count)
        && let Some(pct) = fmt_part.find('%')
        && let Some(rel_d) = fmt_part[pct + 1..].find('d')
    {
        let prefix = &fmt_part[..pct];
        let spec = &fmt_part[pct + 1..pct + 1 + rel_d];
        let suffix = &fmt_part[pct + 1 + rel_d + 1..];
        let width = spec
            .trim_start_matches('0')
            .parse::<usize>()
            .unwrap_or(0);
        let format_idx = |idx: usize| -> String {
            if width > 0 {
                format!("{prefix}{idx:0width$}{suffix}")
            } else {
                format!("{prefix}{idx}{suffix}")
            }
        };
        for start in [0usize, 1usize] {
            if resolve(&format_idx(start)).is_ok() {
                let mut frames = Vec::with_capacity(count);
                for offset in 0..count {
                    if let Ok(resolved) = resolve(&format_idx(start + offset)) {
                        frames.push(resolved);
                    }
                }
                if !frames.is_empty() {
                    return frames;
                }
            }
        }
    }
    if let Ok(resolved) = resolve(trimmed) {
        return vec![resolved];
    }
    Vec::new()
}

impl N2SystemVm {
    /// Resolve a requested N2System font family cleanly against the host
    /// `FontLibrary`. When `font_priority` is active (from config or active
    /// `RTXTTHK1` hook), prefers the host CJK default (`"default"`) ahead of
    /// game-bundled JP-only faces so Chinese text never renders tofu. Never
    /// bails on uninstalled Windows/JP/CN font names.
    pub(super) fn resolve_font(&self, requested: &str) -> Result<String> {
        let priority = self.effective_font_priority();
        let library = self.fonts.as_ref().unwrap();
        if priority {
            if let Some(default_font) = library.resolve_alias("default")? {
                return Ok(default_font);
            }
            return Ok(self.config.font.clone());
        }
        let clean = requested.trim().trim_start_matches('@').trim();
        if !clean.is_empty()
            && let Some(resolved) = library.resolve_alias(clean)?
        {
            return Ok(resolved);
        }
        if !self.style.font.is_empty()
            && let Some(resolved) = library.resolve_alias(&self.style.font)?
        {
            return Ok(resolved);
        }
        if let Some(default_font) = library.resolve_alias("default")? {
            return Ok(default_font);
        }
        Ok(if !self.style.font.is_empty() {
            self.style.font.clone()
        } else {
            self.config.font.clone()
        })
    }

    fn lookup_markup_value(&self, var_name: &str) -> Option<String> {
        let trimmed = var_name.trim();
        let (flag, key) = if let Some(rest) = trimmed.strip_prefix('#') {
            (true, rest)
        } else if let Some(rest) = trimmed.strip_prefix('$') {
            (false, rest)
        } else {
            (false, trimmed)
        };
        let table = if flag {
            &self.machine.flags
        } else {
            &self.machine.variables
        };
        let value = table.get(key)?;
        value.string().ok()
    }

    pub(super) fn native_text(
        &mut self,
        host: &mut dyn HostServices,
        current: u32,
        state: &mut Execution,
        args: &Arguments<'_>,
        call: &Call,
    ) -> Result<bool> {
        match call.function {
            Builtin::SetTextOrientation => self.style.vertical_glyphs = args.truth(0)?,
            Builtin::SetFont => {
                let mut style = self.style.clone();
                let requested = args.string(0)?;
                if !requested.is_empty() {
                    style.vertical_glyphs = requested.starts_with('@');
                    style.font = self.resolve_font(&requested)?;
                }
                let size = args.integer(1)?;
                ensure!((1..=512).contains(&size), "N2System font size range");
                style.size = size as u16;
                style.color = args.color(2)?;
                style.outline = if args.len() > 5
                    && !args.value(5).is_constant("LightDown")
                    && !args.value(5).is_constant("None")
                {
                    Some(args.color(3)?)
                } else {
                    None
                };
                style.bold = matches!(args.value(4), Value::Number(n) if *n >= 700.);
                self.style = style;
            }
            Builtin::CreateWindow => {
                let w = args.integer(4)?;
                let h = args.integer(5)?;
                ensure!(
                    (0..=16384).contains(&w) && (0..=16384).contains(&h),
                    "N2System dialogue box extent"
                );
                let id = self.visual(
                    host,
                    current,
                    args,
                    json!({"kind":"group"}),
                    [w.max(1) as u32, h.max(1) as u32],
                    None,
                )?;
                self.entities.nodes.get_mut(&id).unwrap().container = Some(args.truth(6)?);
            }
            Builtin::CreateText => {
                let dimension = |at: usize, axis: usize| -> Result<u32> {
                    if matches!(args.value(at), Value::Constant(_)) {
                        return Ok(self.config.canvas[axis]);
                    }
                    let n = args.integer(at)?;
                    ensure!((1..=16384).contains(&n), "N2System text dimension");
                    Ok(n as u32)
                };
                let auto_width = matches!(args.value(4), Value::Constant(_));
                let bounds = [dimension(4, 0)?, dimension(5, 1)?];
                let raw_text = args.string(6)?;
                let translated = self
                    .translate_markup(&raw_text, Some(&call.module), None, None, None)
                    .unwrap_or(raw_text);
                let parts = text::parse_with_lookup(&translated, self.style.clone(), &|name| {
                    self.lookup_markup_value(name)
                })?;
                let visible_parts: Vec<Part> = parts
                    .into_iter()
                    .filter(|p| matches!(p, Part::Text(..) | Part::Ruby(..)))
                    .collect();
                let id = self.visual(host, current, args, json!({"kind":"group"}), bounds, None)?;
                // Native N2System `CreateText` reserves top ruby headroom
                // (`font_size / 2`) above the first line even when no `<RUBY>`
                // tag is present.
                let margin_y = i32::from(self.style.size / 2);
                let shown = visible_parts.len();
                let page = Page {
                    vertical_glyphs: self.style.vertical_glyphs,
                    auto_width,
                    style: Some(self.style.clone()),
                    parts: visible_parts,
                    bounds,
                    spacing: [0, 0],
                    margin: [0, margin_y],
                    shown,
                    disable_animation: true,
                    line_read: true,
                    thread: None,
                    order: self.effective_priority(id, args.priority(1)?),
                    revision: 1,
                };
                if let Some(measurement) = self.measurement.clone() {
                    let layout = text::layout(&page, measurement.as_ref())?;
                    self.pages.insert(id, page);
                    self.publish_text(host, id, layout)?;
                    self.text_published.insert(id, 1);
                } else {
                    self.pages.insert(id, page);
                    self.text_dirty.insert(id);
                    state.pending_text = Some((id, 1));
                    return Ok(false);
                }
            }
            Builtin::LoadText => {
                let routine = args.string(0)?;
                let window = args.string(1)?;
                let is_six_arg = args.len() == 6;
                let (block_filter, w, h, spacing_x, spacing_y) = if is_six_arg {
                    (
                        None,
                        args.integer(2)?,
                        args.integer(3)?,
                        args.integer(4)?,
                        args.integer(5)?,
                    )
                } else {
                    (
                        Some(args.string(2)?.trim_start_matches('@').to_owned()),
                        args.integer(3)?,
                        args.integer(4)?,
                        args.integer(5)?,
                        args.integer(6)?,
                    )
                };
                let module = state
                    .thread
                    .frames
                    .iter()
                    .rev()
                    .find_map(|frame| {
                        self.machine
                            .modules
                            .get(&frame.module)
                            .filter(|m| m.routines.contains_key(&routine))
                            .map(|_| frame.module.clone())
                    })
                    .or_else(|| {
                        self.machine
                            .modules
                            .iter()
                            .find(|(_, m)| m.routines.contains_key(&routine))
                            .map(|(m, _)| m.clone())
                    });
                let Some(module) = module else {
                    if is_six_arg {
                        // Legacy 6-arg LoadText called with placeholder/inactive routine name.
                        self.machine.complete(&mut state.thread, Value::Null)?;
                        return Ok(true);
                    }
                    bail!("N2System dialogue owning routine not found: {routine}");
                };
                let parent = self
                    .query(current, &window)?
                    .first()
                    .copied()
                    .context("N2System dialogue box not found")?;
                let extent = self.entities.nodes[&parent].size;
                let bounds = [
                    if w > 0 { w as u32 } else { extent[0] as u32 },
                    if h > 0 { h as u32 } else { extent[1] as u32 },
                ];
                ensure!(
                    bounds.iter().all(|n| (1..=16384).contains(n)),
                    "N2System dialogue page bounds"
                );
                let target_blocks: Vec<(String, crate::program::Block)> =
                    if let Some(name) = block_filter {
                        let block = self.machine.modules[&module].routines[&routine]
                            .blocks
                            .get(&name)
                            .context("N2System dialogue block not found")?
                            .clone();
                        vec![(name, block)]
                    } else {
                        let want_win = window.trim_start_matches('@');
                        self.machine.modules[&module].routines[&routine]
                            .blocks
                            .iter()
                            .filter(|(_, b)| {
                                b.window.trim_start_matches('@').eq_ignore_ascii_case(want_win)
                            })
                            .map(|(k, v)| (k.clone(), v.clone()))
                            .collect()
                    };
                let order = self.layer(host, parent)?["order"][0]
                    .as_i64()
                    .context("N2System dialogue box draw order")?
                    as i32;
                for (name, block) in target_blocks {
                    if let Some(old) = self.entities.child(parent, &name) {
                        self.destroy(host, old)?;
                    }
                    let id = self.entities.add(
                        name.clone(),
                        Some(parent),
                        Kind::Visual,
                        bounds.map(|n| n as f32),
                    )?;
                    self.entities.alias(id, name.clone())?;
                    let render_parent = self.entities.render_parent(id)?;
                    let x = self.native_position(
                        host,
                        id,
                        &Value::Number(0.),
                        0.,
                        bounds[0] as f32,
                        0,
                    )?;
                    let y = self.native_position(
                        host,
                        id,
                        &Value::Number(0.),
                        0.,
                        bounds[1] as f32,
                        1,
                    )?;
                    self.submit(
                        host,
                        vec![json!({"op":"put","layer":{"id":id,"parent":render_parent,"rect":[x,y,bounds[0],bounds[1]],"order":[order,1],"paint":{"kind":"group"}}})],
                        vec![],
                    )?;
                    ensure!(
                        self.threads.len() < 255,
                        "N2System dialogue thread capacity"
                    );
                    let thread_id = self.entities.root(format!("dialogue:{name}"))?;
                    self.submit(host, vec![self.entity_group(thread_id)?], vec![])?;
                    let mut execution = Execution::new(self.machine.start(
                        &module,
                        Some(&block.entry),
                        routine.clone(),
                    )?);
                    execution.page = Some(id);
                    execution.thread.scopes = state.thread.inherited_scopes()?;
                    execution.interrupt = state.interrupt;
                    execution.enabled = false;
                    execution.retire_when_done = true;
                    self.threads.insert(thread_id, execution);
                    self.pages.insert(
                        id,
                        Page {
                            vertical_glyphs: self.style.vertical_glyphs,
                            auto_width: false,
                            style: Some(self.style.clone()),
                            parts: Vec::new(),
                            bounds,
                            spacing: [spacing_x, spacing_y],
                            margin: [0, 10],
                            shown: 0,
                            disable_animation: false,
                            line_read: false,
                            thread: Some(thread_id),
                            order,
                            revision: 1,
                        },
                    );
                }
            }
            Builtin::WaitText => {
                let ids = self.query(current, &args.string(0)?)?;
                let timeout = args.time(1)?;
                state.wait = Wait::Text {
                    ids,
                    until: if timeout > 0 {
                        Some(host.now_ms().saturating_add(timeout))
                    } else {
                        None
                    },
                };
            }
            _ => bail!("N2System invalid text dispatch"),
        }
        self.machine.complete(&mut state.thread, Value::Null)?;
        Ok(true)
    }

    pub(super) fn clear_text(&mut self, host: &mut dyn HostServices, id: u32) -> Result<()> {
        if self.wait_icon.as_ref().and_then(|w| w.parent) == Some(id) {
            self.remove_wait_icon(host)?;
        }
        self.text_fades.remove(&id);
        self.text_cursor_ends.remove(&id);
        let page = self
            .pages
            .get_mut(&id)
            .context("N2System missing dialogue page")?;
        page.parts.clear();
        page.shown = 0;
        page.line_read = false;
        page.revision = page
            .revision
            .checked_add(1)
            .context("N2System text revision exhausted")?;
        self.text_dirty.remove(&id);
        self.text_jobs.remove(&id);
        self.submit(
            host,
            vec![json!({"op":"set_paint","id":id,"paint":{"kind":"group"}})],
            vec![],
        )?;
        Ok(())
    }

    pub(super) fn append_text(
        &mut self,
        host: &mut dyn HostServices,
        id: u32,
        markup: &str,
        module: Option<&str>,
        block: Option<&str>,
        line: u32,
    ) -> Result<()> {
        let page_ref = self
            .pages
            .get(&id)
            .context("N2System missing dialogue page")?;
        let mut style = page_ref
            .style
            .clone()
            .unwrap_or_else(|| self.style.clone());
        style.vertical_glyphs = page_ref.vertical_glyphs;
        let chunk_idx = page_ref.parts.len();
        let effective_markup = self
            .translate_markup(
                markup,
                module,
                block,
                Some(chunk_idx),
                (line > 0).then_some(line),
            )
            .unwrap_or_else(|| markup.to_owned());
        let parts = text::parse_with_lookup(&effective_markup, style, &|name| {
            self.lookup_markup_value(name)
        })?;
        let page = self
            .pages
            .get_mut(&id)
            .context("N2System missing dialogue page")?;
        ensure!(
            page.parts.len() + parts.len() <= 65536,
            "N2System dialogue part capacity"
        );
        page.parts.extend(parts);
        page.line_read = false;
        self.advance_text(host, id)?;
        Ok(())
    }

    fn advance_text(&mut self, host: &mut dyn HostServices, id: u32) -> Result<()> {
        let mut voices = Vec::new();
        let mut logged = String::new();
        let page = self
            .pages
            .get_mut(&id)
            .context("N2System missing dialogue page")?;
        while let Some(part) = page.parts.get(page.shown) {
            page.shown += 1;
            match part {
                Part::Halt => break,
                Part::Wait(_) => {
                    // Inline `<WAIT time=N>` / `<Waittime=N>` pauses are
                    // consumed smoothly without stalling dialogue reveal.
                }
                Part::Voice {
                    character,
                    source,
                    stop,
                } => voices.push((character.clone(), source.clone(), *stop)),
                Part::Text(s, _) | Part::Ruby(s, _, _) => logged.push_str(s),
                _ => {}
            }
        }
        page.revision = page
            .revision
            .checked_add(1)
            .context("N2System text revision exhausted")?;
        self.text_dirty.insert(id);
        if !self.no_log.contains(&id) {
            self.append_backlog(logged)?;
        }
        for (character, source, stop) in voices {
            if let Some(id) = self.voices.get(&character) {
                host.submit_audio(
                    self.client,
                    AudioRequest::Stop {
                        channel: *id,
                        fade_ms: 0.,
                    },
                )?;
            }
            if stop || source.is_empty() {
                continue;
            }
            let Ok(source) = self.resolve_asset(&source) else {
                log::warn!("N2System voice asset unavailable: {source:?}");
                continue;
            };
            let channel = if let Some(&id) = self.voices.get(&character) {
                if let Some(node) = self.entities.nodes.get_mut(&id)
                    && let Kind::Sound {
                        source: existing_src,
                        playing,
                        ..
                    } = &mut node.kind
                {
                    *existing_src = source.clone();
                    *playing = true;
                }
                self.sound_resources.entry(id).or_default();
                id
            } else {
                let id = self.entities.add(
                    format!("\u{1f}voice:{character}"),
                    Some(self.main),
                    Kind::Sound {
                        source: source.clone(),
                        kind: "Voice".into(),
                        gain: 1.,
                        looping: false,
                        playing: true,
                    },
                    [0.; 2],
                )?;
                self.submit(host, vec![self.entity_group(id)?], vec![])?;
                self.sound_resources.entry(id).or_default();
                self.voices.insert(character, id);
                id
            };
            let ticket = host.begin_audio(
                self.client,
                AudioRequest::PlayAsset {
                    channel,
                    source: AudioAsset {
                        path: VfsPath::new(Mount::Asset, &source)?,
                        frame_limit: None,
                    },
                    intro: None,
                    parameters: AudioParameters {
                        mix_group: Some("n2system-Voice".into()),
                        ..Default::default()
                    },
                },
            )?;
            self.voice_tickets.push(ticket);
        }
        Ok(())
    }

    pub(super) fn publish_text(
        &mut self,
        host: &mut dyn HostServices,
        id: u32,
        layout: text::Layout,
    ) -> Result<()> {
        let page = self.pages.get(&id).context("N2System text page retired")?;
        let layer = self.layer(host, id)?;
        let initial = if layer["paint"]["kind"] == "glyph_run" {
            layer["paint"]["glyphs"].as_array().map_or(0, Vec::len)
        } else {
            0
        };
        // Native N2System `CreateText(..., auto, ...)` surfaces include a
        // horizontal padding margin (~32px) reflected in `ImageHorizon(...)`,
        // which shipped scripts subtract when computing label / ribbon widths.
        let width = if page.auto_width && !layout.glyphs.is_empty() {
            layout.size[0].saturating_add(32).min(page.bounds[0])
        } else {
            layout.size[0].min(page.bounds[0])
        };
        let extent = [width, layout.size[1].min(page.bounds[1])];
        let instant = page.disable_animation || page.thread.is_none();
        let paint = json!({"kind":"glyph_run","font":self.config.font,"size":self.style.size,"glyphs":layout.glyphs});
        let paint: crysirror_scene::layer::Paint = serde_json::from_value(paint)?;
        let rect = json!([layer["rect"][0], layer["rect"][1], extent[0], extent[1]]);
        self.submit(
            host,
            vec![json!({"op":"set_rect","id":id,"rect":rect})],
            vec![],
        )?;
        self.entities.nodes.get_mut(&id).unwrap().size = extent.map(|n| n as f32);
        if let Some(end) = layout.cursor_end {
            self.text_cursor_ends.insert(id, end);
        } else {
            self.text_cursor_ends.remove(&id);
        }
        self.begin_text_fade(host, id, paint, layout.reveal_positions, initial, instant)?;
        Ok(())
    }

    pub(super) fn poll_text_layout(&mut self, host: &mut dyn HostServices) -> Result<()> {
        let ids: Vec<_> = self.text_jobs.keys().copied().collect();
        for id in ids {
            let Some((revision, layout)) = self.text_jobs.get_mut(&id).unwrap().try_take()? else {
                continue;
            };
            self.text_jobs.remove(&id);
            if self
                .pages
                .get(&id)
                .is_some_and(|page| page.revision == revision)
            {
                self.publish_text(host, id, layout)?;
                self.text_published.insert(id, revision);
                self.text_dirty.remove(&id);
            }
        }
        for id in self.text_dirty.clone() {
            if self.text_jobs.contains_key(&id) {
                continue;
            }
            let Some(page) = self.pages.get(&id).cloned() else {
                self.text_dirty.remove(&id);
                continue;
            };
            let measurement = self.measurement.as_ref().unwrap().clone();
            match self.pool.as_ref().unwrap().spawn(move |cancel| {
                cancel.check()?;
                let layout = text::layout(&page, measurement.as_ref())?;
                cancel.check()?;
                Ok((page.revision, layout))
            }) {
                Ok(job) => {
                    self.text_jobs.insert(id, job);
                }
                Err(e)
                    if e.downcast_ref::<crysirror_tasks::CapacityExceeded>()
                        .is_some() =>
                {
                    break;
                }
                Err(e) => return Err(e),
            }
        }
        let mut pending = Vec::new();
        for ticket in std::mem::take(&mut self.voice_tickets) {
            let status = host.audio_preparation(self.client, ticket)?;
            match status.phase {
                AudioPreparePhase::Pending => pending.push(ticket),
                AudioPreparePhase::Ready => host.release_audio(self.client, ticket)?,
                AudioPreparePhase::Failed => {
                    host.release_audio(self.client, ticket)?;
                    log::warn!(
                        "N2System dialogue voice failed: {}",
                        status.error.unwrap_or_default()
                    );
                }
            }
        }
        self.voice_tickets = pending;
        Ok(())
    }

    pub(super) fn update_text_input(
        &mut self,
        host: &mut dyn HostServices,
        input: &InputFrame,
    ) -> Result<()> {
        if self.skip_cancel_frame == Some(self.frame) {
            return Ok(());
        }
        let advance =
            input.buttons_pressed & (buttons::ENTER | buttons::SPACE | buttons::MOUSE_LEFT) != 0;
        if self.text_switch("SYSTEM_text_erase", false)? {
            if advance {
                self.machine
                    .variables
                    .insert("SYSTEM_text_erase".into(), Value::Boolean(false));
            }
            return Ok(());
        }
        let skip_locked = self.text_switch("SYSTEM_skip_lock", false)?;
        let skip = (!skip_locked && input.buttons_down & buttons::CTRL != 0)
            || self.text_switch("SYSTEM_skip", false)?;
        let auto = self.text_switch("SYSTEM_text_auto", false)?;
        let wait_key = self.text_switch("SYSTEM_text_waitkey", true)?;
        let auto_wait = self.text_number("SYSTEM_auto_wait_per_character", true, 100.)?;
        let mut pages: Vec<_> = self
            .pages
            .iter()
            .filter(|(_, p)| {
                p.thread.is_some()
                    && !p.line_read
                    && p.thread
                        .and_then(|id| self.threads.get(&id))
                        .is_none_or(|s| s.enabled)
            })
            .map(|(id, p)| (p.order, *id))
            .collect();
        pages.sort_unstable();
        for (_, id) in pages.into_iter().rev() {
            if self.text_dirty.contains(&id) || self.text_jobs.contains_key(&id) {
                continue;
            }
            if self
                .text_fades
                .get(&id)
                .is_some_and(|f| !f.clock.complete())
            {
                if skip || (advance && wait_key) {
                    self.finish_text_fade(host, id)?;
                    if !skip {
                        break;
                    }
                } else {
                    continue;
                }
            }
            let mut auto_ready = false;
            if let Some(fade) = self.text_fades.get_mut(&id) {
                let since = *fade.auto_since.get_or_insert(host.now_ms());
                auto_ready = auto
                    && host.now_ms().saturating_sub(since) as f64
                        >= f64::from(auto_wait) * fade.characters.max(1) as f64;
            }
            if !skip && !auto_ready && !(advance && wait_key) {
                continue;
            }
            if self.pages[&id].shown < self.pages[&id].parts.len() {
                self.advance_text(host, id)?;
            } else {
                self.pages.get_mut(&id).unwrap().line_read = true;
            }
            break;
        }
        Ok(())
    }

    pub(super) fn remove_wait_icon(&mut self, host: &mut dyn HostServices) -> Result<()> {
        if let Some(icon) = self.wait_icon.as_mut()
            && icon.parent.take().is_some()
        {
            icon.last_frame = None;
            self.submit(
                host,
                vec![json!({"op":"remove","id":WAIT_ICON_LAYER_ID})],
                vec![],
            )?;
        }
        Ok(())
    }

    pub(super) fn update_wait_icon(&mut self, host: &mut dyn HostServices) -> Result<()> {
        let suppressed = self.interrupt.is_some()
            || self.native_dialog.is_some()
            || self.text_switch("SYSTEM_skip", false)?
            || self.text_switch("SYSTEM_text_erase", false)?
            || self.text_switch("SYSTEM_text_icon_disable", false)?;
        if suppressed {
            return self.remove_wait_icon(host);
        }
        let mut waiting: Vec<_> = self
            .pages
            .iter()
            .filter(|(id, p)| {
                p.thread.is_some()
                    && !p.line_read
                    && !self.text_dirty.contains(id)
                    && !self.text_jobs.contains_key(id)
                    && p.thread
                        .and_then(|tid| self.threads.get(&tid))
                        .is_none_or(|s| s.enabled)
                    && self
                        .text_fades
                        .get(id)
                        .is_none_or(|f| f.clock.complete())
            })
            .map(|(&id, p)| (p.order, id))
            .collect();
        waiting.sort_unstable();
        let Some((order, page_id)) = waiting
            .into_iter()
            .rev()
            .find(|(_, id)| self.layer_effectively_visible(host, *id).unwrap_or(false))
        else {
            return self.remove_wait_icon(host);
        };
        let Some(cursor_end) = self.text_cursor_ends.get(&page_id).copied() else {
            return self.remove_wait_icon(host);
        };
        let page = &self.pages[&page_id];
        let vertical = page.vertical_glyphs;
        let auto = self.text_switch("SYSTEM_text_auto", false)?;
        let line_wait = page.shown < page.parts.len();
        let lookup_var = |name: &str| -> Option<String> {
            self.machine
                .variables
                .get(name)
                .and_then(|v| v.string().ok())
                .filter(|s| !s.trim().is_empty() && s != "null" && s != "false")
        };
        let pattern = if auto {
            lookup_var("SYSTEM_text_icon_auto")
                .or_else(|| lookup_var("SYSTEM_text_icon_page"))
                .or_else(|| lookup_var("SYSTEM_text_icon_line"))
        } else if line_wait {
            lookup_var("SYSTEM_text_icon_line").or_else(|| lookup_var("SYSTEM_text_icon_page"))
        } else {
            lookup_var("SYSTEM_text_icon_page").or_else(|| lookup_var("SYSTEM_text_icon_line"))
        };
        let Some(pattern) = pattern else {
            return self.remove_wait_icon(host);
        };
        let need_reload = self
            .wait_icon
            .as_ref()
            .is_none_or(|state| state.pattern != pattern);
        if need_reload {
            let frames = expand_icon_frames(&pattern, |p| self.resolve_asset(p));
            if let Some(first) = frames.first()
                && !self.image_sizes.contains_key(first)
                && let Some(storage) = self.storage.as_ref()
                && let Ok(vfs_path) = VfsPath::new(Mount::Asset, first)
                && !storage.is_asset_range_cached(&vfs_path, 4096)
            {
                if let Some((id, off, len)) = self.asset_prefetch_span(first, Some(64 * 1024)) {
                    crysirror_tasks::trigger_prefetch_range(id, off, len);
                }
                return Ok(());
            }
            let size = frames
                .first()
                .and_then(|first| {
                    if let Some(&cached) = self.image_sizes.get(first) {
                        Some(cached)
                    } else if let Some(images) = self.images.as_ref() {
                        images.size(first).ok()
                    } else {
                        None
                    }
                })
                .unwrap_or([0, 0]);
            if let Some(first) = frames.first()
                && size[0] > 0
                && size[1] > 0
            {
                self.cache_image_size(first, size);
            }
            let prev_parent = self.wait_icon.as_ref().and_then(|w| w.parent);
            self.wait_icon = Some(WaitIconState {
                parent: prev_parent,
                pattern,
                frames,
                size,
                last_frame: None,
                last_rect: [0.; 4],
                last_vertical: false,
            });
        }
        let Some(icon) = self.wait_icon.as_mut() else {
            return Ok(());
        };
        if icon.frames.is_empty() || icon.size[0] == 0 || icon.size[1] == 0 {
            return self.remove_wait_icon(host);
        }
        let frame_idx = ((host.now_ms() / 75) as usize) % icon.frames.len();
        let w = icon.size[0] as f32;
        let h = icon.size[1] as f32;
        let x = cursor_end[0] + 2.;
        let y = (cursor_end[1] + 2.).max(0.);
        let rect = [x, y, w, h];
        let asset = icon.frames[frame_idx].clone();
        let changed = icon.parent != Some(page_id)
            || icon.last_frame != Some(frame_idx)
            || icon.last_rect != rect
            || icon.last_vertical != vertical;
        if changed {
            let need_put = icon.parent != Some(page_id)
                || icon.last_rect != rect
                || icon.last_vertical != vertical;
            icon.parent = Some(page_id);
            icon.last_frame = Some(frame_idx);
            icon.last_rect = rect;
            icon.last_vertical = vertical;
            let op = if need_put {
                let mut transform = json!({"pivot_x": w * 0.5, "pivot_y": h * 0.5});
                if vertical {
                    transform["rotate"] = json!((-90.0_f32).to_radians());
                }
                json!({
                    "op": "put",
                    "layer": {
                        "id": WAIT_ICON_LAYER_ID,
                        "parent": page_id,
                        "order": [order, 2],
                        "rect": rect,
                        "blend": Self::n2_blend("normal"),
                        "paint": {"kind": "image", "asset": asset},
                        "transform": transform
                    }
                })
            } else {
                json!({
                    "op": "set_paint",
                    "id": WAIT_ICON_LAYER_ID,
                    "paint": {"kind": "image", "asset": asset}
                })
            };
            self.submit(host, vec![op], vec![])?;
        }
        Ok(())
    }
}

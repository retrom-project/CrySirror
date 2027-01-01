// SPDX-License-Identifier: MPL-2.0
//! Native BacklogView/Backlog policy, NitroSharp 36701328 (MIT).
//! Layout and glyph rasterization remain shared services. No voice controls or
//! dialogue execution are reconstructed from history text.
use super::*;
use crate::text::{self, Page, Part};
use crysirror_text::line_viewport::LineViewport;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct BacklogCp {
    pub style: text::Style,
    pub width: u32,
    pub rows: u32,
    pub pitch: u32,
}

pub(super) struct Backlog {
    pub(super) style: text::Style,
    pub(super) width: u32,
    pub(super) rows: u32,
    pub(super) pitch: u32,
    pub(super) revision: Option<u64>,
    pub(super) pending: Option<Task<(u64, text::Layout)>>,
    pub(super) layout: Option<text::Layout>,
    pub(super) first: Option<u32>,
}
impl Backlog {
    pub(super) fn snapshot(&self) -> BacklogCp {
        BacklogCp {
            style: self.style.clone(),
            width: self.width,
            rows: self.rows,
            pitch: self.pitch,
        }
    }
    pub(super) fn from_cp(cp: BacklogCp) -> Self {
        Self {
            style: cp.style,
            width: cp.width,
            rows: cp.rows,
            pitch: cp.pitch,
            revision: None,
            pending: None,
            layout: None,
            first: None,
        }
    }
}
impl N2SystemVm {
    pub(super) fn append_backlog(&mut self, text: String) -> Result<()> {
        self.append_backlog_entry(text, String::new(), String::new())
    }
    pub(super) fn append_backlog_entry(
        &mut self,
        text: String,
        voice: String,
        speaker: String,
    ) -> Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        let mut text: String = text.chars().map(text::normalize_display_char).collect();
        if self.history_newline {
            text.insert(0, '\n');
        }
        ensure!(
            self.history.len() < 4096 && text.len() <= 16384,
            "N2System backlog entry budget"
        );
        self.machine
            .variables
            .insert("SYSTEM_last_text".into(), Value::String(text.clone()));
        self.history.push((text, voice, speaker));
        self.history_newline = false;
        self.history_revision = self
            .history_revision
            .checked_add(1)
            .context("backlog revision")?;
        Ok(())
    }
    pub(super) fn create_backlog(
        &mut self,
        host: &mut dyn HostServices,
        current: u32,
        args: &Arguments<'_>,
    ) -> Result<()> {
        let number = |name: &str, fallback: f32| -> Result<f32> {
            let value = self
                .machine
                .variables
                .get(name)
                .map(Value::number)
                .transpose()?
                .unwrap_or(fallback);
            ensure!(
                value.is_finite() && (0. ..=16384.).contains(&value),
                "N2System backlog {name}"
            );
            Ok(value)
        };
        let default_x = (self.config.canvas[0] as f32 * 0.10).round();
        let default_y = (self.config.canvas[1] as f32 * 0.15).round();
        let default_pitch = (self.style.size as f32 * 1.5)
            .round()
            .max(self.style.size as f32);
        let x = number("SYSTEM_backlog_position_x", default_x)?;
        let y = number("SYSTEM_backlog_position_y", default_y)?;
        let pitch = number("SYSTEM_backlog_row_interval", default_pitch)? as u32;
        let rows = number("SYSTEM_backlog_row_max", 14.)? as u32;
        let cell = number("SYSTEM_backlog_character_width", self.style.size as f32)? as u32;
        let cols = self.backlog_word_in_row.unwrap_or(26);
        let raw_width = cell.checked_mul(cols).context("N2System backlog width")?;
        let max_width = self.config.canvas[0]
            .saturating_sub(x.max(0.) as u32)
            .max(cell);
        let width = raw_width.min(max_width);
        let height = rows.checked_mul(pitch).context("N2System backlog height")?;
        ensure!(
            width > 0 && width <= 16384 && height > 0 && height <= 16384,
            "N2System backlog extent"
        );
        let id = self.create(
            host,
            current,
            &args.string(0)?,
            Kind::Visual,
            [width as f32, height as f32],
        )?;
        let mut command = self.entity_group(id)?;
        command["layer"]["rect"] = json!([x, y, width, height]);
        command["layer"]["order"] = json!([self.effective_priority(id, args.priority(1)?), 1]);
        self.submit(host, vec![command], vec![])?;
        self.backlogs.insert(
            id,
            Backlog {
                style: self.style.clone(),
                width,
                rows,
                pitch,
                revision: None,
                pending: None,
                layout: None,
                first: None,
            },
        );
        Ok(())
    }

    pub(super) fn update_backlogs(&mut self, host: &mut dyn HostServices) -> Result<()> {
        let ids = self.backlogs.keys().copied().collect::<Vec<_>>();
        for id in ids {
            let backlog = self.backlogs.get_mut(&id).unwrap();
            if let Some(task) = &mut backlog.pending {
                if let Some((revision, layout)) = task.try_take()? {
                    backlog.pending = None;
                    if revision == self.history_revision {
                        backlog.revision = Some(revision);
                        backlog.layout = Some(layout);
                        backlog.first = None;
                    }
                }
            }
            if backlog.revision != Some(self.history_revision) && backlog.pending.is_none() {
                let mut plain = String::new();
                for (text, _, _) in &self.history {
                    plain.push_str(text);
                    ensure!(
                        plain.len() <= 1024 * 1024,
                        "N2System backlog text byte budget"
                    );
                }
                let page = Page {
                    vertical_glyphs: backlog.style.vertical_glyphs,
                    auto_width: false,
                    style: Some(backlog.style.clone()),
                    parts: vec![Part::Text(plain, backlog.style.clone())],
                    bounds: [backlog.width, 32767],
                    spacing: [0, backlog.pitch as i32],
                    margin: [0, 0],
                    shown: 1,
                    disable_animation: true,
                    line_read: true,
                    thread: None,
                    order: 0,
                    revision: self.history_revision,
                };
                let measurement = self.measurement.as_ref().unwrap().clone();
                match self.pool.as_ref().unwrap().spawn(move |cancel| {
                    cancel.check()?;
                    let layout = text::layout(&page, measurement.as_ref())?;
                    cancel.check()?;
                    Ok((page.revision, layout))
                }) {
                    Ok(task) => backlog.pending = Some(task),
                    Err(e) if e.is::<crysirror_tasks::CapacityExceeded>() => {}
                    Err(e) => return Err(e),
                }
            }
            let position = self
                .scrollbars
                .values()
                .find(|b| b.target == Some(id))
                .map_or(1., |bar| bar.track.value);
            let backlog = self.backlogs.get_mut(&id).unwrap();
            let Some(layout) = &backlog.layout else {
                continue;
            };
            // Native positive scroll values move toward the oldest line.
            let total = layout.lines;
            let viewport = LineViewport::select(total, backlog.rows, backlog.pitch, 1. - position)?;
            if backlog.first == Some(viewport.first) {
                continue;
            }
            let mut glyphs = Vec::new();
            for glyph in &layout.glyphs {
                let baseline = glyph["baseline"][1]
                    .as_f64()
                    .context("backlog glyph baseline")? as f32;
                let size = glyph["size"].as_f64().context("backlog glyph size")? as f32;
                let y = baseline - viewport.offset as f32;
                let height = backlog.rows * backlog.pitch;
                if y + size < 0. || y - size > height as f32 {
                    continue;
                }
                let mut glyph = glyph.clone();
                glyph["baseline"][1] = json!(y);
                glyph["crop"] = json!([0., 0., backlog.width, height]);
                glyphs.push(glyph);
            }
            let paint = json!({"kind":"glyph_run","font":backlog.style.font,
                "size":backlog.style.size,"glyphs":glyphs});
            backlog.first = Some(viewport.first);
            self.submit(
                host,
                vec![json!({"op":"set_paint","id":id,"paint":paint})],
                vec![],
            )?;
        }
        Ok(())
    }
}

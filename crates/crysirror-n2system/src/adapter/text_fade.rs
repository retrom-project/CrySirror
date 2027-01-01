// SPDX-License-Identifier: MPL-2.0
//! Native interval/fade/auto policy from DialogueTextAnimation.cs and
//! DialoguePage.cs, NitroSharp 77a93db4. Shared clocks apply retained opacity.
use super::*;
use crysirror_scene::{
    animation::StaggeredFade,
    layer::{GlyphAlphaUpdate, Paint},
};

#[derive(Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum TextFadeLayerOp {
    SetPaint {
        id: u32,
        paint: Paint,
    },
    SetGlyphAlphas {
        id: u32,
        updates: Vec<GlyphAlphaUpdate>,
    },
}

#[derive(Serialize)]
struct TextFadeSubmitBatch<'a> {
    layers: &'a [TextFadeLayerOp],
    ui: [u8; 0],
}

pub(super) struct TextFade {
    pub clock: StaggeredFade,
    pub characters: usize,
    pub auto_since: Option<u64>,
    paint: Paint,
    initial: usize,
    last_ms: u64,
    published_initial: bool,
    published_complete: bool,
    /// Last published `GlyphAlphaUpdate` per faded glyph (`initial..glyphs.len()`)
    /// so incremental frames only transmit the 1..N glyphs whose byte alpha changed.
    last_alphas: Vec<(u8, Option<u8>, Option<u8>, Option<u8>)>,
}
impl N2SystemVm {
    pub(super) fn text_number(&self, name: &str, flag: bool, fallback: f32) -> Result<f32> {
        let map = if flag {
            &self.machine.flags
        } else {
            &self.machine.variables
        };
        let number = map
            .get(name)
            .map(Value::number)
            .transpose()?
            .unwrap_or(fallback);
        ensure!(
            number.is_finite() && number.abs() <= 86_400_000.,
            "N2System text setting {name}"
        );
        Ok(number.max(0.))
    }
    pub(super) fn text_switch(&self, name: &str, fallback: bool) -> Result<bool> {
        Ok(self
            .machine
            .variables
            .get(name)
            .map(Value::truth)
            .transpose()?
            .unwrap_or(fallback))
    }
    pub(super) fn begin_text_fade(
        &mut self,
        host: &mut dyn HostServices,
        id: u32,
        paint: Paint,
        positions: Vec<f32>,
        initial: usize,
        instant: bool,
    ) -> Result<()> {
        let interval = self.text_number("SYSTEM_text_interval", false, 48.)?;
        let speed = self.text_number("SYSTEM_text_speed", true, 200.)?;
        ensure!(initial <= positions.len(), "N2System reveal prefix");
        let start = positions[initial..]
            .iter()
            .copied()
            .fold(f32::INFINITY, f32::min);
        let positions = positions[initial..]
            .iter()
            .map(|p| p - start)
            .collect::<Vec<_>>();
        let characters = positions.iter().copied().fold(0., f32::max).ceil() as usize
            + usize::from(!positions.is_empty());
        let mut clock = StaggeredFade::new(positions, interval, speed)?;
        if instant || speed <= 0. || self.text_switch("SYSTEM_skip", false)? {
            clock.finish();
        }
        self.text_fades.insert(
            id,
            TextFade {
                clock,
                characters,
                auto_since: None,
                paint,
                initial,
                last_ms: host.now_ms(),
                published_initial: false,
                published_complete: false,
                last_alphas: Vec::new(),
            },
        );
        self.sample_text_fades(host)
    }
    pub(super) fn finish_text_fade(&mut self, host: &mut dyn HostServices, id: u32) -> Result<()> {
        if let Some(fade) = self.text_fades.get_mut(&id) {
            fade.clock.finish();
            fade.published_complete = false;
        }
        self.sample_text_fades(host)
    }
    pub(super) fn sample_text_fades(&mut self, host: &mut dyn HostServices) -> Result<()> {
        let now = host.now_ms();
        let mut ops: Vec<TextFadeLayerOp> = Vec::new();
        for (&id, fade) in &mut self.text_fades {
            if fade.published_complete {
                continue;
            }
            fade.clock
                .advance(now.saturating_sub(fade.last_ms) as f32)?;
            fade.last_ms = now;
            if !fade.published_initial {
                let mut paint = fade.paint.clone();
                let Paint::GlyphRun { glyphs, color, .. } = &mut paint else {
                    bail!("N2System fade requires glyph paint");
                };
                fade.clock.apply(glyphs, fade.initial, *color)?;
                fade.last_alphas.clear();
                fade.last_alphas
                    .reserve(glyphs.len().saturating_sub(fade.initial));
                for glyph in &glyphs[fade.initial..] {
                    let a = glyph.color.unwrap_or(*color)[3];
                    let oa = glyph
                        .style
                        .as_ref()
                        .and_then(|s| s.outline.as_ref())
                        .map(|o| o.color[3]);
                    let sa = glyph
                        .style
                        .as_ref()
                        .and_then(|s| s.shadow.as_ref())
                        .map(|s| s.color[3]);
                    let ia = glyph.image.as_ref().map(|i| i.tint[3]);
                    fade.last_alphas.push((a, oa, sa, ia));
                }
                ops.push(TextFadeLayerOp::SetPaint { id, paint });
                fade.published_initial = true;
                fade.published_complete = fade.clock.complete();
                continue;
            }
            let Paint::GlyphRun { glyphs, color, .. } = &fade.paint else {
                bail!("N2System fade requires glyph paint");
            };
            let mut updates = Vec::new();
            for (index, glyph) in glyphs[fade.initial..].iter().enumerate() {
                let opacity = fade.clock.opacity(index).context("validated fade index")?;
                let scale = |a: u8| (f32::from(a) * opacity).round().clamp(0., 255.) as u8;
                let a = scale(glyph.color.unwrap_or(*color)[3]);
                let oa = glyph
                    .style
                    .as_ref()
                    .and_then(|s| s.outline.as_ref())
                    .map(|o| scale(o.color[3]));
                let sa = glyph
                    .style
                    .as_ref()
                    .and_then(|s| s.shadow.as_ref())
                    .map(|s| scale(s.color[3]));
                let ia = glyph.image.as_ref().map(|i| scale(i.tint[3]));
                let next = (a, oa, sa, ia);
                if fade.last_alphas.get(index) != Some(&next) {
                    if let Some(slot) = fade.last_alphas.get_mut(index) {
                        *slot = next;
                    }
                    updates.push(GlyphAlphaUpdate {
                        index: fade.initial + index,
                        alpha: a,
                        outline_alpha: oa,
                        shadow_alpha: sa,
                        image_alpha: ia,
                    });
                }
            }
            if !updates.is_empty() {
                ops.push(TextFadeLayerOp::SetGlyphAlphas { id, updates });
            }
            fade.published_complete = fade.clock.complete();
        }
        if !ops.is_empty() {
            let payload = serde_json::to_vec(&TextFadeSubmitBatch {
                layers: &ops,
                ui: [],
            })?;
            host.submit_engine(self.client, 1, &payload)?;
        }
        Ok(())
    }
}

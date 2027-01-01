// SPDX-License-Identifier: MPL-2.0
//! Captured wait targets and input consumption follow Thread.cs/AudioEntity.cs,
//! NitroSharp 77a93db4 (MIT). Observe completions, never infer them from a PC.
use super::*;
use crysirror_core::service::{MediaPhase, MediaRequest};

impl N2SystemVm {
    pub(super) fn playback_wait_active(
        &self,
        host: &mut dyn HostServices,
        id: u32,
    ) -> Result<bool> {
        if let Some(movie) = self.movies.get(&id) {
            let info = host.media_info(self.client, movie.media_id)?;
            ensure!(
                info.phase != MediaPhase::Failed,
                "N2System waited movie failed"
            );
            return Ok(
                !info.paused && !matches!(info.phase, MediaPhase::Ended | MediaPhase::Stopped)
            );
        }
        if matches!(
            self.entities.nodes.get(&id).map(|e| &e.kind),
            Some(Kind::Sound { .. })
        ) {
            return Ok(host.audio_info(self.client, id)?.is_some_and(|info| {
                info.gain_fade_frames > 0
                    || (!info.looping
                        && info.source_playing
                        && !info.paused
                        && info.transport_active
                        && info.gain != 0.)
            }));
        }
        Ok(false)
    }
    pub(super) fn action_wait_active_local(&self, id: u32, now: u64) -> Result<bool> {
        let Some(entity) = self.entities.nodes.get(&id) else {
            return Ok(false);
        };
        if self.legacy_transitions.contains_key(&id) {
            return Ok(true);
        }
        if let Some(camera) = self.cameras.get(&id) {
            return Ok(camera.active(now));
        }
        if self.cubes.get(&id).is_some_and(|c| c.active(now, &[])) {
            return Ok(true);
        }
        if let Some(blur) = self.blurs.get(&id)
            && blur.active(now)?
        {
            return Ok(true);
        }
        if self.ripples.get(&id).is_some_and(|r| r.active(now)) {
            return Ok(true);
        }
        if self.shakes.contains_key(&id) || self.shades.get(&id).is_some_and(shade::Shade::pending)
        {
            return Ok(true);
        }
        if matches!(entity.kind, Kind::Thread) {
            return Ok(self
                .threads
                .get(&id)
                .is_some_and(|s| !s.thread.halted && s.enabled));
        }
        if matches!(entity.kind, Kind::Sound { .. }) {
            return Ok(self
                .sound_resources
                .get(&id)
                .and_then(|s| s.rate_tween.as_ref())
                .is_some_and(|t| !t.complete(now)));
        }
        if !matches!(entity.kind, Kind::Visual) {
            return Ok(false);
        }
        // Dialogue pages created via LoadText spawn their own root thread; keep
        // WaitAction(page, null) active until that dialogue thread finishes
        // (matching native WaitAction on dialogue boxes like Django's TypeBegin).
        if let Some(thread_id) = self.pages.get(&id).and_then(|page| page.thread)
            && self
                .threads
                .get(&thread_id)
                .is_some_and(|s| !s.thread.halted && s.enabled)
        {
            return Ok(true);
        }
        Ok(self
            .paths
            .get(&id)
            .is_some_and(|t| !t.progress.complete(now))
            || self
                .mask_transitions
                .get(&id)
                .is_some_and(|t| !t.progress.complete(now))
            || self
                .frame_animations
                .get(&id)
                .is_some_and(|t| !t.clock.complete)
            || self
                .text_fades
                .get(&id)
                .is_some_and(|t| !t.clock.complete())
            || self.text_jobs.contains_key(&id)
            || self.text_dirty.contains(&id))
    }
    pub(super) fn action_wait_active_media(
        &self,
        host: &mut dyn HostServices,
        id: u32,
    ) -> Result<bool> {
        let Some(entity) = self.entities.nodes.get(&id) else {
            return Ok(false);
        };
        if matches!(entity.kind, Kind::Sound { .. }) || self.movies.contains_key(&id) {
            return self.playback_wait_active(host, id);
        }
        Ok(false)
    }
    pub(super) fn visual_has_active_motion(
        &self,
        host: &mut dyn HostServices,
        id: u32,
    ) -> Result<bool> {
        if let Some(summary) = self.layer_summary(host, id)?
            && let Some(active) = summary.has_active_motion
        {
            return Ok(active);
        }
        let motion: Json =
            serde_json::from_slice(&host.query_engine(self.client, EngineQuery::LayerMotion(id))?)?;
        Ok(motion["tracks"]
            .as_array()
            .context("N2System action motion receipt")?
            .iter()
            .any(|track| track["complete"] != true))
    }
    pub(super) fn action_wait_active_visual_host(
        &self,
        host: &mut dyn HostServices,
        id: u32,
    ) -> Result<bool> {
        let Some(entity) = self.entities.nodes.get(&id) else {
            return Ok(false);
        };
        if !matches!(entity.kind, Kind::Visual) {
            return Ok(false);
        }
        if self.visual_has_active_motion(host, id)? {
            return Ok(true);
        }
        // Only dialogue pages and backlogs ever own `Paint::GlyphRun`; avoid
        // serializing full `LayerSpec` payloads for ordinary sprites/meshes.
        if !self.pages.contains_key(&id) && !self.backlogs.contains_key(&id) {
            return Ok(false);
        }
        let layer: crysirror_scene::layer::LayerSpec =
            serde_json::from_value(self.layer(host, id)?)?;
        Ok(layer
            .paint
            .glyph_reveal_status()
            .is_some_and(|s| !s.complete))
    }
    pub(super) fn interrupt_movie_wait(
        &mut self,
        host: &mut dyn HostServices,
        input: &mut InputFrame,
    ) -> Result<()> {
        let mask = buttons::MOUSE_LEFT | buttons::MOUSE_RIGHT | buttons::ENTER | buttons::SPACE;
        if input.buttons_pressed & mask == 0 {
            return Ok(());
        }
        for state in self.threads.values() {
            if !state.enabled || state.thread.halted {
                continue;
            }
            let Wait::Audio {
                ids,
                allow_movie_skip,
            } = &state.wait
            else {
                continue;
            };
            let mut active = Vec::new();
            for &id in ids {
                if let Some(movie) = self.movies.get(&id)
                    && self.playback_wait_active(host, id)?
                {
                    active.push(movie.media_id);
                }
            }
            if active.is_empty() {
                continue;
            }
            // A movie consumes its interrupt key even when its caller forbids
            // skipping. It must not also activate a dialogue/choice/menu.
            input.buttons_pressed &= !mask;
            if *allow_movie_skip {
                for media_id in active {
                    host.media_request(self.client, MediaRequest::Stop { id: media_id })?;
                }
            }
            break;
        }
        Ok(())
    }
}

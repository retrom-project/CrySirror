// SPDX-License-Identifier: MPL-2.0
//! ADR 0104 slot checkpoint, stage 2: restore. All fallible work (file decode,
//! validation, module preparation, PNG decoding, lens/ripple/shake table
//! reconstruction) happens off the VM thread before the live world is touched;
//! the commit at the owner boundary then installs the full scene atomically.
use super::checkpoint::{
    SlotCheckpoint, decode_base64, stencil_bitmap_key, stencil_plane_key, tone_backup_key,
};
use super::*;
use crysirror_core::image_processing::{ImageResource, LensTable, RadialPhaseField, RgbaImage};
use crysirror_core::service::MediaRequest;
use crysirror_scene::{
    animation::SteppedAlternation,
    layer::{LayerSpec, MotionStatus},
};

pub(super) struct Restore {
    pub checkpoint: SlotCheckpoint,
    /// Modules named by the checkpoint that the live VM had not loaded.
    pub modules: Vec<(String, Module)>,
    /// Decoded runtime bitmaps keyed by their original checkpoint alias/key.
    pub images: BTreeMap<String, Arc<dyn ImageResource>>,
    /// Precomputed spherical-lens tables for active Lens effects.
    pub lens_tables: BTreeMap<u32, Arc<LensTable>>,
    /// Precomputed radial-phase fields for active Ripple/Spiral effects.
    pub ripple_fields: BTreeMap<u32, Arc<RadialPhaseField>>,
    /// Precomputed stepped-alternation clocks for active Shake drivers.
    pub shake_clocks: BTreeMap<u32, SteppedAlternation>,
}

/// Worker half of `Load(n)`: read and validate the checkpoint, prepare missing
/// modules, decode embedded runtime PNG bitmaps, and rebuild CPU effect tables.
pub(super) fn load_slot(
    client: ClientId,
    storage: Arc<dyn ClientStorage>,
    catalog: Arc<Catalog>,
    config: Config,
    existing: BTreeSet<String>,
    slot: u32,
    cancel: &crysirror_tasks::Cancellation,
) -> Result<Restore> {
    cancel.check()?;
    let path = VfsPath::new(Mount::Save, &format!("n2system-v1/slots/{slot:04}.json"))?;
    ensure!(
        storage.metadata(Mount::Save, path.relative())?.is_some(),
        "N2System save slot {slot} does not exist"
    );
    let checkpoint: SlotCheckpoint = serde_json::from_slice(&storage::read(storage.as_ref(), &path)?)
        .context("N2System slot checkpoint")?;
    checkpoint.validate()?;
    ensure!(checkpoint.slot == slot, "N2System slot checkpoint identity");

    let mut loaded = existing;
    let mut modules = Vec::new();
    for name in &checkpoint.modules {
        if loaded.contains(name) {
            continue;
        }
        for (n, m) in crate::resource::modules(
            storage.clone(),
            catalog.clone(),
            &config.script_root,
            name,
            &config.encoding,
            loaded.clone(),
            cancel,
        )? {
            loaded.insert(n.clone());
            modules.push((n, m));
        }
    }

    let mut images: BTreeMap<String, Arc<dyn ImageResource>> = BTreeMap::new();
    let mut decoded_rgba_bytes: u64 = 0;
    for (key, embedded) in &checkpoint.embedded_images {
        cancel.check()?;
        let expected_rgba = u64::from(embedded.size[0])
            .checked_mul(u64::from(embedded.size[1]))
            .and_then(|p| p.checked_mul(4))
            .context("N2System checkpoint embedded image RGBA size overflow")?;
        decoded_rgba_bytes = decoded_rgba_bytes
            .checked_add(expected_rgba)
            .filter(|&total| total <= super::checkpoint::MAX_EMBEDDED_RGBA_BYTES)
            .with_context(|| {
                format!("N2System checkpoint cumulative embedded RGBA budget exceeded at {key:?}")
            })?;
        ensure!(
            embedded.png_base64.len() <= 32 * 1024 * 1024,
            "N2System checkpoint embedded image base64 size limit for {key:?}"
        );
        let png_bytes = decode_base64(&embedded.png_base64)
            .with_context(|| format!("N2System checkpoint base64 decode for {key:?}"))?;
        let surface = crysirror_image::decode_standard(&png_bytes)
            .with_context(|| format!("N2System checkpoint PNG decode for {key:?}"))?;
        ensure!(
            [surface.width, surface.height] == embedded.size
                && surface.rgba.len() as u64 == expected_rgba,
            "N2System checkpoint embedded image dimension mismatch for {key:?}"
        );
        let resource: Arc<dyn ImageResource> = Arc::new(RgbaImage::new(
            client,
            [surface.width, surface.height],
            Arc::from(surface.rgba),
        )?);
        images.insert(key.clone(), resource);
    }

    let mut lens_tables = BTreeMap::new();
    for (&id, lens_cp) in &checkpoint.lenses {
        cancel.check()?;
        let table = crysirror_image::lens::prepare(
            client,
            lens_cp.size,
            lens_cp.curvature,
            lens_cp.distance,
            &|| cancel.check(),
        )?;
        lens_tables.insert(id, table);
    }

    let mut ripple_fields = BTreeMap::new();
    for (&id, ripple_cp) in &checkpoint.ripples {
        cancel.check()?;
        if !ripple_cp.gpu && matches!(ripple_cp.proc, ripple::Proc::Ripple | ripple::Proc::Spiral) {
            let source = images
                .get(&ripple_cp.original_alias)
                .with_context(|| format!("N2System checkpoint missing ripple source for {id}"))?;
            let field = crysirror_image::radial_phase::prepare(
                client,
                source.size(),
                ripple_cp.field_center,
                &|| cancel.check(),
            )?;
            ripple_fields.insert(id, field);
        }
    }

    let mut shake_clocks = BTreeMap::new();
    for (&id, spec) in &checkpoint.shakes {
        cancel.check()?;
        let clock = SteppedAlternation::new(
            spec.start,
            spec.end,
            spec.frames,
            spec.unit,
            spec.interval,
            spec.easing,
            &|| cancel.check(),
        )?;
        shake_clocks.insert(id, clock);
    }

    Ok(Restore {
        checkpoint,
        modules,
        images,
        lens_tables,
        ripple_fields,
        shake_clocks,
    })
}

fn remap_asset_in_paint(paint: &mut Json, remap: &BTreeMap<String, String>) {
    if let Some(asset) = paint.get("asset").and_then(Json::as_str)
        && let Some(new_path) = remap.get(asset)
    {
        paint["asset"] = json!(new_path);
    }
    if let Some(parts) = paint
        .pointer_mut("/frame/parts")
        .and_then(Json::as_array_mut)
    {
        for part in parts {
            if let Some(tex) = part.get("texture").and_then(Json::as_str)
                && let Some(new_path) = remap.get(tex)
            {
                part["texture"] = json!(new_path);
            }
        }
    }
}

fn remap_layer_assets(layer: &mut Json, remap: &BTreeMap<String, String>) {
    if let Some(paint) = layer.get_mut("paint") {
        remap_asset_in_paint(paint, remap);
    }
    if let Some(filter) = layer.get_mut("filter") {
        if let Some(stencil) = filter.get_mut("stencil")
            && let Some(asset) = stencil.get("asset").and_then(Json::as_str)
            && let Some(new_path) = remap.get(asset)
        {
            stencil["asset"] = json!(new_path);
        }
        if let Some(mask) = filter.get_mut("mask")
            && let Some(asset) = mask.get("asset").and_then(Json::as_str)
            && let Some(new_path) = remap.get(asset)
        {
            mask["asset"] = json!(new_path);
        }
    }
}

impl N2SystemVm {
    fn preflight_restore(&self, restore: &Restore, now: u64) -> Result<()> {
        let cp = &restore.checkpoint;
        cp.validate()?;
        ensure!(
            cp.entry == self.config.entry && cp.canvas == self.config.canvas,
            "N2System slot checkpoint belongs to a different entry/canvas"
        );
        let has = |module: &str, routine: &str| {
            restore
                .modules
                .iter()
                .find(|(n, _)| n == module)
                .map(|(_, m)| m)
                .or_else(|| self.machine.modules.get(module))
                .is_some_and(|m| m.routines.contains_key(routine))
        };
        for name in &cp.modules {
            ensure!(
                self.machine.modules.contains_key(name)
                    || restore.modules.iter().any(|(n, _)| n == name),
                "N2System slot checkpoint module {name} unavailable"
            );
        }
        for thread in &cp.threads {
            thread.wait.restore(now, self.frame)?;
            for frame in thread.thread.frames.iter().chain([&thread.entry]) {
                ensure!(
                    has(&frame.module, &frame.routine),
                    "N2System slot checkpoint routine {}::{} unavailable",
                    frame.module,
                    frame.routine
                );
            }
        }
        for e in &cp.entities {
            serde_json::from_value::<LayerSpec>(e.layer.clone())
                .with_context(|| format!("N2System checkpoint layer of {:?}", e.entity.name))?;
        }
        Ok(())
    }

    /// Owner-boundary commit of a prepared Stage 2 slot restore.
    pub(super) fn apply_restore(
        &mut self,
        host: &mut dyn HostServices,
        restore: Restore,
    ) -> Result<()> {
        let now = host.now_ms();
        self.preflight_restore(&restore, now)?;
        host.append_log(
            self.client,
            &format!(
                "N2System: restoring slot {} checkpoint",
                restore.checkpoint.slot
            ),
        )?;
        let Restore {
            mut checkpoint,
            modules,
            mut images,
            lens_tables,
            mut ripple_fields,
            mut shake_clocks,
        } = restore;

        self.clear_native_world(host)?;
        for (_, state) in std::mem::take(&mut self.threads) {
            self.release_execution(host, state)?;
        }
        for (name, module) in modules {
            self.machine.insert(&name, module)?;
        }
        // Preserve live global `#` flags and read-text marks across `Load(slot)`
        // (they belong to persistent common data `Save(0)`, not per-slot saves)
        // so loading an older slot never rolls back config volumes, newer save
        // metadata, or read history.
        let mut live_flags = std::mem::take(&mut self.machine.flags);
        let live_arrays = self.machine.arrays.reachable(live_flags.values())?;
        let live_read = std::mem::take(&mut self.read_marks);

        // Variables are assigned after module insertion, which seeds routine
        // parameter defaults.
        self.machine.variables = checkpoint.variables;
        self.machine.flags = checkpoint.flags;
        self.machine.arrays = checkpoint.arrays;
        self.machine.merge_common(&mut live_flags, &live_arrays, false)?;
        for (module, blocks) in live_read {
            checkpoint
                .read_marks
                .entry(module)
                .or_default()
                .extend(blocks);
        }

        // Re-publish every embedded runtime image (except special internal keys
        // stored directly as Arc<dyn ImageResource> in stencil_planes / stencil_bitmaps / tone_backups)
        // and build an old_path -> new_path remap table.
        let mut path_remap: BTreeMap<String, String> = BTreeMap::new();
        let mut path_owner: BTreeMap<String, u32> = BTreeMap::new();
        for (&id, path) in &checkpoint.captured_images {
            path_owner.entry(path.clone()).or_insert(id);
        }
        for (&id, paths) in &checkpoint.animation_image_leases {
            for path in paths {
                path_owner.entry(path.clone()).or_insert(id);
            }
        }
        for (&id, path) in &checkpoint.alpha_masks {
            path_owner.entry(path.clone()).or_insert(id);
        }
        for (&id, r) in &checkpoint.ripples {
            if !r.gpu {
                path_owner.entry(r.original_alias.clone()).or_insert(id);
                if let Some(out) = &r.output {
                    path_owner.entry(out.clone()).or_insert(id);
                }
            }
        }
        for (&id, s) in &checkpoint.shades {
            if let Some(orig) = &s.original_alias {
                path_owner.entry(orig.clone()).or_insert(id);
            }
            if let Some(out) = &s.output {
                path_owner.entry(out.clone()).or_insert(id);
            }
        }
        const HOLD_ID: u32 = 0x7fff_0001;
        if let Some(hold) = &checkpoint.video_hold {
            path_owner.entry(hold.clone()).or_insert(HOLD_ID);
        }

        // Extract non-published Arc-only resources first.
        for id in &checkpoint.stencil_plane_ids {
            if let Some(img) = images.remove(&stencil_plane_key(*id)) {
                self.stencil_planes.insert(*id, img);
            }
        }
        for id in &checkpoint.stencil_bitmap_ids {
            if let Some(img) = images.remove(&stencil_bitmap_key(*id)) {
                self.stencil_bitmaps.insert(*id, img);
            }
        }
        for id in &checkpoint.tone_backup_ids {
            if let Some(img) = images.remove(&tone_backup_key(*id)) {
                self.tone_backups.insert(*id, img);
            }
        }

        let mut published_resources: BTreeMap<String, Arc<dyn ImageResource>> = BTreeMap::new();
        for (old_path, resource) in images {
            let owner = path_owner
                .get(&old_path)
                .copied()
                .unwrap_or(checkpoint.main);
            let uploaded = host.publish_image_resource(self.client, owner, resource.clone())?;
            let new_path = uploaded.path.relative().to_owned();
            published_resources.insert(old_path.clone(), resource);
            path_remap.insert(old_path, new_path);
        }

        // Rewrite entity paint & layer asset paths before submitting layers.
        for entry in &mut checkpoint.entities {
            if let Kind::Image { paint, .. } = &mut entry.entity.kind {
                remap_asset_in_paint(paint, &path_remap);
            }
            remap_layer_assets(&mut entry.layer, &path_remap);
        }

        let nodes = checkpoint
            .entities
            .iter()
            .map(|e| e.entity.clone())
            .collect();
        self.entities
            .import(nodes, checkpoint.aliases, checkpoint.next_entity)?;

        // Parents before children, so every put names an existing ancestor.
        let mut order = Vec::with_capacity(checkpoint.entities.len());
        let mut todo = checkpoint
            .entities
            .iter()
            .filter(|e| e.entity.parent.is_none())
            .map(|e| e.entity.id)
            .collect::<Vec<_>>();
        let layers = checkpoint
            .entities
            .iter()
            .map(|e| (e.entity.id, e))
            .collect::<BTreeMap<_, _>>();
        while let Some(id) = todo.pop() {
            order.push(id);
            todo.extend(
                checkpoint
                    .entities
                    .iter()
                    .filter(|e| e.entity.parent == Some(id))
                    .map(|e| e.entity.id),
            );
        }
        ensure!(
            order.len() == checkpoint.entities.len(),
            "N2System slot checkpoint entity cycle"
        );
        let puts = order
            .iter()
            .map(|id| json!({"op":"put","layer":layers[id].layer}))
            .collect::<Vec<_>>();
        self.submit(host, puts, vec![])?;

        // Restore render targets (surfaces) after layers exist.
        if !checkpoint.surfaces.is_empty() {
            let mut rt_ops = Vec::new();
            for (id, mut spec) in checkpoint.surfaces {
                if let Some(init) = &mut spec.initial
                    && let Some(mapped) = path_remap.get(init)
                {
                    *init = mapped.clone();
                }
                rt_ops.push(json!({"op":"create_render_target","id":id,"spec":spec}));
                self.surfaces.insert(id, spec);
            }
            self.submit(host, rt_ops, vec![])?;
        }

        self.main = checkpoint.main;
        for t in checkpoint.threads {
            let mut execution = Execution::new(t.thread);
            execution.entry = t.entry;
            execution.wait = t.wait.restore(now, self.frame)?;
            execution.enabled = t.enabled;
            execution.page = t.page;
            execution.dialog = t.dialog;
            execution.interrupt = t.interrupt;
            execution.retire_when_done = t.retire_when_done;
            execution.destroy_on_done = t.destroy_on_done;
            execution.owned_scenes = t
                .owned_scenes
                .into_iter()
                .filter(|id| self.entities.nodes.contains_key(id))
                .collect();
            self.threads.insert(t.id, execution);
        }
        self.style = checkpoint.style;
        self.style.font = self.resolve_font(&self.style.font)?;
        self.text_dirty = checkpoint.pages.keys().copied().collect();
        self.text_published.clear();
        self.text_jobs.clear();
        self.text_cursor_ends.clear();
        self.wait_icon = None;
        let mut restored_pages = checkpoint.pages;
        for page in restored_pages.values_mut() {
            if let Some(style) = &mut page.style
                && let Some(lib) = &self.fonts
                && !lib.is_loaded(&style.font).unwrap_or(false)
            {
                style.font = self.resolve_font(&style.font)?;
            }
            for part in &mut page.parts {
                match part {
                    crate::text::Part::Text(_, style) | crate::text::Part::Ruby(_, _, style) => {
                        if let Some(lib) = &self.fonts
                            && !lib.is_loaded(&style.font).unwrap_or(false)
                        {
                            style.font = self.resolve_font(&style.font)?;
                        }
                    }
                    _ => {}
                }
            }
        }
        self.pages = restored_pages;
        self.history = checkpoint.history;
        self.history_newline = checkpoint.history_newline;
        self.history_revision = self
            .history_revision
            .checked_add(1)
            .context("backlog revision")?;
        self.read_marks = checkpoint.read_marks;
        self.no_log = checkpoint.no_log;
        self.disused = checkpoint.disused;
        self.voices = checkpoint.voices;
        self.choices = checkpoint
            .choices
            .into_iter()
            .map(|(id, c)| {
                (
                    id,
                    choice::Choice {
                        // The shared widget is registered again by refresh_choices.
                        widget: false,
                        state: c.state,
                        activation: 0,
                        pending_activation: None,
                        next: c.next,
                        disabled: c.disabled,
                        last_widget: None,
                    },
                )
            })
            .collect();

        // Restore scrollbars + re-register UI slider widgets.
        let mut ui_widgets = Vec::new();
        for (id, bar) in checkpoint.scrollbars {
            let z = layers
                .get(&id)
                .and_then(|e| e.layer["order"][0].as_i64())
                .unwrap_or(0) as i32;
            ui_widgets.push(json!({
                "op": "put",
                "widget": {
                    "id": id,
                    "kind": "button",
                    "rect": bar.track.bounds(),
                    "z": z,
                    "interaction_only": true,
                    "keyboard_navigation": false,
                    "keyboard_activation": false,
                    "focus_follows_pointer": true,
                }
            }));
            self.scrollbars.insert(id, bar);
        }
        self.submit(host, vec![], ui_widgets)?;

        // Restore cameras, blurs, cubes, backlogs.
        for (id, cam_cp) in checkpoint.cameras {
            self.cameras.insert(id, camera::Camera::restore(&cam_cp, now)?);
        }
        self.sample_cameras(host)?;

        for (id, blur_cp) in checkpoint.blurs {
            self.blurs.insert(id, blur::Blur::restore(&blur_cp, now)?);
        }

        for (id, cube_cp) in checkpoint.cubes {
            let remapped_faces: Vec<String> = cube_cp
                .face_assets
                .iter()
                .map(|p| path_remap.get(p).cloned().unwrap_or_else(|| p.clone()))
                .collect();
            self.cubes
                .insert(id, cube::Cube::from_cp(&cube_cp, remapped_faces, now)?);
        }

        for (id, mut backlog_cp) in checkpoint.backlogs {
            if let Some(lib) = &self.fonts
                && !lib.is_loaded(&backlog_cp.style.font).unwrap_or(false)
            {
                backlog_cp.style.font = self.resolve_font(&backlog_cp.style.font)?;
            }
            self.backlogs.insert(id, backlog::Backlog::from_cp(backlog_cp));
        }

        // Restore shakes: re-acquire ExternalMotionStamp for each target.
        if !checkpoint.shakes.is_empty() {
            let shake_ids: Vec<u32> = checkpoint.shakes.keys().copied().collect();
            let begin_ops: Vec<Json> = shake_ids
                .iter()
                .map(|&id| json!({"op":"begin_external_motion","id":id,"driver":shake::DRIVER}))
                .collect();
            self.submit(host, begin_ops, vec![])?;
            for (id, spec) in checkpoint.shakes {
                if let Some(mut clock) = shake_clocks.remove(&id) {
                    let status: MotionStatus = serde_json::from_slice(
                        &host.query_engine(self.client, EngineQuery::LayerMotion(id))?,
                    )?;
                    let stamp = status
                        .drivers
                        .into_iter()
                        .find(|s| s.driver == shake::DRIVER)
                        .context("N2System restored shake producer receipt")?
                        .stamp;
                    clock.restart(now.saturating_sub(spec.elapsed_ms) as u32);
                    self.shakes.insert(
                        id,
                        shake::Shake {
                            clock,
                            stamp,
                            started_ms: now.saturating_sub(spec.elapsed_ms),
                            spec,
                        },
                    );
                }
            }
        }

        // Restore Bezier paths & mask transitions.
        for (id, path_cp) in checkpoint.paths {
            self.paths.insert(
                id,
                graphics::PathTrack {
                    segments: path_cp.segments,
                    progress: path_cp.progress.restore(now)?,
                },
            );
        }
        for (id, mask_cp) in checkpoint.mask_transitions {
            self.mask_transitions.insert(
                id,
                graphics::MaskTrack {
                    progress: mask_cp.progress.restore(now)?,
                    asset: mask_cp.asset,
                    feather: mask_cp.feather,
                },
            );
        }

        // Restore alpha masks / stencils / captured images / leases.
        for (id, path) in checkpoint.alpha_masks {
            let mapped = path_remap.get(&path).cloned().unwrap_or(path);
            self.alpha_masks.insert(id, mapped);
        }
        self.stencils = checkpoint.stencils;
        self.rgba_masks = checkpoint.rgba_masks;
        for (id, path) in checkpoint.captured_images {
            let mapped = path_remap.get(&path).cloned().unwrap_or(path);
            self.captured_images.insert(id, mapped);
        }
        for (id, paths) in checkpoint.animation_image_leases {
            let mapped = paths
                .into_iter()
                .map(|p| path_remap.get(&p).cloned().unwrap_or(p))
                .collect();
            self.animation_image_leases.insert(id, mapped);
        }

        // Restore Plain / Color effects, Ripples, Lenses, Particles, Shades, FrameAnimations, Movies.
        for (id, eff) in checkpoint.effects {
            self.effects.insert(
                id,
                graphics::PlainEffect {
                    passive: eff.passive,
                    pending: None,
                    color: eff.color,
                    process: None,
                    rebuild_view: eff.rebuild_view,
                },
            );
        }
        for (id, ripple_cp) in checkpoint.ripples {
            if ripple_cp.gpu {
                self.ripples.insert(
                    id,
                    ripple::Ripple::from_cp(
                        &ripple_cp,
                        None,
                        None,
                        Json::Null,
                        String::new(),
                        None,
                        now,
                    )?,
                );
            } else if let Some(source) = published_resources.get(&ripple_cp.original_alias).cloned()
            {
                let mut original = ripple_cp.original.clone();
                remap_asset_in_paint(&mut original, &path_remap);
                let original_alias = path_remap
                    .get(&ripple_cp.original_alias)
                    .cloned()
                    .unwrap_or_else(|| ripple_cp.original_alias.clone());
                let output = ripple_cp
                    .output
                    .as_ref()
                    .map(|o| path_remap.get(o).cloned().unwrap_or_else(|| o.clone()));
                let field = ripple_fields.remove(&id);
                self.ripples.insert(
                    id,
                    ripple::Ripple::from_cp(
                        &ripple_cp,
                        Some(source),
                        field,
                        original,
                        original_alias,
                        output,
                        now,
                    )?,
                );
            }
        }
        for (id, lens_cp) in checkpoint.lenses {
            if let Some(table) = lens_tables.get(&id).cloned() {
                self.lenses.insert(
                    id,
                    lens::LensEffect {
                        table,
                        size: lens_cp.size,
                        curvature: lens_cp.curvature,
                        distance: lens_cp.distance,
                        capture: None,
                        process: None,
                    },
                );
            }
        }
        for (id, particles_cp) in checkpoint.particles {
            self.particles
                .insert(id, particles::Particles::from_cp(particles_cp));
        }
        for (id, mut anim) in checkpoint.frame_animations {
            for img in anim.images.iter_mut().chain(anim.final_image.iter_mut()) {
                remap_asset_in_paint(&mut img.paint, &path_remap);
            }
            anim.last_ms = now;
            self.frame_animations.insert(id, anim);
        }
        for (id, shade_cp) in checkpoint.shades {
            let mut source_paint = shade_cp.source_paint;
            remap_asset_in_paint(&mut source_paint, &path_remap);
            let original_alias = shade_cp
                .original_alias
                .map(|p| path_remap.get(&p).cloned().unwrap_or(p));
            let output = shade_cp
                .output
                .map(|p| path_remap.get(&p).cloned().unwrap_or(p));
            let input = output
                .as_deref()
                .or_else(|| source_paint.get("asset").and_then(Json::as_str))
                .and_then(|p| host.published_image_resource(self.client, p).ok().flatten())
                .map(crysirror_core::image_processing::ImageInput::Resource);
            self.shades.insert(
                id,
                shade::Shade {
                    source_paint,
                    resource: shade_cp.resource,
                    surface: shade_cp.surface,
                    surface_readback: None,
                    original_alias,
                    source_uv: shade_cp.source_uv,
                    crop_extent: shade_cp.crop_extent,
                    input,
                    preparing: None,
                    pending: None,
                    passes: shade_cp.passes,
                    active_total: 0,
                    active_remaining: 0,
                    active_cropped: None,
                    generation: 1,
                    queued: shade_cp.queued.into(),
                    output,
                },
            );
        }
        for (id, mut movie) in checkpoint.movies {
            let Ok(media_id) = self.alloc_media_id() else {
                log::warn!("N2System restored movie {id} skipped: active movie capacity");
                continue;
            };
            movie.media_id = media_id;
            let request = if movie.alpha {
                MediaRequest::PlayAlpha {
                    id: media_id,
                    asset: movie.source.clone(),
                    looping: movie.looping,
                    audio: true,
                    gain: movie.gain,
                }
            } else {
                MediaRequest::Play {
                    id: media_id,
                    asset: movie.source.clone(),
                    looping: movie.looping,
                    audio: true,
                    gain: movie.gain,
                }
            };
            if let Ok(surface) = host.media_request(self.client, request) {
                let path = surface.relative().to_owned();
                movie.surface = path.clone();
                self.submit(
                    host,
                    vec![json!({"op":"set_paint","id":id,"paint":{"kind":"image","asset":path}})],
                    vec![],
                )?;
                self.movies.insert(id, movie);
            } else {
                self.free_media_id(media_id);
            }
        }

        // Restore metadata, shortcuts, display flags, and video hold layer.
        self.framed_images = checkpoint.framed_images;
        self.bitmap_formats = checkpoint.bitmap_formats;
        self.shortcuts = checkpoint.shortcuts;
        if self.shortcuts.is_empty() && !self.system_ini_shortcuts.is_empty() {
            self.shortcuts = self.system_ini_shortcuts.clone();
        }
        self.named_shortcuts.clear();
        for (&mask, path) in &self.shortcuts {
            if let Some((name, _)) = buttons::NAMES.iter().find(|(_, m)| *m == mask) {
                self.named_shortcuts.insert((*name).to_owned(), path.clone());
            }
        }
        self.hidden_for_text = checkpoint.hidden_for_text;
        self.interrupt = checkpoint.interrupt;
        self.interrupt_roots.clear();
        self.fullscreen = checkpoint.fullscreen;
        if let Some(old_hold) = checkpoint.video_hold {
            let hold_path = path_remap.get(&old_hold).cloned().unwrap_or(old_hold);
            self.submit(
                host,
                vec![json!({"op":"put","layer":{"id":HOLD_ID,"order":[i32::MAX,i32::MAX],"rect":[0,0,self.config.canvas[0],self.config.canvas[1]],"paint":{"kind":"image","asset":hold_path}}})],
                vec![],
            )?;
            self.video_hold = Some(hold_path);
        }

        for (id, s) in checkpoint.sounds {
            // Handles and metadata are acquired again on first use.
            self.sound_resources.insert(
                id,
                media::SoundResource {
                    pan: s.pan,
                    rate: s.rate,
                    position_ms: s.position_ms,
                    loop_region: s.loop_region,
                    echo: s.echo,
                    stereo_effect: s.stereo_effect,
                    ..Default::default()
                },
            );
        }
        // Guarantee every restored `Kind::Sound` entity (including dialogue
        // `<VOICE>` channels that were created without an explicit SoundCp)
        // has a side-table `SoundResource` entry so `sound_ready` never fails.
        let voice_channels: BTreeSet<u32> = self.voices.values().copied().collect();
        for entity in self.entities.nodes.values() {
            if matches!(entity.kind, Kind::Sound { .. }) {
                self.sound_resources.entry(entity.id).or_default();
            }
        }
        // Only auto-restart non-voice playing sounds (BGM / looping SE / active
        // script sounds); one-shot `<VOICE>` channels should not replay stale
        // finished voice lines when loading a slot.
        self.restore_sounds = self
            .entities
            .nodes
            .values()
            .filter(|e| {
                matches!(e.kind, Kind::Sound { playing: true, .. })
                    && !voice_channels.contains(&e.id)
                    && !e.name.starts_with("\u{1f}voice:")
            })
            .map(|e| e.id)
            .collect();
        Ok(())
    }

    /// Restart sounds that were playing when the slot was written, once their
    /// decoder metadata is ready.
    pub(super) fn update_restored_sounds(&mut self, host: &mut dyn HostServices) -> Result<()> {
        let mut pending = Vec::new();
        for (ticket, paused) in std::mem::take(&mut self.restored_audio) {
            let info = host.audio_preparation(self.client, ticket)?;
            match info.phase {
                AudioPreparePhase::Pending => pending.push((ticket, paused)),
                AudioPreparePhase::Ready => {
                    self.connect_sound_effects(host, info.channel, paused)?;
                    host.release_audio(self.client, ticket)?;
                }
                AudioPreparePhase::Failed => {
                    host.release_audio(self.client, ticket)?;
                    log::warn!(
                        "N2System restored audio preparation failed: {}",
                        info.error.unwrap_or_default()
                    );
                }
            }
        }
        self.restored_audio = pending;
        let mut scratch = None;
        for id in std::mem::take(&mut self.restore_sounds) {
            if !self.entities.nodes.contains_key(&id) {
                continue;
            }
            match self.sound_ready(host, id) {
                Ok(false) => {
                    self.restore_sounds.push(id);
                    continue;
                }
                Ok(true) => {}
                Err(err) => {
                    log::warn!("N2System restored sound {id} unavailable, skipping: {err:#}");
                    continue;
                }
            }
            let state = scratch.get_or_insert_with(|| {
                Execution::new(Thread {
                    frames: vec![vm::Frame {
                        module: String::new(),
                        routine: String::new(),
                        pc: 0,
                        base: 0,
                        result: false,
                    }],
                    ..Default::default()
                })
            });
            if let Err(err) = self.play_sound(host, state, id) {
                log::warn!("N2System restored sound {id} play failed, skipping: {err:#}");
            }
        }
        if let Some(mut state) = scratch {
            // Transfer preparation ownership to the VM before dropping the
            // temporary execution. Early release would cancel the new voices.
            self.restored_audio.extend(
                state
                    .audio
                    .drain(..)
                    .map(|ticket| (ticket, state.dsp_paused.remove(&ticket))),
            );
            self.release_execution(host, state)?;
        }
        Ok(())
    }
}

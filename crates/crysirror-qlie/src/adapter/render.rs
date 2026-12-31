//! Native resource traversal and key/event policy. Output consists of engine
//! Layer/Ui operations and reader-backed Media/Audio requests. No pixels are
//! composed here; nested ABMPs retain their scene hierarchy.
use super::*;
use crysirror_core::service::{
    AudioParameters, AudioPreparePhase, AudioRequest, EncodedAudio, EngineQuery, MediaRequest,
    MediaSourceOptions, PcmBus,
};
use std::sync::atomic::{AtomicU64, Ordering};

/// Immutable hit coverage admitted by every object of this process. Native
/// collision data is one synchronous table per process, so a per-object
/// ceiling let N full-screen buttons multiply the real footprint (audit D4).
static HIT_COVERAGE_BYTES: AtomicU64 = AtomicU64::new(0);
const HIT_COVERAGE_BUDGET: u64 = 128 * 1024 * 1024;

fn hit_coverage_bytes() -> u64 {
    HIT_COVERAGE_BYTES.load(Ordering::Acquire)
}
/// Admit one coverage plane into the process-wide budget. A rejected plane
/// consumes nothing; the failure names the budget.
pub(super) fn reserve_hit_coverage(bytes: usize) -> Result<()> {
    let bytes = u64::try_from(bytes).context("QLIE hit coverage plane size")?;
    let mut used = HIT_COVERAGE_BYTES.load(Ordering::Acquire);
    loop {
        let total = used
            .checked_add(bytes)
            .context("QLIE hit coverage total overflow")?;
        ensure!(
            total <= HIT_COVERAGE_BUDGET,
            "QLIE hit coverage budget: {total} bytes over {HIT_COVERAGE_BUDGET}"
        );
        match HIT_COVERAGE_BYTES.compare_exchange_weak(
            used,
            total,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => return Ok(()),
            Err(actual) => used = actual,
        }
    }
}
/// Return a plane to the process-wide budget (object retirement or source
/// replacement). Saturating: a double release must not wrap the counter.
pub(super) fn release_hit_coverage(bytes: usize) {
    let bytes = bytes as u64;
    let _ = HIT_COVERAGE_BYTES.try_update(Ordering::AcqRel, Ordering::Acquire, |used| {
        Some(used.saturating_sub(bytes))
    });
}

pub(super) struct DrawImage {
    key: String,
    job: Option<crysirror_core::image_processing::ImageJob>,
    image: Option<UploadedImage>,
    used: bool,
}
pub(super) fn release_draw_images(
    h: &mut dyn HostServices,
    client: ClientId,
    o: &Object,
) -> Result<()> {
    for image in o
        .draw_images
        .values()
        .filter_map(|state| state.image.as_ref())
    {
        h.release_image_resource(client, image.path.relative())?;
    }
    Ok(())
}
/// Canvas-space pose record shared by `?p` and `?p4`. A native reader observes
/// the pose the VM holds for this frame; the engine's applied node is one
/// frame behind it, so both queries answer from this record instead of
/// re-reading the last applied `Layer()` (audit A5: one space, one time point).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ObjectPose {
    position: [i32; 3],
}
impl ObjectPose {
    pub(super) fn of(object: &Object) -> Self {
        Self {
            position: object.position,
        }
    }
    /// Native `?p`: x, y and the object priority kept in the third slot.
    pub(super) fn position_query(self) -> [i32; 3] {
        self.position
    }
    /// Native `?p4`: x, y, z, scale x/y/z (percent), rotation x/y/z
    /// (degrees) and priority. The adapter objects carry no separate
    /// scale/rotation state — those live in the ABMP tracks — so the middle
    /// slots answer the identity pose.
    pub(super) fn p4_query(self) -> [i32; 10] {
        [
            self.position[0],
            self.position[1],
            0,
            100,
            100,
            100,
            0,
            0,
            0,
            self.position[2],
        ]
    }
}
type CachedLayerFrame = (
    [f32; 4],
    crysirror_scene::layer::SpriteTransform,
    Option<u32>,
);
fn quad_bits(quad: [[f32; 2]; 4]) -> [[u32; 2]; 4] {
    quad.map(|p| [p[0].to_bits(), p[1].to_bits()])
}

fn default_layer_spec(
    parent: Option<u32>,
    rect: [f32; 4],
    paint: crysirror_scene::layer::Paint,
) -> crysirror_scene::layer::LayerSpec {
    crysirror_scene::layer::LayerSpec {
        pose_copies: None,
        clock_paused: false,
        id: 0,
        parent,
        rect,
        paint,
        transform: crysirror_scene::layer::SpriteTransform::default(),
        order: [0, 0],
        tie_order: None,
        clip: None,
        viewport_clip: None,
        source_crop: None,
        opacity: 255,
        visible: true,
        blend: crysirror_scene::layer::Blend::Normal,
        uv: None,
        sampling: crysirror_scene::layer::ImageSampling::default(),
        filter: None,
    }
}

fn default_widget_spec(
    id: u32,
    parent: u32,
    rect: [f32; 4],
    z: i32,
    kind: crysirror_scene::ui::WidgetKind,
    visible: bool,
    enabled: bool,
) -> crysirror_scene::ui::WidgetSpec {
    crysirror_scene::ui::WidgetSpec {
        bitmap: None,
        key_events: Vec::new(),
        key_event_scope: false,
        slider_axis: crysirror_scene::ui::SliderAxis::Horizontal,
        slider_inset: [0., 0.],
        slider_keyboard: true,
        keyboard_navigation: true,
        keyboard_activation: true,
        id,
        parent: Some(parent),
        rect,
        kind,
        flow: crysirror_scene::ui::Flow::Absolute,
        padding: 0,
        gap: 0,
        z,
        hit_mask: None,
        visible,
        enabled,
        interaction_only: true,
        keyboard_focusable: true,
        focus_follows_pointer: false,
        clip_children: false,
        modal: false,
        color: [52, 66, 88, 255],
        text: String::new(),
        max_length: 1024,
        multiline: false,
        read_only: false,
        password: false,
        no_wrap: false,
        scroll_lines: 0,
        activate_on_press: false,
        font: None,
        text_color: [245, 245, 245, 255],
        text_inset: [6, 4],
        text_size: 18,
        on_activate: Vec::new(),
        value: 0.,
    }
}

fn ordered_state_eq(
    a: &crysirror_scene::layer::ordered_state::Command,
    b: &crysirror_scene::layer::ordered_state::Command,
) -> bool {
    use crysirror_scene::layer::ordered_state::Command as C;
    match (a, b) {
        (C::Reset, C::Reset) | (C::Pop, C::Pop) => true,
        (C::Push { state: a }, C::Push { state: b }) => {
            a.translation == b.translation
                && a.scale == b.scale
                && a.rotation == b.rotation
                && a.pivot == b.pivot
                && a.tint == b.tint
                && a.add == b.add
                && a.blend == b.blend
                && a.linear == b.linear
        }
        _ => false,
    }
}

fn legacy_mesh_spec_eq(
    a: &crysirror_scene::legacy_mesh::Spec,
    b: &crysirror_scene::legacy_mesh::Spec,
) -> bool {
    Arc::ptr_eq(&a.model, &b.model)
        && a.object == b.object
        && a.morph_object == b.morph_object
        && a.morph_weight == b.morph_weight
        && a.basis == b.basis
        && a.post_transform == b.post_transform
        && a.culling == b.culling
        && a.view_origin == b.view_origin
        && a.light_direction == b.light_direction
        && a.uv_offset == b.uv_offset
        && a.uv_bounds == b.uv_bounds
        && a.tint == b.tint
        && a.add == b.add
        && a.blend_override == b.blend_override
        && a.sampling_override == b.sampling_override
        && a.textures == b.textures
        && a.ignore_coverage == b.ignore_coverage
}

fn paint_eq(
    a: &crysirror_scene::layer::Paint,
    b: &crysirror_scene::layer::Paint,
) -> bool {
    use crysirror_scene::layer::Paint as P;
    match (a, b) {
        (P::Image { asset: a1, tint: t1 }, P::Image { asset: a2, tint: t2 }) => {
            a1 == a2 && t1 == t2
        }
        (P::Solid { color: c1 }, P::Solid { color: c2 }) => c1 == c2,
        (P::Group { tint: t1, add: a1 }, P::Group { tint: t2, add: a2 }) => t1 == t2 && a1 == a2,
        (
            P::GlyphView {
                source: s1,
                offset: o1,
                range: r1,
                raster_size: rs1,
            },
            P::GlyphView {
                source: s2,
                offset: o2,
                range: r2,
                raster_size: rs2,
            },
        ) => s1 == s2 && o1 == o2 && r1 == r2 && rs1 == rs2,
        (P::CoverageReset { value: v1 }, P::CoverageReset { value: v2 }) => v1 == v2,
        (P::CoverageWrite { paint: p1 }, P::CoverageWrite { paint: p2 }) => paint_eq(p1, p2),
        (P::OrderedState { command: c1 }, P::OrderedState { command: c2 }) => {
            ordered_state_eq(c1, c2)
        }
        (P::LegacyMesh { spec: s1 }, P::LegacyMesh { spec: s2 }) => legacy_mesh_spec_eq(s1, s2),
        (P::Snapshot { size: s1, layers: l1 }, P::Snapshot { size: s2, layers: l2 }) => {
            s1 == s2 && Arc::ptr_eq(l1, l2)
        }
        _ => false,
    }
}

fn layer_spec_eq(
    a: &crysirror_scene::layer::LayerSpec,
    b: &crysirror_scene::layer::LayerSpec,
) -> bool {
    a.id == b.id
        && a.parent == b.parent
        && a.rect == b.rect
        && a.order == b.order
        && a.tie_order == b.tie_order
        && a.opacity == b.opacity
        && a.visible == b.visible
        && a.blend == b.blend
        && a.uv == b.uv
        && a.sampling == b.sampling
        && a.clip == b.clip
        && a.viewport_clip == b.viewport_clip
        && a.source_crop == b.source_crop
        && a.clock_paused == b.clock_paused
        && a.transform == b.transform
        && a.filter == b.filter
        && a.pose_copies.is_none()
        && b.pose_copies.is_none()
        && paint_eq(&a.paint, &b.paint)
}

enum CollisionEntry {
    Rect([[f32; 2]; 4]),
    Image(String, [[f32; 2]; 4]),
}

struct Traversal<'a> {
    host: &'a mut dyn HostServices,
    client: ClientId,
    /// Object id owning this traversal (named collision-layer failures).
    object_id: &'a str,
    object: &'a mut Object,
    ids: &'a mut BTreeSet<u32>,
    next_layer: &'a mut u32,
    next_image: &'a mut u32,
    commands: &'a mut Vec<crysirror_scene::layer::LayerCommand>,
    layer_frames: &'a mut BTreeMap<u32, CachedLayerFrame>,
    hierarchy_frames: BTreeMap<u32, crysirror_scene::projection::HierarchyFrame>,
    hit_mask_planes: &'a mut BTreeMap<String, crysirror_scene::ui::WidgetHitMask>,
    hit_mask_plane_bytes: &'a mut usize,
    hit_mask_plane_order: &'a mut std::collections::VecDeque<String>,
    active: usize,
    canvas: [u32; 2],
    random: &'a mut animation_clock::RandomTable,
    pool: &'a TaskPool,
    audio_level: i32,
    message_alpha: [u8; 4],
    matte: Option<crysirror_scene::layer::LayerMask>,
    collision_pending: bool,
    collision_entries: Vec<CollisionEntry>,
    collision_keys: Vec<(String, [[u32; 2]; 4])>,
    collision_sources: Vec<String>,
    direct_sample: bool,
    instance_scope: usize,
    paused: bool,
    priority:f32,
    coverage_write:bool,
    inherited_blend: Option<u8>,
    collect_collision: bool,
    tie_order_base: u64,
    root_aliases: &'a [(String, String)],
}
impl Traversal<'_> {
    fn insert_hit_mask_plane(
        &mut self,
        source: String,
        plane: crysirror_scene::ui::WidgetHitMask,
    ) {
        let bytes = plane.coverage.len();
        if let Some(old) = self.hit_mask_planes.remove(&source) {
            *self.hit_mask_plane_bytes = self
                .hit_mask_plane_bytes
                .saturating_sub(old.coverage.len());
            release_hit_coverage(old.coverage.len());
        }
        self.hit_mask_planes.insert(source.clone(), plane);
        *self.hit_mask_plane_bytes += bytes;
        self.hit_mask_plane_order.retain(|existing| existing != &source);
        self.hit_mask_plane_order.push_back(source);
        while *self.hit_mask_plane_bytes > super::visual::HIT_MASK_CACHE_BYTES
            && self.hit_mask_plane_order.len() > 1
        {
            let Some(oldest) = self.hit_mask_plane_order.pop_front() else {
                break;
            };
            if let Some(old) = self.hit_mask_planes.remove(&oldest) {
                *self.hit_mask_plane_bytes = self
                    .hit_mask_plane_bytes
                    .saturating_sub(old.coverage.len());
                release_hit_coverage(old.coverage.len());
            }
        }
    }
    fn collision_frame(&mut self, parent:u32) -> Result<crysirror_scene::projection::HierarchyFrame> {
        if let Some(cached) = self.hierarchy_frames.get(&parent) {
            return Ok(cached.clone());
        }
        let mut nodes=Vec::new();
        let mut next=Some(parent);
        let mut seen=BTreeSet::new();
        while let Some(id)=next {
            ensure!(seen.insert(id) && seen.len()<=64, "QLIE collision ancestor hierarchy");
            if let Some(node)=self.object.published_children.iter().flatten()
                .find(|node|node.id==id) {
                nodes.push((node.rect,node.transform.clone()));
                next=node.parent;
            } else if let Some((rect, transform, parent_id)) = self.layer_frames.get(&id) {
                nodes.push((*rect, transform.clone()));
                next = *parent_id;
            } else {
                //`null` is the engine's "not applied" answer. A collision
                //ancestor that is still being created this frame is tolerated
                //by its caller; a genuinely absent one is a named failure.
                let queried:Option<serde_json::Value>=serde_json::from_slice(
                    &self.host.query_engine(self.client,EngineQuery::Layer(id))?)?;
                let node=required_layer(queried,self.object_id,self.object.asset.as_deref().unwrap_or(""))?;
                let rect:[f32;4]=serde_json::from_value(node["rect"].clone()).with_context(||format!("QLIE collision ancestor {id} of {:?}: {node}",self.object.asset))?;
                let transform=if node["transform"].is_null(){Default::default()}
                    else{serde_json::from_value::<crysirror_scene::layer::SpriteTransform>(node["transform"].clone())?};
                next=node["parent"].as_u64().map(u32::try_from).transpose()?;
                self.layer_frames.insert(id, (rect, transform.clone(), next));
                nodes.push((rect,transform));
            }
        }
        let mut frame=crysirror_scene::projection::HierarchyFrame::default();
        for (rect,transform) in nodes.iter().rev(){frame.push(transform,[rect[0],rect[1]])?;}
        self.hierarchy_frames.insert(parent, frame.clone());
        Ok(frame)
    }
    fn collision_quad(&mut self,parent:u32,sample:&animation::Sample,size:[f32;2],pivot:[f32;3],scale:[f32;2]) -> Result<Option<[[f32;2];4]>> {
        let frame=self.collision_frame(parent)?;
        let transform=collider_transform(sample,pivot,scale);
        Ok(sprite_quad(&frame,&transform,
            [sample.position[0]-pivot[0],sample.position[1]-pivot[1]],
            [size[0],size[1]],self.canvas.map(|value|value as f32)))
    }
    fn blend_mode(&self,sample:&animation::Sample)->u8 {
        if let Some(v) = self
            .object
            .properties
            .get("native_bm")
            .and_then(|v| v.first())
            .and_then(|v| v.integer().ok())
        {
            return v as u8;
        }
        if sample.native_blend & 0x7f != 0 {
            sample.native_blend
        } else {
            self.inherited_blend.unwrap_or(sample.native_blend)
        }
    }
    fn sampling(&self,sample:&animation::Sample)->u8 {
        //54640C's mosaic raster selects its integer source texels regardless
        //of the ordinary texture-filter selector.
        if sample.kind==22{return 1;}
        let mode=property_int(self.object,"tf",0)as u8;
        if mode==0 {sample.native_sampling}else{mode}
    }
    fn layer(
        &mut self,
        mut spec: crysirror_scene::layer::LayerSpec,
        order_major: f32,
        order_minor: i32,
    ) -> Result<u32> {
        use crysirror_scene::layer::{ImageSampling, LayerCommand, LayerFilter, Paint};
        ensure!(self.active < 2048, "QLIE live animation layer budget");
        if self.object.children.len() <= self.active {
            ensure!(*self.next_layer < 0x10000000, "QLIE layer IDs exhausted");
            self.object.children.push(*self.next_layer);
            *self.next_layer += 1;
        }
        if let Some(rgb) = self.object.colour {
            if let Paint::Image { tint, .. } = &mut spec.paint {
                for i in 0..3 {
                    tint[i] = (u32::from(tint[i]) * u32::from(rgb[i]) / 255) as u8;
                }
            } else {
                let filter = spec.filter.get_or_insert_with(LayerFilter::default);
                for i in 0..3 {
                    filter.multiply[i] *= f32::from(rgb[i]) / 255.;
                }
            }
        }
        if let Some(blend) = self.object.properties.get("native_bm").and_then(|v| v.first()) {
            spec.blend = animation::blend(blend.integer()? as u8);
        }
        //569388 quantizes only after native single-precision addition. Its
        //negative branch truncates then subtracts one, including exact negative
        //integers; parent layers carry geometry without a sorting fence.
        let priority = self.priority + order_major;
        spec.order = [queue_integer(priority)?, order_minor];
        if self.coverage_write
            && !matches!(
                spec.paint,
                Paint::Group { .. }
                    | Paint::OrderedState { .. }
                    | Paint::CoverageReset { .. }
                    | Paint::CoverageWrite { .. }
            )
        {
            spec.paint = Paint::CoverageWrite {
                paint: Box::new(spec.paint),
            };
        }
        if !matches!(
            spec.paint,
            Paint::Image { .. }
                | Paint::LegacyMesh { .. }
                | Paint::ProjectedMesh { .. }
                | Paint::CoverageWrite { .. }
        ) {
            //Logical carriers and solid fills do not sample a texture.
            spec.sampling = ImageSampling::default();
        }
        let id = self.object.children[self.active];
        spec.id = id;
        spec.tie_order = Some(self.tie_order_base | self.active as u64);
        ensure!(
            crysirror_scene::layer::rect_valid(spec.rect),
            "QLIE animation geometry {:?}, resource {:?}, motion {}, node {id}",
            spec.rect,
            self.object.asset,
            self.object.motion
        );
        if self.object.published_children.len() <= self.active {
            self.object.published_children.push(None);
        }
        let unchanged = self.object.published_children[self.active]
            .as_ref()
            .is_some_and(|prev| layer_spec_eq(prev, &spec));
        if !unchanged {
            self.commands.push(LayerCommand::Put {
                layer: spec.clone(),
            });
            self.commands.push(LayerCommand::SetDepth { id, depth: None });
            self.object.published_children[self.active] = Some(spec);
            self.hierarchy_frames.clear();
        }
        self.active += 1;
        Ok(id)
    }
    fn dual_image(
        &mut self,
        bundle: &resources::Bundle,
        motion: usize,
        track: usize,
        sample: &animation::Sample,
        primary: &UploadedImage,
    ) -> Result<Option<UploadedImage>> {
        use crysirror_core::image_processing::{ImageInput, ImageProcessState};
        use crysirror_image::{
            dual_texture::{DualTextureByte128, DualTextureMode},
            effects::ImageEffect,
        };
        let amount = sample.mask_progress.clamp(0., 255.) as u8;
        let token = (
            bundle
                .id
                .wrapping_add(self.instance_scope.wrapping_mul(4096)),
            motion,
            track,
        );
        if amount == 0 {
            return Ok(Some(primary.clone()));
        }
        let Some(member) = usize::try_from(sample.mask)
            .ok()
            .and_then(|i| bundle.images.get(i))
        else {
            return Ok(None);
        };
        ensure!(self.object.message.is_none()||!member_message_surface(member),
            "QLIE dual secondary glyph surface requires an engine raster view");
        let Some(second) = self
            .object
            .images
            .get(member.slot)
            .and_then(Option::as_ref)
            .cloned()
        else {
            return Ok(None);
        };
        let second_virtual = std::array::from_fn::<_, 2, _>(|i| {
            member.metadata["virtual_size"][i]
                .as_u64()
                .filter(|n| *n > 0)
                .unwrap_or(u64::from(second.size[i])) as f32
        });
        let primary_member = usize::try_from(sample.image)
            .ok()
            .and_then(|i| bundle.images.get(i))
            .context("QLIE dual primary member")?;
        let primary_virtual = std::array::from_fn::<_, 2, _>(|i| {
            primary_member.metadata["virtual_size"][i]
                .as_u64()
                .filter(|n| *n > 0)
                .unwrap_or(u64::from(primary.size[i])) as f32
        });
        let primary_crop = source_rect(sample.primary_rect, primary_virtual);
        if primary_crop[2] <= 0. || primary_crop[3] <= 0. {
            return Ok(None);
        }
        let primary_rect = Some([
            primary_crop[0] * primary.size[0] as f32 / primary_virtual[0],
            primary_crop[1] * primary.size[1] as f32 / primary_virtual[1],
            primary_crop[2] * primary.size[0] as f32 / primary_virtual[0],
            primary_crop[3] * primary.size[1] as f32 / primary_virtual[1],
        ]);
        let secondary_rect = if sample.secondary_rect == [0.; 4] {
            None
        } else {
            let crop = source_rect(sample.secondary_rect, second_virtual);
            Some([
                crop[0] * second.size[0] as f32 / second_virtual[0],
                crop[1] * second.size[1] as f32 / second_virtual[1],
                crop[2] * second.size[0] as f32 / second_virtual[0],
                crop[3] * second.size[1] as f32 / second_virtual[1],
            ])
        };
        let spec = DualTextureByte128 {
            mode: match sample.kind {
                9 if amount == 255 => DualTextureMode::Replace,
                9 => DualTextureMode::Crossfade,
                11 => DualTextureMode::BlueAlpha,
                24 => DualTextureMode::AlphaWeighted,
                _ => unreachable!(),
            },
            amount,
            primary_rect,
            secondary_rect,
            linear: matches!(self.sampling(sample),2|3),
        };
        let key = serde_json::to_string(&json!([
            primary.path.relative(),
            second.path.relative(),
            spec
        ]))?;
        if !self.object.draw_images.contains_key(&token) {
            ensure!(
                self.object.draw_images.len() < 2048,
                "QLIE dual texture node budget"
            );
            self.object.draw_images.insert(
                token,
                DrawImage {
                    key: String::new(),
                    job: None,
                    image: None,
                    used: true,
                },
            );
        }
        let state = self.object.draw_images.get_mut(&token).unwrap();
        state.used = true;
        if state.key != key {
            // Dropping the previous job cancels its worker and prevents an
            // obsolete animation generation publishing into this node.
            state.job = None;
            let first = self
                .host
                .published_image_resource(self.client, primary.path.relative())?
                .context("QLIE dual primary immutable resource")?;
            let second = self
                .host
                .published_image_resource(self.client, second.path.relative())?
                .context("QLIE dual secondary immutable resource")?;
            let input = ImageInput::Raster {
                destination: Box::new(ImageInput::Resource(first)),
                source: Box::new(ImageInput::Resource(second)),
            };
            let effects = serde_json::to_vec(&[ImageEffect::DualTexture { spec }])?;
            state.job = Some(
                self.host
                    .image_metadata(self.client)?
                    .begin_process(input, effects.into())?,
            );
            state.key = key;
        }
        if let Some(job) = &mut state.job {
            match job.poll()? {
                ImageProcessState::Pending => {}
                ImageProcessState::Failed(error) => bail!("QLIE ABMP dual texture: {error}"),
                ImageProcessState::Ready(resource) => {
                    *self.next_image = self
                        .next_image
                        .checked_add(1)
                        .context("QLIE dual texture publication ID")?;
                    let image = self.host.publish_image_resource(
                        self.client,
                        *self.next_image,
                        resource,
                    )?;
                    if let Some(old) = state.image.replace(image) {
                        self.host
                            .release_image_resource(self.client, old.path.relative())?;
                    }
                    state.job = None;
                }
            }
        }
        // A pending generation retains only its last completed immutable
        // result; it never aliases a mutable worker buffer or foreign frame.
        Ok(state.image.clone())
    }
    fn particles(
        &mut self,
        bundle: &resources::Bundle,
        sample: &animation::Sample,
        parent: u32,
        depth: usize,
    ) -> Result<()> {
        let Some(member) = usize::try_from(sample.image)
            .ok()
            .and_then(|i| bundle.images.get(i))
        else {
            return Ok(());
        };
        let image = self
            .object
            .images
            .get(member.slot)
            .and_then(Option::as_ref)
            .cloned();
        let nested = member.nested.as_deref();
        if nested.is_none() && image.is_none() {
            return Ok(());
        }
        let n = std::array::from_fn::<_, 8, _>(|i| {
            sample.particle_legacy[i] + sample.particle_extra[i]
        });
        let spec = crysirror_image::procedural_instances::NoiseVolume {
            shape: if sample.kind == 21 {
                crysirror_image::procedural_instances::NoiseVolumeShape::Sphere { pi: 3.14159265 }
            } else {
                crysirror_image::procedural_instances::NoiseVolumeShape::Box
            },
            count: n[0].max(0.),
            seed: (sample.mask_power + sample.particle_extra[3]).round() as i64 as u16,
            cells: (n[2].round() as u32).max(1),
            phase: [n[4] / 100., n[5] / 100., n[6] / 100.],
            extent: [sample.scale[0], sample.scale[1], sample.scale_z],
            soft_edge: n[1].max(0.) / 100.,
            timeline: [sample.seek as i64, sample.seek_end as i64],
            motions: nested.map_or(1, |b| b.animation.motions.len().max(1) as u32),
        };
        let instances = spec.sample(self.random.words())?;
        let anchor = [
            sample.scale[0] * sample.anchor[0] / 100.,
            sample.scale[1] * sample.anchor[1] / 100.,
            sample.scale_z * sample.anchor_z / 100.,
        ];
        let mut root_spec = default_layer_spec(
            Some(parent),
            [
                sample.position[0] - anchor[0],
                sample.position[1] - anchor[1],
                1.,
                1.,
            ],
            crysirror_scene::layer::Paint::Group {
                tint: [255; 4],
                add: [0.; 3],
            },
        );
        root_spec.transform = crysirror_scene::layer::SpriteTransform {
            z: sample.z - anchor[2],
            pivot_x: anchor[0],
            pivot_y: anchor[1],
            pivot_z: anchor[2],
            rotate: sample.rotation.to_radians(),
            rotate_x: -sample.rotation_xy[0].to_radians(),
            rotate_y: -sample.rotation_xy[1].to_radians(),
            ..Default::default()
        };
        let root = self.layer(root_spec, 0., 0)?;
        let logical = nested
            .map(|b| b.animation.size.map(|n| n as f32))
            .or_else(|| image.as_ref().map(|i| i.size.map(|n| n as f32)))
            .unwrap();
        let virtual_size = std::array::from_fn::<_, 2, _>(|i| {
            member.metadata["virtual_size"][i]
                .as_u64()
                .filter(|n| *n > 0)
                .map(|n| n as f32)
                .unwrap_or(logical[i])
        });
        let factor = 1. + n[7] / 100.;
        let scale = std::array::from_fn::<_, 2, _>(|i| {
            if logical[i] > 0. {
                virtual_size[i] / logical[i] * factor
            } else {
                factor
            }
        });
        let node_blend = animation::blend(self.blend_mode(sample));
        let node_sampling = crysirror_scene::layer::ImageSampling {
            profile: crysirror_scene::layer::ImageSampleProfile::StoredByte128,
            linear: matches!(self.sampling(sample), 2 | 3),
            ..Default::default()
        };
        for (ordinal, instance) in instances.into_iter().enumerate() {
            if instance.opacity == 0 {
                continue;
            }
            let mut tint = sample.tint.map(|v| v.clamp(0., 255.) as u8);
            tint[3] = (u16::from(tint[3]) * u16::from(instance.opacity) / 255) as u8;
            let paint = if let Some(image) = &image {
                crysirror_scene::layer::Paint::Image {
                    asset: image.path.relative().to_owned(),
                    tint,
                }
            } else {
                crysirror_scene::layer::Paint::Group {
                    tint: [tint[0], tint[1], tint[2], 255],
                    add: sample.add,
                }
            };
            let filter = crysirror_scene::layer::LayerFilter {
                add: sample.add,
                multiply: if nested.is_some() {
                    [
                        f32::from(tint[0]) / 255.,
                        f32::from(tint[1]) / 255.,
                        f32::from(tint[2]) / 255.,
                    ]
                } else {
                    [1., 1., 1.]
                },
                ..Default::default()
            };
            let mut node_spec = default_layer_spec(
                Some(root),
                [
                    instance.position[0] - virtual_size[0] * 0.5,
                    instance.position[1] - virtual_size[1] * 0.5,
                    logical[0].max(1.),
                    logical[1].max(1.),
                ],
                paint,
            );
            node_spec.opacity = if nested.is_some() { tint[3] } else { 255 };
            node_spec.blend = node_blend;
            node_spec.sampling = node_sampling;
            if filter != crysirror_scene::layer::LayerFilter::default() {
                node_spec.filter = Some(filter);
            }
            node_spec.transform = crysirror_scene::layer::SpriteTransform {
                z: instance.position[2],
                scale_x: scale[0],
                scale_y: scale[1],
                ..Default::default()
            };
            let node = self.layer(node_spec, sample.order, 0)?;
            if let Some(child) = nested {
                let previous = self.direct_sample;
                let previous_scope = self.instance_scope;
                let previous_priority=self.priority;
                let previous_blend = self.inherited_blend;
                let parent_mode = self.blend_mode(sample);
                if parent_mode & 0x7f != 0 {
                    self.inherited_blend = Some(parent_mode);
                }
                self.priority+=sample.order;
                self.instance_scope = previous_scope
                    .checked_mul(1024)
                    .and_then(|scope| scope.checked_add(ordinal + 1))
                    .context("QLIE particle instance scope")?;
                self.direct_sample = true;
                let result = self.bundle(
                    child,
                    instance.time.max(0) as u64,
                    node,
                    instance.motion as usize,
                    depth + 1,
                );
                self.direct_sample = previous;
                self.instance_scope = previous_scope;
                self.priority=previous_priority;
                self.inherited_blend = previous_blend;
                result?;
            }
        }
        Ok(())
    }
    fn event(
        &mut self,
        bundle: &resources::Bundle,
        track: &animation::Track,
        track_index: usize,
        time: u64,
        cycle: u64,
        motion: usize,
        values: &animation::Values,
    ) -> Result<()> {
        let Some(index) = track
            .frames
            .partition_point(|k| k[0] as u64 <= time)
            .checked_sub(1)
        else {
            return Ok(());
        };
        let key = &track.frames[index];
        let next = track.frames.get(index + 1).unwrap_or(key);
        let value = |field: usize| -> Result<i32> {
            Ok(values
                .number(key[field], time, key[0] as u64, next[0] as u64)?
                .round() as i32)
        };
        let event = key[52];
        if !matches!(event, 8 | 11) || !track.enabled {
            return Ok(());
        }
        let token = (bundle.id, motion, track_index);
        if self.object.events.get(&token) == Some(&(index, cycle)) {
            return Ok(());
        }
        self.object.events.insert(token, (index, cycle));
        ensure!(
            self.object.events.len() <= 4096,
            "QLIE animation event history budget"
        );
        if event == 11 {
            // TABMP 5A13AC adds Value1 to the animation's base channel and
            // dispatches the sound-stop callback. It must also cancel a
            // still-preparing start, otherwise it can sound after this stop.
            ensure!(
                (0..32).contains(&value(53)?),
                "QLIE animation stop channel offset"
            );
            let channel = 0x30000000 + self.object.layer * 32 + value(53)? as u32;
            let pending: Vec<_> = self
                .object
                .audio_tickets
                .iter()
                .filter_map(|(&ticket, &owner)| (owner == channel).then_some(ticket))
                .collect();
            for ticket in pending {
                self.host.release_audio(self.client, ticket)?;
                self.object.audio_tickets.remove(&ticket);
            }
            self.host.submit_audio(
                self.client,
                AudioRequest::Stop {
                    channel,
                    fade_ms: 0.,
                },
            )?;
            self.object.audio_channels.remove(&channel);
            return Ok(());
        }
        let sound = usize::try_from(value(53)?)?;
        let Some(sound) = bundle.sounds.get(sound).filter(|s| !s.bytes.is_empty()) else {
            return Ok(());
        };
        let gain = if value(54)? == 0 {
            1.
        } else {
            value(54)? as f32 / 256.
        };
        ensure!(
            (0..32).contains(&value(56)?),
            "QLIE animation sound channel offset"
        );
        let channel = 0x30000000 + self.object.layer * 32 + value(56)? as u32;
        let pending: Vec<_> = self
            .object
            .audio_tickets
            .iter()
            .filter_map(|(&ticket, &owner)| (owner == channel).then_some(ticket))
            .collect();
        for ticket in pending {
            self.host.release_audio(self.client, ticket)?;
            self.object.audio_tickets.remove(&ticket);
        }
        // ImageLib retains its native volume-group number (5D1E20).
        let native_bus = self
            .object
            .properties
            .get("vtn")
            .and_then(|v| v.first())
            .map(Value::integer)
            .transpose()?
            .unwrap_or(2);
        let (group, bus) = match native_bus {
            0 => (0, PcmBus::Music),
            1 => (1, PcmBus::Voice),
            2 => (2, PcmBus::Sfx),
            3 => (3, PcmBus::Ui),
            4 => (4, PcmBus::Ambient),
            _ => bail!("unsupported QLIE animation sound type {native_bus}"),
        };
        let mix_group = super::objects::ensure_audio_mix_group(self.host, self.client, group)?;
        let ticket = self.host.begin_audio(
            self.client,
            AudioRequest::PlayResident {
                channel,
                source: EncodedAudio {
                    bytes: sound.bytes.clone(),
                    frame_limit: None,
                },
                intro: None,
                parameters: AudioParameters {
                    bus,
                    mix_group: Some(mix_group),
                    gain: gain * self.object.gain,
                    looping: value(55)? != 0,
                    ..Default::default()
                },
            },
        )?;
        self.object.audio_tickets.insert(ticket, channel);
        self.object.audio_channels.insert(channel);
        Ok(())
    }
    fn bundle(
        &mut self,
        bundle: &resources::Bundle,
        time: u64,
        parent: u32,
        motion_index: usize,
        depth: usize,
    ) -> Result<()> {
        ensure!(depth < 8, "QLIE animation hierarchy depth");
        if bundle.animation.motions.is_empty() {
            return Ok(());
        }
        let motion_index = if motion_index < bundle.animation.motions.len() {
            motion_index
        } else {
            0
        };
        let mut external = bundle.animation.external;
        for (index, value) in external.iter_mut().enumerate() {
            if let Some(argument) = self
                .object
                .properties
                .get(&format!("exv/{index}"))
                .and_then(|a| a.first())
            {
                *value = match argument {
                    Value::Int(n) => *n as f32,
                    _ => animation::resolve_external(
                        &argument.text(),
                        &bundle.animation.external_aliases,
                        self.root_aliases,
                        0.,
                    ),
                };
            }
            *value *= bundle.animation.external_scale[index];
        }
        let values = animation::Values {
            external,
            elapsed: time,
            size: bundle.animation.size,
            canvas: self.canvas,
        };
        ensure!(
            self.object.animation_clocks.len() < 4096
                || self.object.animation_clocks.contains_key(&bundle.id),
            "QLIE animation clock budget"
        );
        let frame = if self.direct_sample {
            let motion = bundle
                .animation
                .motions
                .get(motion_index)
                .context("QLIE particle selected motion")?;
            animation_clock::Frame {
                motion: motion_index,
                tracks: motion.layers.iter().map(|_| (time, 0)).collect(),
                enabled: Vec::new(),
            }
        } else {
            let clock = self.object.animation_clocks.entry(bundle.id).or_default();
            if self.paused {
                if let Some(frame) = clock.frozen_frame(motion_index) {
                    frame
                } else {
                    clock.advance(
                        bundle,
                        motion_index,
                        time,
                        &values,
                        &self.object.skip_flags,
                        &self.object.jump_targets,
                        self.random,
                        self.audio_level,
                    )?
                }
            } else {
                clock.advance(
                    bundle,
                    motion_index,
                    time,
                    &values,
                    &self.object.skip_flags,
                    &self.object.jump_targets,
                    self.random,
                    self.audio_level,
                )?
            }
        };
        let motion_index = frame.motion;
        if depth == 0 {
            if !self.direct_sample {
                self.object.animation_clocks.get_mut(&bundle.id)
                    .context("QLIE published animation clock missing")?
                    .accept_published_motion();
            }
            self.object.motion = motion_index;
        }
        let motion = bundle
            .animation
            .motions
            .get(motion_index)
            .with_context(|| format!("QLIE ABMP motion {motion_index}"))?;
        let draw_root = parent;
        let mut common: Vec<animation::Sample> = Vec::new();
        for (track_index, track) in motion.layers.iter().enumerate() {
            let (local, cycle) = frame.tracks[track_index];
            if !self.direct_sample && !self.paused {
                self.event(
                    bundle,
                    track,
                    track_index,
                    local,
                    cycle,
                    motion_index,
                    &values,
                )?;
            }
            let Some(mut sample) = animation::sample(track, local, &values, self.random)? else {
                continue;
            };
            //5A7BA4 consumes the global message-opacity bank only for the
            //native opt-in track tags, rather than dimming every scene image.
            let tag = track.name.to_ascii_lowercase();
            if tag.starts_with("*m") {
                for marker in ["*message", "*mesalpha"] {
                    if tag.contains(marker) {
                        sample.tint[3] =
                            (sample.tint[3] * f32::from(self.message_alpha[0]) / 255.).trunc();
                    }
                }
            }
            // TABMP's common-key stack adds positions/angles and multiplies
            // scales/colour before constructing the draw matrix (5BD9DC).
            // A scene parent per common track would rotate translations twice.
            if let Some(previous) = common.last() {
                for i in 0..2 {
                    sample.position[i] += previous.position[i];
                    sample.scale[i] *= previous.scale[i] / 100.;
                }
                sample.z += previous.z;
                sample.scale_z *= previous.scale_z / 100.;
                for i in 0..2 {
                    sample.rotation_xy[i] += previous.rotation_xy[i];
                }
                sample.rotation += previous.rotation;
                for i in 0..4 {
                    sample.tint[i] = sample.tint[i] * previous.tint[i] / 255.;
                }
                for i in 0..3 {
                    sample.add[i] = (sample.add[i] + previous.add[i]).min(1.);
                }
                sample.seek = sample.seek.saturating_add(previous.seek);
            }
            //5A3FD0 sends channel1 and3 through the same native common-key
            //stack sampler; channel2 pops that state before ordinary drawing.
            if matches!(track.channel, 1 | 3) {
                ensure!(common.len() < 32, "QLIE common-key stack budget");
                common.push(sample);
                continue;
            }
            if track.channel == 2 {
                common.pop();
            }
            //59DEC0 initializes renderer+3276 from track+45. 5A7BA4
            //samples the native key/common stack first, then skips disabled
            //draw records. In particular the Frame JPEG in the window/choice
            //animations belongs to a disabled editor helper track; drawing it
            //covers the actual scene and dialogue. Its clock still advances.
            //`lv` overrides +3276 for this clock's motion.
            if !frame
                .enabled
                .get(track_index)
                .copied()
                .flatten()
                .unwrap_or(track.enabled)
            {
                continue;
            }
            if sample.kind == 12 {
                //5A5D40 emits queue6 with literal255. Its globally sorted
                //position resets the client coverage plane, even across objects.
                self.layer(
                    default_layer_spec(
                        Some(draw_root),
                        [0., 0., 1., 1.],
                        crysirror_scene::layer::Paint::CoverageReset { value: 255 },
                    ),
                    sample.order,
                    if matches!(sample.native_depth, 0 | 4) { 0 } else { 128000 },
                )?;
                continue;
            }
            if sample.kind == 0 {
                continue;
            }
            if sample.kind == 5 {
                // 568D70 requests native dirty-strip refresh. CrySirror's
                // presentation submits the complete retained frame, so there
                // is no native dirty-strip cache to invalidate or preserve.
                continue;
            }
            if sample.kind == 6 {
                if !self.collect_collision {
                    continue;
                }
                //5A4740 emits a unit collision quad through the same complete
                //ancestor transform as drawing, including rotated/nested views.
                let Some(quad)=self.collision_quad(parent,&sample,[1.,1.],
                    [sample.anchor[0]/100.,sample.anchor[1]/100.,0.],sample.scale)? else {continue};
                ensure!(self.collision_entries.len()<256,"QLIE collision region budget");
                self.collision_entries.push(CollisionEntry::Rect(quad));
                self.collision_keys.push(("rect".to_owned(), quad_bits(quad)));
                self.collision_sources.push("rect".into());
                continue;
            }
            if sample.kind == 8 {
                if !self.collect_collision {
                    continue;
                }
                //5A4C04 draws only in the editor. In player mode5A48B8
                //registers image coverage in the native collision table.
                let Some(member) = usize::try_from(sample.image)
                    .ok()
                    .and_then(|i| bundle.images.get(i))
                else {
                    continue;
                };
                let Some(image) = self.object.images.get(member.slot).and_then(Option::as_ref).cloned()
                else {
                    continue;
                };
                let offset = member_offset(member)?;
                let reference = std::array::from_fn::<_, 2, _>(|i| {
                    member.metadata["virtual_size"][i]
                        .as_u64()
                        .filter(|v| *v > 0)
                        .unwrap_or(u64::from(image.size[i])) as f32
                });
                let Some(quad)=self.collision_quad(parent,&sample,image.size.map(|value|value as f32),[
                    reference[0]*sample.anchor[0]/100.+offset[0],
                    reference[1]*sample.anchor[1]/100.+offset[1], -offset[2],
                ],[sample.scale[0]/100.,sample.scale[1]/100.])? else {continue};
                let source = image.path.relative().to_owned();
                let key = (source.clone(), quad_bits(quad));
                if !self.hit_mask_planes.contains_key(&source)
                    && !self.object.hit_mask_sources.contains_key(&source)
                {
                    if self.object.hit_mask_job.is_none() {
                        let image = self.host.published_image_resource(self.client, &source)?
                            .context("QLIE collision image lease absent")?;
                        let size = image.size();
                        //Only source alpha extraction runs on the worker. The
                        //task key excludes animated geometry, so continuous
                        //movement cannot cancel every admitted completion.
                        self.object.hit_mask_job = Some((source.clone(), self.pool.spawn(move |cancel| {
                            crysirror_scene::ui::WidgetHitMask::from_rgba_channels(
                                size, size, &image.rgba(),
                                crysirror_scene::ui::hit_mask::CoverageChannel::Alpha,
                                1, &|| cancel.check(),
                            )
                        })?));
                    }
                    let Some(mask) = self.object.hit_mask_job.as_mut().unwrap().1.try_take()? else {
                        //A complete native table is synchronous; an unready
                        //source publishes nothing this frame (fail-closed).
                        self.collision_pending = true;
                        continue;
                    };
                    let (owner, _) = self.object.hit_mask_job.take().unwrap();
                    let coverage_bytes = mask.coverage.len();
                    reserve_hit_coverage(coverage_bytes)?;
                    if coverage_bytes > super::visual::HIT_MASK_CACHE_BYTES / 2 {
                        self.object.hit_mask_sources.insert(owner, mask);
                    } else {
                        self.insert_hit_mask_plane(owner, mask);
                    }
                }
                if self.hit_mask_planes.contains_key(&source) {
                    if self
                        .hit_mask_plane_order
                        .back()
                        .is_none_or(|back| back != &source)
                    {
                        self.hit_mask_plane_order
                            .retain(|existing| existing != &source);
                        self.hit_mask_plane_order.push_back(source.clone());
                    }
                } else if !self.object.hit_mask_sources.contains_key(&source) {
                    //Finish an already admitted source before requesting
                    //the latest image. Never publish a different image's
                    //coverage as this draw's successful collision result.
                    self.collision_pending = true;
                    continue;
                }
                ensure!(self.collision_entries.len()<256,"QLIE collision region budget");
                self.collision_entries.push(CollisionEntry::Image(source.clone(), quad));
                self.collision_keys.push(key);
                self.collision_sources.push(source);
                continue;
            }
            if matches!(sample.kind, 15 | 16 | 17) {
                use crysirror_scene::layer::ordered_state::{Command,State};
                let mode=self.blend_mode(&sample);
                let command=match sample.kind {
                    15=>Command::Reset,17=>Command::Pop,
                    _=>Command::Push{state:State{
                        translation:[sample.position[0],sample.position[1],sample.z],
                        scale:[sample.scale[0]/100.,sample.scale[1]/100.,sample.scale_z/100.],
                        rotation:sample.rotation.to_radians(),pivot:[self.canvas[0]as f32*0.5,self.canvas[1]as f32*0.5,1000.],
                        tint:sample.tint.map(|v|v.clamp(0.,255.)as u8),
                        add:sample.add.map(|v|(v*255.).clamp(0.,255.)as u8),
                        blend:if mode&0x7f==0{None}else{Some(animation::blend(mode))},
                        linear:match self.sampling(&sample){1|4=>Some(false),2|3=>Some(true),_=>None},
                    }},
                };
                //567A34 applies these after the complete queue is sorted,
                //including records belonging to other image objects.
                self.layer(
                    default_layer_spec(
                        Some(draw_root),
                        [0., 0., 1., 1.],
                        crysirror_scene::layer::Paint::OrderedState { command },
                    ),
                    sample.order,
                    if matches!(sample.native_depth, 0 | 4) { 0 } else { 128000 },
                )?;
                continue;
            }
            let draw_parent = draw_root;
            if matches!(sample.kind, 20 | 21) {
                self.particles(bundle, &sample, draw_parent, depth)?;
                continue;
            }
            ensure!(
                matches!(
                    sample.kind,
                    1 | 2 | 3 | 4 | 7 | 9 | 10 | 11 | 13 | 14 | 18 | 19 | 22 | 23 | 24
                ),
                "unsupported QLIE ABMP drawing kind {}",
                sample.kind
            );
            let mut tint = sample.tint.map(|v| v.clamp(0., 255.) as u8);
            if matches!(sample.kind,18|19) {
                let Some(member)=usize::try_from(sample.image).ok().and_then(|i|bundle.images.get(i))else{continue};
                //5A64DC requires the original model member, never a bitmap or
                //a nested ABMP. Resource workers own import and legacy upgrade.
                let Some(model)=member.scene_model.as_ref()else{continue};
                let selected=sample.model_object;
                if selected<0 {continue}
                //5753AC delegates to43EE40's checked TList index. The
                //native profile has no implicit white material for index-1.
                //Only actually selected faces are inspected: hidden objects
                //and an invalid selection do not execute the material getter.
                let objects:Vec<_>=if selected==255{model.objects.iter().filter(|o|o.visible).collect()}else{
                    model.objects.get(selected as usize).into_iter().collect()
                };
                for object in objects {
                    let object=if sample.kind==19&&selected!=255&&f64::from(sample.model_morph_weight)>0.99999 {
                        model.objects.get(sample.model_morph_object as usize).filter(|target|
                            !std::ptr::eq(*target,object)&&target.vertices.len()==object.vertices.len()&&target.faces.len()==object.faces.len()).unwrap_or(object)
                    }else{object};
                    ensure!(object.faces.iter().all(|face|face.material>=0),"QLIE native model selected a face without a material");
                }
                let add=sample.add.map(|v|(v.min(1.)*255.)as u8);
                let spec=crysirror_scene::legacy_mesh::Spec {
                    model:model.clone(),
                    object:if selected==255{None}else{Some(selected as u32)},
                    //57A6B8 passes no morph target when source selects all.
                    morph_object:(sample.kind==19&&selected!=255).then_some(sample.model_morph_object as u32),
                    morph_weight:if sample.kind==19{sample.model_morph_weight}else{0.},
                    // Both legacy (1000 - z) and v1.1 (-(z - 1000) + 1000 in
                    // the model vertex transform) reflect Z identically to 2D
                    // ABMP geometry. CrySirror's layer hierarchy already lives
                    // in that post-reflection screen Z space (root z=1000,
                    // child z=+sample.z, negated X/Y rotations), so conjugating
                    // the native [1,-1,1] basis by Z reflection ([1,-1,-1])
                    // lands directly in screen Z space without a second flip.
                    basis:[1.,-1.,-1.],view_origin:Some([self.canvas[0]as f32*0.5,self.canvas[1]as f32*0.5,0.]),
                    post_transform:None,
                    culling:true,
                    light_direction:Some([model.scene.light_direction[0],-model.scene.light_direction[1],-model.scene.light_direction[2]]),
                    uv_offset:[sample.primary_rect[0]/100.,sample.primary_rect[1]/100.],
                    //539638 clamps vertices before raster interpolation.
                    uv_bounds:Some([0.,0.,1.,1.]),
                    tint,add,
                    blend_override:if self.blend_mode(&sample)&0x7f==0{None}else{Some(animation::blend(self.blend_mode(&sample)))},
                    sampling_override:match self.sampling(&sample) {1|4=>Some(false),2|3=>Some(true),_=>None},
                    textures:(0..model.materials.len()).map(|index|bundle.images.get(index+1)
                        .and_then(|m|self.object.images.get(m.slot)).and_then(Option::as_ref)
                        .map(|image|image.path.relative().to_owned())).collect(),
                    ignore_coverage:false,
                };
                let offset=member_offset(member)?;
                let mut mesh_spec = default_layer_spec(
                    Some(draw_parent),
                    [sample.position[0] - offset[0], sample.position[1] - offset[1], 1., 1.],
                    crysirror_scene::layer::Paint::LegacyMesh { spec: Arc::new(spec) },
                );
                mesh_spec.sampling = crysirror_scene::layer::ImageSampling {
                    profile: crysirror_scene::layer::ImageSampleProfile::StoredByte128,
                    ..Default::default()
                };
                mesh_spec.transform = crysirror_scene::layer::SpriteTransform {
                    geometry_order: geometry_order(&sample, false),
                    pivot_x: offset[0],
                    pivot_y: offset[1],
                    pivot_z: -offset[2],
                    z: sample.z + offset[2],
                    scale_x: sample.scale[0] / 100.,
                    scale_y: sample.scale[1] / 100.,
                    scale_z: sample.scale_z / 100.,
                    rotate_x: -sample.rotation_xy[0].to_radians(),
                    rotate_y: -sample.rotation_xy[1].to_radians(),
                    rotate: sample.rotation.to_radians(),
                    ..Default::default()
                };
                self.layer(mesh_spec, sample.order, 0)?;
                continue;
            }
            let mut nested = None;
            let mut image_offset = [0.; 3];
            let mut reference_z = 0.;
            let mut virtual_depth=0.;
            let mut virtual_size = None;
            let mut text_surface = false;
            let mut raster_text_surface = false;
            let mut snapshot_view = false;
            let mut view_uv: Option<[f32; 4]> = None;
            let mut direct_view_uv=false;
            let (mut paint, size) = if matches!(sample.kind, 1 | 14) {
                // A unit quad keeps zero, negative and very large native fill
                // dimensions in the shared transform instead of invalid bounds.
                (crysirror_scene::layer::Paint::Solid { color: tint }, [1., 1.])
            } else {
                let Some(member) = usize::try_from(sample.image)
                    .ok()
                    .and_then(|i| bundle.images.get(i))
                else {
                    continue;
                };
                //Native3/4/7/13 dispatch nested animations explicitly. The
                //other image packet paths require a bitmap (member+200) and
                //emit no pixels when only a child animation is installed.
                if member.nested.is_some()&&!matches!(sample.kind,3|4|7|13){continue;}
                if sample.kind == 7 && member.nested.is_none() {
                    //5A6234 is the explicit nested-animation form. With no
                    //ABMP member it emits nothing, unlike image kind4/13.
                    continue;
                }
                if self
                    .object
                    .properties
                    .contains_key(&format!("empty_slot/{}", member.slot))
                {
                    continue;
                }
                image_offset = member_offset(member)?;

                let extent = [
                    member.metadata["virtual_size"][0].as_u64().unwrap_or(0),
                    member.metadata["virtual_size"][1].as_u64().unwrap_or(0),
                ];
                virtual_depth=member.metadata["virtual_size"][2].as_u64().unwrap_or(0)as f32;
                if extent[0] > 0 || extent[1] > 0 {
                    ensure!(
                        extent.iter().all(|v| *v <= 8192),
                        "QLIE image virtual extent"
                    );
                    virtual_size = Some([extent[0] as f32, extent[1] as f32]);
                }
                let message_binding = member.metadata["native_name"]
                    .as_str()
                    .unwrap_or("")
                    .split('*')
                    .skip(1)
                    .any(|part| {
                        let mut fields = part.split(',');
                        let name = fields.next().unwrap_or("");
                        //5A3B28 resolves both attributes through the same
                        //four imported-image slots. TMessageLib's constructor
                        //69D02C publishes its text bitmap specifically in0.
                        //Other indices retain their actual archive image when
                        //no corresponding external image has been installed.
                        (name.eq_ignore_ascii_case("messurface")
                            || name.eq_ignore_ascii_case("extimage"))
                            && fields
                                .next()
                                .and_then(crate::expression::parse_integer)
                                .unwrap_or(0)
                                == 0
                    });
                //ABMP resource attributes mesalpha/extalpha bind a chosen
                //global opacity slot, independently of the track-name gate.
                for attribute in member.metadata["native_name"]
                    .as_str()
                    .unwrap_or("")
                    .split('*')
                    .skip(1)
                {
                    let mut fields = attribute.split(',');
                    if fields.next().is_some_and(|tag| {
                        tag.eq_ignore_ascii_case("mesalpha") || tag.eq_ignore_ascii_case("extalpha")
                    }) {
                        let index = fields
                            .next()
                            .and_then(|v| crate::expression::parse_integer(v))
                            .unwrap_or(0);
                        if (0..4).contains(&index) {
                            tint[3] = (u32::from(tint[3])
                                * u32::from(self.message_alpha[index as usize])
                                / 255) as u8;
                        }
                    }
                }
                if let Some(view) = self.object.capture_views.get(&member.slot) {
                    snapshot_view = true;
                    view_uv = if view["uv"].is_null() {
                        None
                    } else {
                        Some(serde_json::from_value(view["uv"].clone())?)
                    };
                    (
                        serde_json::from_value::<crysirror_scene::layer::Paint>(
                            view["paint"].clone(),
                        )?,
                        [self.canvas[0] as f32, self.canvas[1] as f32],
                    )
                } else if message_binding && self.object.message.is_some() {
                    // TMessageLib registers its reusable text surface as
                    // imported image 0; *MesSurface is the native binding
                    // (5A3B28). Keep the text as an engine GlyphRun under the
                    // sampled animation node, replacing the editor placeholder.
                    let message=self.object.message.as_ref().unwrap();
                    if !message.created {continue;}
                    let extent=message.surface_size();
                    let amount=sample.mask_progress.clamp(0.,255.)as u8;
                    if sample.kind==9&&amount==255 {
                        //5A5514's endpoint replaces primary RGBA with the
                        //mapped secondary. It does not sample primary glyphs.
                        let Some(second)=usize::try_from(sample.mask).ok().and_then(|i|bundle.images.get(i))else{continue};
                        ensure!(!member_message_surface(second),"QLIE glyph-surface secondary replacement requires an engine raster view");
                        let Some(image)=self.object.images.get(second.slot).and_then(Option::as_ref)else{continue};
                        let reference=std::array::from_fn(|i|second.metadata["virtual_size"][i].as_u64().filter(|v|*v>0).unwrap_or(u64::from(image.size[i]))as f32);
                        let crop=source_rect(sample.secondary_rect,reference);
                        ensure!(crop[2]>0.&&crop[3]>0.,"QLIE glyph-surface replacement requires a nonempty secondary sample view");
                        view_uv=Some([crop[0]/reference[0],crop[1]/reference[1],(crop[0]+crop[2])/reference[0],(crop[1]+crop[3])/reference[1]]);
                        direct_view_uv=true;
                        (
                            crysirror_scene::layer::Paint::Image {
                                asset: image.path.relative().to_owned(),
                                tint,
                            },
                            extent,
                        )
                    }else{
                        //Imported text remains one engine-owned reveal source.
                        //Dual-texture blending still reads two decoded bitmaps
                        //on the image worker; spatial rule masks, mattes and
                        //mosaic distortion request an engine raster view of the
                        //complete glyph surface via GlyphView::raster_size.
                        ensure!(!matches!(sample.kind,9|11|24)||amount==0,"QLIE glyph-surface dual drawing requires an engine raster view (kind {})",sample.kind);
                        let needs_raster = (sample.kind == 10
                            && sample.mask_progress > 0.
                            && sample.mask_progress < 255.)
                            || (sample.kind == 22 && extent.iter().any(|v| *v > 1.))
                            || self.matte.is_some();
                        text_surface = true;
                        if needs_raster {
                            let raster = [
                                extent[0].ceil().max(1.) as u32,
                                extent[1].ceil().max(1.) as u32,
                            ];
                            ensure!(
                                raster.iter().all(|v| (1..=8192).contains(v)),
                                "QLIE glyph-surface raster extent {raster:?}"
                            );
                            raster_text_surface = true;
                            (
                                crysirror_scene::layer::Paint::GlyphView {
                                    source: message.layer,
                                    offset: [0., 0.],
                                    range: None,
                                    raster_size: Some(raster),
                                },
                                extent,
                            )
                        } else {
                            (
                                crysirror_scene::layer::Paint::GlyphView {
                                    source: message.layer,
                                    offset: [0., 0.],
                                    range: None,
                                    raster_size: None,
                                },
                                extent,
                            )
                        }
                    }
                } else if let Some(child) = &member.nested {
                    nested = Some(child.as_ref());
                    reference_z=child.animation.depth as f32;
                    (
                        crysirror_scene::layer::Paint::Group {
                            tint: [255; 4],
                            add: [0.; 3],
                        },
                        [
                            child.animation.size[0] as f32,
                            child.animation.size[1] as f32,
                        ],
                    )
                } else if member.is_video() {
                    if !self.object.embedded_media.contains_key(&member.slot) {
                        let id = (0..1024)
                            .find(|n| !self.ids.contains(n))
                            .context("QLIE media IDs exhausted")?;
                        let path = self.host.media_reader(
                            self.client,
                            id,
                            Arc::new(resources::Memory(member.bytes.clone())),
                            MediaSourceOptions {
                                // Embedded movies follow the ABMP seek value;
                                // looping belongs to native key jumps, not the
                                // decoder. IMOAVI4DD350 and BIMAN3 Theora
                                // 4E5B44 -> DLL10001E90 clamp to the last frame.
                                looping: false,
                                audio: false,
                                gain: 1.,
                            },
                        )?;
                        self.ids.insert(id);
                        self.host
                            .media_request(self.client, MediaRequest::SetClock { id, now_ms: 0 })?;
                        if sample.seek > 0 {
                            self.host.media_request(
                                self.client,
                                MediaRequest::Seek {
                                    id,
                                    position_ms: sample.seek,
                                },
                            )?;
                        }
                        self.object.embedded_media.insert(
                            member.slot,
                            EmbeddedMedia {
                                id,
                                path: path.relative().into(),
                                native_ms: sample.seek,
                                clock_ms: 0,
                            },
                        );
                    }
                    // A restored object resumes its saved decoder clock: the
                    // saved native sample position and accumulated clock win
                    // over the fresh zero-based open.
                    if let Some((native_ms, clock_ms)) = self.object.media_resume.remove(&member.slot) {
                        let media = self.object.embedded_media.get_mut(&member.slot).unwrap();
                        media.native_ms = native_ms;
                        media.clock_ms = clock_ms;
                        self.host.media_request(
                            self.client,
                            MediaRequest::SetClock {
                                id: media.id,
                                now_ms: clock_ms,
                            },
                        )?;
                    }
                    let media = self.object.embedded_media.get_mut(&member.slot).unwrap();
                    if sample.seek < media.native_ms {
                        self.host.media_request(
                            self.client,
                            MediaRequest::Seek {
                                id: media.id,
                                position_ms: sample.seek,
                            },
                        )?;
                    } else {
                        media.clock_ms = media
                            .clock_ms
                            .checked_add(sample.seek - media.native_ms)
                            .context("QLIE media clock overflow")?;
                    }
                    media.native_ms = sample.seek;
                    self.host.media_request(
                        self.client,
                        MediaRequest::SetClock {
                            id: media.id,
                            now_ms: media.clock_ms,
                        },
                    )?;
                    let path = media.path.clone();
                    let info = self.host.media_info(self.client, media.id)?;
                    let Some(size) = info.size else { continue };
                    (
                        crysirror_scene::layer::Paint::Image { asset: path, tint },
                        [size[0] as f32, size[1] as f32],
                    )
                } else {
                    let Some(image) = self.object.images.get(member.slot).and_then(|i| i.as_ref())
                    else {
                        continue;
                    };
                    let image = image.clone();
                    let image = if matches!(sample.kind, 9 | 11 | 24) {
                        let Some(image) =
                            self.dual_image(bundle, motion_index, track_index, &sample, &image)?
                        else {
                            continue;
                        };
                        image
                    } else {
                        image
                    };
                    (
                        crysirror_scene::layer::Paint::Image {
                            asset: image.path.relative().to_owned(),
                            tint,
                        },
                        [image.size[0] as f32, image.size[1] as f32],
                    )
                }
            };
            let reference=virtual_size.map_or(size,|v|std::array::from_fn(|i|if v[i]>0.{v[i]}else{size[i]}));
            let texture_size=size;
            let mut size = size;
            let mut primary_crop_y = 0.0f32;
            if !matches!(sample.kind, 1 | 14) && nested.is_none() {
                let crop = source_rect(sample.primary_rect, reference);
                primary_crop_y = crop[1];
                if crop[2] <= 0. || crop[3] <= 0. {
                    if self.coverage_write||sample.kind==13 {
                        //567908 admits the coverage plane before raster cull.
                        //An empty image is still a zero-pixel write, preserving
                        //the distinction from no coverage producer at all.
                        let mut empty_spec = default_layer_spec(
                            Some(draw_parent),
                            [sample.position[0], sample.position[1], 1., 1.],
                            crysirror_scene::layer::Paint::CoverageWrite {
                                paint: Box::new(crysirror_scene::layer::Paint::Solid {
                                    color: [0, 0, 0, 0],
                                }),
                            },
                        );
                        empty_spec.opacity = 0;
                        empty_spec.transform = crysirror_scene::layer::SpriteTransform {
                            z: sample.z,
                            scale_x: 0.,
                            scale_y: 0.,
                            geometry_order: geometry_order(&sample, false),
                            ..Default::default()
                        };
                        self.layer(empty_spec, sample.order, 0)?;
                    }
                    continue;
                }
                let base_uv = view_uv.unwrap_or([0., 0., 1., 1.]);
                if text_surface && !raster_text_surface {
                    if let crysirror_scene::layer::Paint::GlyphView { offset, .. } = &mut paint {
                        *offset = [-crop[0], -crop[1]];
                    }
                } else if !direct_view_uv {
                    view_uv = Some([
                        base_uv[0] + (base_uv[2] - base_uv[0]) * crop[0] / reference[0],
                        base_uv[1] + (base_uv[3] - base_uv[1]) * crop[1] / reference[1],
                        base_uv[0] + (base_uv[2] - base_uv[0]) * (crop[0] + crop[2]) / reference[0],
                        base_uv[1] + (base_uv[3] - base_uv[1]) * (crop[1] + crop[3]) / reference[1],
                    ]);
                }
                size = [crop[2], crop[3]];
            }
            let absolute=(sample.kind==3||sample.absolute_dimensions)&&sample.kind!=2;
            //5A4350 computes the anchor from the draw rectangle (not the
            //uncropped image), snaps before adding the member's F32 offset.
            //Solid fills (kind 1/14) carry their pixel extent in `sample.scale`
            //on a synthetic `[1, 1]` quad, so anchor snapping must run in pixel
            //space before converting back to unit-quad pivot coordinates.
            let absolute_bitmap=absolute&&nested.is_none();
            let solid_fill = matches!(sample.kind, 1 | 14);
            let anchor_reference = if solid_fill {
                sample.scale
            } else if absolute_bitmap {
                [100., 100.]
            } else {
                size
            };
            let anchor=|axis:usize|->Result<f32>{
                let value=anchor_reference[axis]*sample.anchor[axis]/100.;
                Ok(if sample.snap_anchor{queue_integer(value)?as f32}else{value})
            };
            let mut pivot=[anchor(0)?+image_offset[0],anchor(1)?+image_offset[1]];
            if solid_fill {
                for axis in 0..2 {
                    pivot[axis] = if sample.scale[axis] != 0. {
                        pivot[axis] / sample.scale[axis]
                    } else {
                        0.
                    };
                }
            } else if absolute_bitmap {
                for axis in 0..2 {pivot[axis]*=size[axis]/100.;}
            }
            //All image/nested wrappers pass literal0 as reference depth to
            //5A4350. Child canvas depth affects scaling, not the anchor.
            let zanchor=0.;
            let pivot_z=-((if sample.snap_anchor{queue_integer(zanchor)?as f32}else{zanchor})+image_offset[2]);
            let mut scale=if matches!(sample.kind,1|14){sample.scale}
                else if sample.kind==2{[1.,1.]}
                else if absolute{std::array::from_fn(|i|if size[i]>0.{sample.scale[i]/size[i]}else{1.})}
                else if nested.is_some(){std::array::from_fn(|i|sample.scale[i]/100.*if size[i]>0.{reference[i]/size[i]}else{1.})}
                else{[sample.scale[0]/100.,sample.scale[1]/100.]};
            let scale_z=if nested.is_some(){
                if absolute{if reference_z>0.{sample.scale_z/reference_z}else{1.}}
                else{sample.scale_z/100.*if reference_z>0.&&virtual_depth>0.{virtual_depth/reference_z}else{1.}}
            }else{sample.scale_z/100.};
            let add = sample.add.map(|v|v.min(1.));
            let mut filter = crysirror_scene::layer::LayerFilter {
                add,
                mask: self.matte.clone(),
                ..Default::default()
            };
            if sample.kind == 22 {
                //5A5084 quantizes image sampling to2<<(Value1/32) texels.
                //The shared distortion owns the sampling operation.
                let cell = (2u32 << ((sample.mask_progress as i32).clamp(0, 255) / 32)) as f32;
                filter.distortion = Some(crysirror_scene::layer::Distortion::Quantized {
                    steps: [(texture_size[0] / cell).max(1.), (texture_size[1] / cell).max(1.)],
                    phase: [0., 0.],
                });
            }
            if snapshot_view || text_surface {
                filter.multiply = [
                    f32::from(tint[0]) / 255.,
                    f32::from(tint[1]) / 255.,
                    f32::from(tint[2]) / 255.,
                ];
            }
            if sample.kind == 10 {
                let mask_member = usize::try_from(sample.mask)
                    .ok()
                    .and_then(|i| bundle.images.get(i))
                    .context("QLIE rule mask index")?;
                let mask = self
                    .object
                    .images
                    .get(mask_member.slot)
                    .and_then(|i| i.as_ref())
                    .context("QLIE rule mask must be a decoded image")?;
                ensure!(
                    (0.0..=256.0).contains(&sample.mask_power),
                    "QLIE rule mask power"
                );
                let progress = sample.mask_progress.clamp(0.0, 255.0);
                filter.mask = Some(crysirror_scene::layer::LayerMask {
                    asset: mask.path.relative().to_owned(),
                    gray_alpha: false,
                    channel: crysirror_scene::layer::MaskChannel::Red,
                    offset: progress * (sample.mask_power + 1.0),
                    scale: -sample.mask_power,
                    preserve_source_alpha: true,
                    alpha_operation: None,
                    source_space: false,
                    coverage: None,
                });
            }
            // A nested ABMP can declare a zero logical canvas. It still
            // owns a transform for its children; Layers do not clip this
            // transparent container, so a unit backing rectangle preserves
            // the original zero reference/pivot without invalid geometry.
            let mut node_size = if nested.is_some() {
                size.map(|v| v.max(1.))
            } else {
                size
            };
            if matches!(sample.kind, 1 | 14) {
                // Solid fill layers store pixel width/height in `scale` on a
                // unit quad, whereas `crysirror-scene` caps rect and transform
                // scalars at 1_000_000. Factor oversized native extents (up to
                // 0xFFFFFF from 59D50C) by powers of two into `node_size` and
                // `pivot` so the transformed quad matches the exact native
                // extent without violating `SpriteTransform::validate`.
                for axis in 0..2 {
                    while scale[axis].abs() > 1_000_000.
                        && node_size[axis] <= 500_000.
                        && (pivot[axis] * 2.).abs() <= 1_000_000.
                        && (sample.position[axis] - pivot[axis] * 2.).abs() <= 1_000_000.
                    {
                        node_size[axis] *= 2.;
                        pivot[axis] *= 2.;
                        scale[axis] *= 0.5;
                    }
                    ensure!(
                        scale[axis].abs() <= 1_000_000.,
                        "QLIE solid fill exceeds scene bounds at pivot {pivot:?}"
                    );
                }
            }
            if nested.is_some() {
                if let crysirror_scene::layer::Paint::Group {
                    tint: group_tint,
                    add: group_add,
                } = &mut paint
                {
                    *group_tint = [tint[0], tint[1], tint[2], 255];
                    *group_add = sample.add;
                }
            }
            //5A5288 (type23) retains the parent's transformed anchor while
            //discarding its linear basis. The shared Layer property performs
            //that operation for live and frozen composition alike.
            let previous_coverage=self.coverage_write;
            self.coverage_write|=sample.kind==13;
            let node_blend = animation::blend(self.blend_mode(&sample));
            let text_crop_top = if text_surface && !raster_text_surface && primary_crop_y == 0.0 {
                -self
                    .object
                    .message
                    .as_ref()
                    .map(message::Message::top_overhang)
                    .unwrap_or(0.0)
            } else {
                0.0
            };
            let mut node_spec = default_layer_spec(
                Some(draw_parent),
                [
                    sample.position[0] - pivot[0],
                    sample.position[1] - pivot[1],
                    node_size[0],
                    node_size[1],
                ],
                paint,
            );
            node_spec.opacity = if snapshot_view || text_surface || nested.is_some() {
                tint[3]
            } else {
                255
            };
            node_spec.uv = view_uv;
            node_spec.sampling = crysirror_scene::layer::ImageSampling {
                profile: crysirror_scene::layer::ImageSampleProfile::StoredByte128,
                linear: matches!(self.sampling(&sample), 2 | 3),
                ..Default::default()
            };
            node_spec.filter = if nested.is_some() || filter == crysirror_scene::layer::LayerFilter::default() {
                None
            } else {
                Some(filter)
            };
            node_spec.source_crop = if text_surface && !raster_text_surface {
                Some([0., text_crop_top, size[0], size[1] - text_crop_top])
            } else {
                None
            };
            node_spec.transform = crysirror_scene::layer::SpriteTransform {
                geometry_order: geometry_order(&sample, text_surface),
                z: sample.z - pivot_z,
                scale_x: scale[0],
                scale_y: scale[1],
                scale_z,
                pivot_x: pivot[0],
                pivot_y: pivot[1],
                pivot_z,
                rotate: sample.rotation.to_radians(),
                rotate_x: -sample.rotation_xy[0].to_radians(),
                rotate_y: -sample.rotation_xy[1].to_radians(),
                inherit_parent_basis: sample.kind != 23,
                ..Default::default()
            };
            node_spec.blend = node_blend;
            let node = self.layer(node_spec, sample.order, 0)?;
            if let Some(child) = nested {
                let previous_priority=self.priority;
                let previous_blend = self.inherited_blend;
                let parent_mode = self.blend_mode(&sample);
                if parent_mode & 0x7f != 0 {
                    self.inherited_blend = Some(parent_mode);
                }
                self.priority+=sample.order;
                let result=self.bundle(child, sample.seek, node, sample.nested_motion, depth + 1);
                self.priority=previous_priority;
                self.inherited_blend = previous_blend;
                self.coverage_write=previous_coverage;
                result?;
            }
            self.coverage_write=previous_coverage;
        }
        Ok(())
    }
}
/// Collision records use the sample's world pose, not the bitmap's own
/// transform: scale is percent for kind6 and already divided for kind8, z is
/// the sampled depth above the anchor.
fn collider_transform(
    sample:&animation::Sample,
    pivot:[f32;3],
    scale:[f32;2],
)->crysirror_scene::layer::SpriteTransform {
    crysirror_scene::layer::SpriteTransform{
        scale_x:scale[0],scale_y:scale[1],scale_z:sample.scale_z/100.,
        pivot_x:pivot[0],pivot_y:pivot[1],pivot_z:pivot[2],z:sample.z-pivot[2],
        rotate:sample.rotation.to_radians(),rotate_x:-sample.rotation_xy[0].to_radians(),
        rotate_y:-sample.rotation_xy[1].to_radians(),..Default::default()
    }
}
/// One sprite extent through its ancestor frame. Drawing submits `[origin,
/// size]` as the layer rect under the same frame and transform, so the
/// collision quad and the drawn rectangle cannot diverge.
fn sprite_quad(
    frame:&crysirror_scene::projection::HierarchyFrame,
    transform:&crysirror_scene::layer::SpriteTransform,
    origin:[f32;2],
    size:[f32;2],
    canvas:[f32;2],
)->Option<[[f32;2];4]> {
    frame.quad(transform,origin,[0.,0.,size[0],size[1]],canvas)
}
/// An applied layer is required for collision ancestry. A layer the engine
/// has not applied yet (`null`) is a call-site decision; here it is missing.
fn required_layer(
    node:Option<serde_json::Value>,
    object:&str,
    asset:&str,
)->Result<serde_json::Value> {
    node.with_context(||format!("QLIE collision layer absent for object {object}, asset {asset}"))
}
/// What one object publishes as its collision table this frame. A native
/// table is complete and synchronous, so an unready member keeps the last
/// stable table or publishes none: the interactive area never widens to a
/// placeholder rectangle (fail-closed).
fn collision_publication(
    pending:bool,
    previous:Option<([f32;4],crysirror_scene::ui::WidgetHitMask)>,
    regions:&[([f32;4],crysirror_scene::ui::WidgetHitMask)],
    clip:[f32;4],
)->Result<Option<([f32;4],crysirror_scene::ui::WidgetHitMask)>> {
    if pending {
        return Ok(previous);
    }
    crysirror_scene::ui::WidgetHitMask::union(regions,clip)
}
fn member_message_surface(member:&resources::Member)->bool {
    member.metadata["native_name"].as_str().unwrap_or("").split('*').skip(1).any(|part|{
        let mut fields=part.split(',');let name=fields.next().unwrap_or("");
        (name.eq_ignore_ascii_case("messurface")||name.eq_ignore_ascii_case("extimage"))
            &&fields.next().and_then(crate::expression::parse_integer).unwrap_or(0)==0
    })
}
fn member_offset(member: &resources::Member) -> Result<[f32; 3]> {
    //5BB6DC serializes the IEEE754 words from member+68/72/76;
    //5A3D94 copies them unchanged and5A4350 consumes floats. Archive
    //metadata retains those raw signed32-bit words, not integer pixels.
    let offset = std::array::from_fn(|i| {
        f32::from_bits(member.metadata["offset"][i].as_i64().unwrap_or(0) as u32)
    });
    ensure!(
        offset.iter().all(|v| v.is_finite()),
        "QLIE non-finite resource offset for{}",
        member.name
    );
    Ok(offset)
}
//569388 uses FISTP(TRUNC), followed by an unconditional decrement for
//negative values. Preserve that boundary rather than replacing it with floor.
fn queue_integer(value:f32)->Result<i32>{
    ensure!(value.is_finite(),"QLIE non-finite queue coordinate");
    let value=f64::from(value.trunc())-if value<0.{1.}else{0.};
    ensure!(value>=i32::MIN as f64&&value<=i32::MAX as f64,"QLIE queue coordinate overflow");
    Ok(value as i32)
}
fn geometry_order(sample:&animation::Sample,descendants:bool)->Option<crysirror_scene::projection::GeometryOrder>{
    use crysirror_scene::projection::{GeometryOrder,DepthAggregate};
    let aggregate=match sample.native_depth{1=>DepthAggregate::Average,2=>DepthAggregate::Maximum,3=>DepthAggregate::Minimum,_=>return None};
    Some(GeometryOrder{aggregate,xy_weight:0.001,quantize:128.,negative_truncation_bias:true,apply_to_descendants:descendants})
}
///5A3A40/5A3AA0: only an all-zero declaration selects the whole resource;
///an explicitly empty/outside crop stays empty after clipping.
fn source_rect(mut rect: [f32; 4], size: [f32; 2]) -> [f32; 4] {
    if rect == [0.; 4] {
        rect = [0., 0., size[0], size[1]];
    }
    for i in 0..2 {
        rect[i] = rect[i].max(0.);
        rect[i + 2] = rect[i + 2].min(size[i] - rect[i]).max(0.);
    }
    rect
}
fn property_int(object: &Object, key: &str, default: i32) -> i32 {
    object
        .properties
        .get(key)
        .and_then(|v| v.first())
        .and_then(|v| v.integer().ok())
        .unwrap_or(default)
}
pub(super) fn image_extent(object: &Object) -> [f32; 2] {
    object
        .bundle
        .as_ref()
        .map(|b| b.animation.size)
        .or_else(|| object.images.iter().flatten().next().map(|i| i.size))
        .unwrap_or([0, 0])
        .map(|n| n as f32)
}
/// Native scrollbar semantics select engine-owned retained slider input,
/// image layers and scalar tween sampling. No adapter-side pixel composition.
fn update_bars(
    vm: &mut QlieVm,
    h: &mut dyn HostServices,
    commands: &mut Vec<crysirror_scene::layer::LayerCommand>,
    ui: &mut Vec<crysirror_scene::ui::UiCommand>,
) -> Result<()> {
    use crysirror_scene::ui::{SliderAxis, UiCommand, WidgetKind};
    let host_now = h.now_ms();
    let input_thread = vm.input_thread();
    let output_mask = vm.output_mask_for(vm.host_thread);
    let widget_roots = [vm.root_layer_for(ThreadKind::Game), vm.root_layer_for(ThreadKind::System)];
    let bars: Vec<_> = vm
        .objects
        .iter()
        .filter(|(_, o)| {
            o.kind == "bar"
                && o.created
                && o.thread == vm.host_thread
                && !o.preparing
                && !o.properties.contains_key("bar/loading")
        })
        .map(|(id, _)| id.clone())
        .collect();
    for id in bars {
        let bar = &vm.objects[&id];
        let part_ids = ["track", "fill", "thumb"].map(|part| {
            bar.properties
                .get(&format!("bar/{part}_id"))
                .and_then(|v| v.first())
                .map(Value::text)
        });
        let hide_bar_parts = |vm: &mut QlieVm| {
            for cid in part_ids.iter().flatten() {
                if let Some(child) = vm.objects.get_mut(cid) {
                    child.visible = false;
                }
            }
        };
        if !bar.visible || !QlieVm::output_mask_allows_with(bar, output_mask) {
            if bar.ui_registered && bar.ui_visible != Some(false) {
                ui.push(UiCommand::SetVisible {
                    id: bar.layer,
                    visible: false,
                });
                vm.objects.get_mut(&id).unwrap().ui_visible = Some(false);
            }
            hide_bar_parts(vm);
            continue;
        }
        let now = vm.visual_time(bar.thread, bar.started, host_now);
        let [track_id, fill_id, thumb_id] = part_ids.clone();
        let track_id = match track_id {
            Some(track) => track,
            None => {
                // Native scrollbars without loaded parts simply do not
                // present; treating the state as fatal ends the whole VM.
                log::warn!(
                    "QLIE scrollbar {id} without loaded parts ({}); skipping presentation",
                    bar.properties
                        .keys()
                        .filter(|k| k.starts_with("bar/"))
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(",")
                );
                if bar.ui_registered && bar.ui_visible != Some(false) {
                    ui.push(UiCommand::SetVisible {
                        id: bar.layer,
                        visible: false,
                    });
                    vm.objects.get_mut(&id).unwrap().ui_visible = Some(false);
                }
                hide_bar_parts(vm);
                continue;
            }
        };
        // QLIE l2 permits an empty thumb; retain track/fill and slider input.
        let thumb = match thumb_id.as_deref() {
            Some(child_id) => match vm.objects.get(child_id) {
                Some(object) => image_extent(object),
                None => {
                    if bar.ui_registered && bar.ui_visible != Some(false) {
                        ui.push(UiCommand::SetVisible {
                            id: bar.layer,
                            visible: false,
                        });
                        vm.objects.get_mut(&id).unwrap().ui_visible = Some(false);
                    }
                    hide_bar_parts(vm);
                    log::warn!("QLIE scrollbar {id} thumb object {child_id} retired; skipping");
                    continue;
                }
            },
            None => [0., 0.],
        };
        let track = match vm.objects.get(&track_id) {
            Some(object) => image_extent(object),
            None => {
                if bar.ui_registered && bar.ui_visible != Some(false) {
                    ui.push(UiCommand::SetVisible {
                        id: bar.layer,
                        visible: false,
                    });
                    vm.objects.get_mut(&id).unwrap().ui_visible = Some(false);
                }
                hide_bar_parts(vm);
                log::warn!("QLIE scrollbar {id} track object {track_id} retired; skipping");
                continue;
            }
        };
        // A zero declared thumb canvas is deliberate: scroll_button.b
        //uses a centered32px image with logical0x0, so the endpoint center
        //can reach both edges of the track. Native6A4050 keeps those zeros.
        //Only the retained input rectangle needs a positive track extent.
        if track.iter().any(|v| *v <= 0.) {
            if bar.ui_registered && bar.ui_visible != Some(false) {
                ui.push(UiCommand::SetVisible {
                    id: bar.layer,
                    visible: false,
                });
                vm.objects.get_mut(&id).unwrap().ui_visible = Some(false);
            }
            hide_bar_parts(vm);
            continue;
        }
        let vertical = property_int(bar, "bar/vertical", 0) != 0;
        let axis = usize::from(vertical);
        let minimum = (thumb[axis] as i32 / 2) as f32;
        let maximum = (track[axis] - minimum).max(minimum + 1.);
        let extent = track[axis].max(maximum + minimum);
        let maximum_value = property_int(bar, "bar/max", 100).max(0);
        let layer = bar.layer;
        if bar.ui_registered {
            let events: Vec<crysirror_scene::ui::UiEvent> = serde_json::from_slice(
                &h.query_engine(vm.client, EngineQuery::UiSubtreeEvents(layer))?,
            )?;
            if let Some(event) = events.into_iter().rev().find(|e| e.kind == "change") {
                let value = (event.value * maximum_value as f32)
                    .round()
                    .clamp(0., maximum_value as f32) as i32;
                let bar = vm.objects.get_mut(&id).unwrap();
                if value != property_int(bar, "bar/value", 0) {
                    bar.properties
                        .insert("bar/value".into(), vec![Value::Int(value)]);
                    bar.properties
                        .insert("bar/value_duration".into(), vec![Value::Int(0)]);
                    bar.properties
                        .insert("bar/pending_change".into(), vec![Value::Int(1)]);
                }
            }
        }
        let bar = &vm.objects[&id];
        let target = property_int(bar, "bar/value", 0).clamp(0, maximum_value);
        let started = bar
            .properties
            .get("bar/value_started")
            .and_then(|v| v.first())
            .and_then(|v| v.text().parse::<u64>().ok())
            .unwrap_or(now);
        let current = crysirror_scene::animation::ScalarTween::new(
            property_int(bar, "bar/value_from", target) as f32,
            target as f32,
            started,
            property_int(bar, "bar/value_duration", 0).max(0) as u64,
            crysirror_scene::layer::Easing::Progress {
                shape: crysirror_image::progress_curve::ProgressShape::Power {
                    exponent: 3.8,
                    direction: crysirror_image::progress_curve::ProgressDirection::Out,
                },
            },
        )?
        .sample(now);
        let normalized = if maximum_value == 0 {
            0.
        } else {
            (current / maximum_value as f32).clamp(0., 1.)
        };
        let center = minimum + ((maximum - minimum) * normalized).round();
        let thumb_position = {
            let mut position = [
                ((track[0] - thumb[0]) as i32 / 2) as f32,
                ((track[1] - thumb[1]) as i32 / 2) as f32,
            ];
            position[axis] = center - minimum;
            position
        };
        // Native TBar keeps the rectangle on its own retained node. The
        // adapter pose record is this frame's canvas-space position; the
        // previously applied engine layer is one frame behind it.
        let pose = ObjectPose::of(bar);
        let x = pose.position_query()[0] as f32;
        let y = pose.position_query()[1] as f32;
        let rect = [
            x,
            y,
            if vertical {
                track[0].max(thumb[0])
            } else {
                extent
            },
            if vertical {
                extent
            } else {
                track[1].max(thumb[1])
            },
        ];
        let insets = [minimum, extent - maximum];
        let enabled = bar.thread == input_thread && !bar.locked;
        let value = if maximum_value == 0 {
            0.
        } else {
            target as f32 / maximum_value as f32
        };
        let value_bits = value.to_bits();
        if bar.ui_registered {
            if bar.ui_visible != Some(true) {
                ui.push(UiCommand::SetVisible {
                    id: layer,
                    visible: true,
                });
            }
            if bar.ui_enabled != Some(enabled) {
                ui.push(UiCommand::SetEnabled { id: layer, enabled });
            }
            if bar.ui_rect != Some(rect) {
                ui.push(UiCommand::SetRect { id: layer, rect });
            }
            if bar.ui_bar_value != Some(value_bits) {
                ui.push(UiCommand::SetValue { id: layer, value });
            }
        } else {
            let mut widget = default_widget_spec(
                layer,
                widget_roots[usize::from(bar.thread == ThreadKind::System)],
                rect,
                bar.position[2],
                WidgetKind::Slider,
                true,
                enabled,
            );
            widget.slider_axis = if vertical {
                SliderAxis::Vertical
            } else {
                SliderAxis::Horizontal
            };
            widget.slider_inset = insets;
            widget.value = value;
            ui.push(UiCommand::Put { widget });
        }
        let bar = vm.objects.get_mut(&id).unwrap();
        let bar_priority = bar.position[2];
        bar.ui_registered = true;
        bar.ui_rect = Some(rect);
        bar.ui_visible = Some(true);
        bar.ui_enabled = Some(enabled);
        bar.ui_bar_value = Some(value_bits);
        // Native TBar derives slider travel and input hit rects from logical
        // `animation.size` (`track` / `thumb`), while ABMP-backed track and
        // thumb parts render via their own ABMP keyframes (preserving offsets,
        // anchors, and images larger or smaller than the logical travel box).
        // Non-ABMP plain images draw at their native bitmap size without
        // stretching to `track`. Value fill uses UV cropping against `track`.
        if vm.objects.get(&track_id).is_some_and(|o| o.bundle.is_some()) {
            publish_bar_group(
                vm,
                commands,
                layer,
                &track_id,
                [0., 0., track[0].max(1.), track[1].max(1.)],
                0,
                bar_priority,
            )?;
        } else {
            let track_draw = bar_part(vm.objects.get(&track_id).unwrap()).map(|part| {
                (
                    [0., 0., part.size[0] as f32, part.size[1] as f32],
                    [0., 0., 1., 1.],
                    part.asset,
                )
            });
            publish_bar_part(vm, commands, layer, &track_id, track_draw, 0, bar_priority)?;
        }
        let fill_draw = fill_id.as_deref().and_then(|fill| {
            let part = bar_part(vm.objects.get(fill)?)?;
            let (rect, uv) =
                bar_fill_geometry(track, part.size, current, maximum_value, vertical)?;
            Some((rect, uv, part.asset))
        });
        if let Some(fill) = fill_id.as_deref() {
            publish_bar_part(vm, commands, layer, fill, fill_draw, 5, bar_priority)?;
        }
        if let Some(thumb_obj_id) = thumb_id.as_deref() {
            if vm
                .objects
                .get(thumb_obj_id)
                .is_some_and(|o| o.bundle.is_some())
            {
                publish_bar_group(
                    vm,
                    commands,
                    layer,
                    thumb_obj_id,
                    [
                        thumb_position[0],
                        thumb_position[1],
                        thumb[0].max(1.),
                        thumb[1].max(1.),
                    ],
                    10,
                    bar_priority,
                )?;
            } else {
                let thumb_draw = bar_part(vm.objects.get(thumb_obj_id).unwrap()).map(|part| {
                    (
                        [
                            thumb_position[0],
                            thumb_position[1],
                            part.size[0] as f32,
                            part.size[1] as f32,
                        ],
                        [0., 0., 1., 1.],
                        part.asset,
                    )
                });
                publish_bar_part(vm, commands, layer, thumb_obj_id, thumb_draw, 10, bar_priority)?;
            }
        }
        for (child_id, z) in [
            (Some(track_id.as_str()), 0),
            (fill_id.as_deref(), 5),
            (thumb_id.as_deref(), 10),
        ] {
            let Some(child_id) = child_id else { continue };
            let object = vm
                .objects
                .get_mut(child_id)
                .context("QLIE scrollbar image child")?;
            object.position[2]=bar_priority.checked_add(z).context("QLIE scrollbar priority overflow")?;
        }
    }
    Ok(())
}

/// The bar part's decoded bitmap: the first archive member of an ABMP
/// resource, or the loaded bitmap when the resource is a plain image.
struct BarPart {
    asset: String,
    size: [u32; 2],
}
fn bar_part(object: &Object) -> Option<BarPart> {
    let image = match object.bundle.as_ref().and_then(|bundle| bundle.images.first()) {
        Some(member) => object.images.get(member.slot).and_then(Option::as_ref)?,
        None => object.images.first()?.as_ref()?,
    };
    Some(BarPart {
        asset: image.path.relative().to_owned(),
        size: image.size,
    })
}

/// Publish one bar part layer under the bar's node, or hide it when the part
/// has nothing drawable this frame. Re-publishing an unchanged spec would
/// cancel the layer's motions, so identical specs are withheld.
fn publish_bar_part(
    vm: &mut QlieVm,
    commands: &mut Vec<crysirror_scene::layer::LayerCommand>,
    bar_layer: u32,
    child_id: &str,
    draw: Option<([f32; 4], [f32; 4], String)>,
    z: i32,
    priority: i32,
) -> Result<()> {
    let object = vm
        .objects
        .get_mut(child_id)
        .context("QLIE scrollbar image child")?;
    let spec = match draw {
        Some((rect, uv, asset)) => {
            let order = priority
                .checked_add(z)
                .context("QLIE scrollbar part priority overflow")?;
            // Layer order is a single flat sequence per client: parts must
            // carry the object priority and parent creation tie_order like
            // their sibling sprites, with the fill above the track and the
            // thumb above both, blended in native sRGB byte space.
            let tie_order = (u64::from(bar_layer) << 32) | u64::from(z.max(0) as u32);
            let mut spec = default_layer_spec(
                Some(bar_layer),
                rect,
                crysirror_scene::layer::Paint::Image {
                    asset,
                    tint: [255; 4],
                },
            );
            spec.id = object.layer;
            spec.order = [order, 0];
            spec.tie_order = Some(tie_order);
            spec.uv = Some(uv);
            spec.blend = animation::blend(0);
            spec.sampling = crysirror_scene::layer::ImageSampling {
                profile: crysirror_scene::layer::ImageSampleProfile::StoredByte128,
                linear: true,
                ..Default::default()
            };
            Some(spec)
        }
        None => None,
    };
    match spec {
        Some(spec) => {
            if !object
                .part_spec
                .as_ref()
                .is_some_and(|prev| layer_spec_eq(prev, &spec))
            {
                commands.push(crysirror_scene::layer::LayerCommand::Put {
                    layer: spec.clone(),
                });
                object.part_spec = Some(spec);
            }
            object.created = true;
            object.visible = true;
        }
        None => {
            if object.created && object.part_spec.take().is_some() {
                commands.push(crysirror_scene::layer::LayerCommand::SetVisible {
                    id: object.layer,
                    visible: false,
                });
            }
            object.visible = false;
        }
    }
    Ok(())
}

/// Publish a transparent container layer for an ABMP-backed scrollbar part
/// (`track` or `thumb`) so its own `Traversal::bundle()` draws all keyframes
/// at native coordinates/offsets under `bar_layer`.
fn publish_bar_group(
    vm: &mut QlieVm,
    commands: &mut Vec<crysirror_scene::layer::LayerCommand>,
    bar_layer: u32,
    child_id: &str,
    rect: [f32; 4],
    z: i32,
    priority: i32,
) -> Result<()> {
    let object = vm
        .objects
        .get_mut(child_id)
        .context("QLIE scrollbar image child")?;
    let order = priority
        .checked_add(z)
        .context("QLIE scrollbar part priority overflow")?;
    let tie_order = (u64::from(bar_layer) << 32) | u64::from(z.max(0) as u32);
    let mut spec = default_layer_spec(
        Some(bar_layer),
        rect,
        crysirror_scene::layer::Paint::Group {
            tint: [255; 4],
            add: [0.; 3],
        },
    );
    spec.id = object.layer;
    spec.order = [order, 0];
    spec.tie_order = Some(tie_order);
    if !object
        .part_spec
        .as_ref()
        .is_some_and(|prev| layer_spec_eq(prev, &spec))
    {
        commands.push(crysirror_scene::layer::LayerCommand::Put {
            layer: spec.clone(),
        });
        object.part_spec = Some(spec);
    }
    object.created = true;
    object.visible = true;
    Ok(())
}
/// FNV-1a over the sampled values in order.
pub(super) fn frame_input_fingerprint(values: &[i64]) -> u64 {
    values.iter().fold(0xcbf29ce484222325u64, |hash, value| {
        value.to_le_bytes().iter().fold(hash, |hash, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
        })
    })
}

pub(super) fn should_rebuild(previous: u64, current: u64) -> bool {
    previous != current
}

fn hash_text(text: &str) -> i64 {
    text.bytes().fold(0xcbf29ce484222325u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3)
    }) as i64
}

/// Value-domain digest of an object's property table: every `\` method that
/// changes a drawn value lands here, so a changed value always moves the
/// frame fingerprint.
fn hash_properties(properties: &BTreeMap<String, Vec<Value>>) -> i64 {
    let mut hash = 0xcbf29ce484222325u64;
    for (key, values) in properties {
        for byte in key.bytes() {
            hash = (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3);
        }
        hash ^= values.len() as u64;
        for value in values {
            match value {
                Value::Int(number) => {
                    for byte in number.to_le_bytes() {
                        hash = (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3);
                    }
                }
                Value::Text(text) => {
                    hash = (hash ^ 0xff).wrapping_mul(0x100000001b3);
                    for byte in text.bytes() {
                        hash = (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3);
                    }
                }
            }
        }
    }
    hash as i64
}

/// Value-domain digest of the two goto tables. `gfs`/`gfk` write them through
/// the object ABI, never through the property table, yet the animation clock
/// branches on them, so a changed slot must move the frame fingerprint.
fn hash_goto_tables(flags: &[bool; 32], targets: &BTreeMap<u8, u8>) -> i64 {
    let mut hash = 0xcbf29ce484222325u64;
    for flag in flags {
        hash = (hash ^ u64::from(*flag)).wrapping_mul(0x100000001b3);
    }
    // The map is ordered, so the fold follows one fixed slot sequence.
    for (slot, target) in targets {
        for byte in [*slot, *target] {
            hash = (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3);
        }
    }
    hash as i64
}

/// Native samplers whose output follows the reader clock. An object carrying
/// any of them makes its frame fingerprint time-dependent; a scene without
/// one is idle until a value changes.
fn object_samples_time(o: &Object, now: u64) -> bool {
    if o.native_position.is_some()
        || o.media.is_some()
        || o.wave_channel.is_some()
        || !o.audio_tickets.is_empty()
        || o.properties.contains_key("tmp")
        || o.properties.contains_key("ost")
        || o
            .generator
            .as_ref()
            .is_some_and(|group| !group.waves.is_empty())
    {
        return true;
    }
    if o.kind == "bar" {
        // A value transition samples the stored tween until its deadline.
        let duration = o
            .properties
            .get("bar/value_duration")
            .and_then(|v| v.first())
            .and_then(|v| v.integer().ok())
            .unwrap_or(0)
            .max(0) as u64;
        if duration > 0 {
            let started = o
                .properties
                .get("bar/value_started")
                .and_then(|v| v.first())
                .and_then(|v| v.text().parse::<u64>().ok())
                .unwrap_or(now);
            if started.saturating_add(duration) > now {
                return true;
            }
        }
    }
    fn track_has_live_modifier(track: &animation::Track) -> bool {
        track.frames.iter().any(|key| {
            (0..4).any(|slot| {
                let base = 57 + 8 * slot;
                matches!(key[base], 1 | 5 | 7 | 8 | 9 | 10) && key[base + 1] != 0
            })
        })
    }
    fn track_field_dynamic(
        track: &animation::Track,
        key: &[i32; 115],
        field: usize,
        mod_target: i32,
    ) -> bool {
        let mode = key[7];
        let interpolates = mode != 0
            && mode != 11
            && (0..=21).contains(&mode)
            && track.frames.iter().any(|other| other[field] != key[field]);
        key[field] >= 0x1000_0000
            || interpolates
            || (0..4).any(|slot| {
                let base = 57 + 8 * slot;
                key[base] != 0 && key[base + 1] == mod_target
            })
    }
    fn motion_has_live_modifier(
        bundle: &resources::Bundle,
        motion_idx: usize,
        motion: &animation::Motion,
        clocks: &BTreeMap<usize, animation_clock::Clock>,
        depth: usize,
    ) -> bool {
        let clock = clocks
            .get(&bundle.id)
            .filter(|c| (depth == 0 || bundle.id != 0) && c.current_motion() == motion_idx);
        for (track_idx, track) in motion.layers.iter().enumerate() {
            let is_common = matches!(track.channel, 1 | 3);
            let enabled = is_common
                || clock
                    .and_then(|c| c.track_enabled(track_idx))
                    .unwrap_or(track.enabled);
            if !enabled {
                continue;
            }
            if track_has_live_modifier(track) {
                return true;
            }
            if is_common {
                continue;
            }
            for key in &track.frames {
                let kind = key[1] as u8;
                if !matches!(kind, 3 | 4 | 7 | 13 | 20 | 21) {
                    continue;
                }
                if track_field_dynamic(track, key, 9, 1) {
                    if bundle.images.iter().any(|member| {
                        member.nested.as_deref().is_some_and(|child| {
                            bundle_has_live_modifier(child, None, clocks, depth + 1)
                        })
                    }) {
                        return true;
                    }
                    continue;
                }
                let Some(child) = usize::try_from(key[9])
                    .ok()
                    .and_then(|i| bundle.images.get(i))
                    .and_then(|m| m.nested.as_deref())
                else {
                    continue;
                };
                let child_motion =
                    if matches!(kind, 20 | 21) || track_field_dynamic(track, key, 97, 2) {
                        None
                    } else {
                        let requested = usize::try_from(key[97]).unwrap_or(0);
                        let child_clock = (child.id != bundle.id)
                            .then(|| clocks.get(&child.id))
                            .flatten();
                        Some(child_clock.map_or(requested, |c| c.current_motion()))
                    };
                if bundle_has_live_modifier(child, child_motion, clocks, depth + 1) {
                    return true;
                }
            }
        }
        false
    }
    fn bundle_has_live_modifier(
        bundle: &resources::Bundle,
        motion_index: Option<usize>,
        clocks: &BTreeMap<usize, animation_clock::Clock>,
        depth: usize,
    ) -> bool {
        if depth >= 8 || bundle.animation.motions.is_empty() {
            return false;
        }
        match motion_index {
            Some(idx) => {
                let resolved = if idx < bundle.animation.motions.len() {
                    idx
                } else {
                    0
                };
                motion_has_live_modifier(
                    bundle,
                    resolved,
                    &bundle.animation.motions[resolved],
                    clocks,
                    depth,
                )
            }
            None => bundle
                .animation
                .motions
                .iter()
                .enumerate()
                .any(|(idx, motion)| motion_has_live_modifier(bundle, idx, motion, clocks, depth)),
        }
    }
    let has_live_modifier = || {
        o.bundle
            .as_ref()
            .is_some_and(|b| bundle_has_live_modifier(b, Some(o.motion), &o.animation_clocks, 0))
    };
    // An established clock answers for itself: it samples the reader clock only
    // while some track still has a key ahead (or carries a live time-varying
    // key modifier). A clock that merely exists is not sampling — the first
    // draw creates one for every animation object, and treating that as
    // time-dependent rebuilt the whole scene every frame.
    if !o.animation_clocks.is_empty() {
        return o.animation_clocks.values().any(|clock| clock.sampling()) || has_live_modifier();
    }
    let Some(bundle) = &o.bundle else {
        return false;
    };
    // Before the first draw the motion decides: a multi-key enabled track
    // samples the reader clock, and an event key fires when its key is entered.
    bundle.animation.motions.get(o.motion).is_some_and(|motion| {
        motion.layers.iter().any(|track| {
            (track.enabled && track.frames.len() > 1)
                || track.frames.iter().any(|key| key[52] != 0)
        })
    }) || has_live_modifier()
}

/// Per-object digest inputs: every object field the rebuild reads. A field
/// missing here leaves its change invisible to an idle frame.
fn object_frame_inputs(
    o: &Object,
    now: u64,
    frame_tick: u64,
    channels: &BTreeMap<u32, u32>,
) -> Vec<i64> {
    let mut values = Vec::with_capacity(26);
    values.push(hash_text(&o.kind));
    values.push(
        i64::from(o.created)
            | i64::from(o.visible) << 1
            | i64::from(o.locked) << 2
            | i64::from(o.preparing) << 3
            | i64::from(o.ui_registered) << 4
            | i64::from(o.thread == ThreadKind::System) << 5
            | match o.layer_visible {
                None => 0i64,
                Some(false) => 1,
                Some(true) => 2,
            } << 6,
    );
    values.extend([
        i64::from(o.layer),
        i64::from(o.position[0]),
        i64::from(o.position[1]),
        i64::from(o.position[2]),
        o.motion as i64,
        o.started as i64,
        o.offset as i64,
        i64::from(o.gain.to_bits()),
        o.media.map_or(-1, i64::from),
        o.wave_channel.map_or(-1, |wave| {
            channels.get(&wave).copied().map_or(-2, i64::from)
        }),
        o.colour.map_or(-1, |colour| {
            i64::from(colour[0]) << 16 | i64::from(colour[1]) << 8 | i64::from(colour[2])
        }),
        o.message
            .as_ref()
            .map_or(-1, |message| i64::from(message.created) << 32 | i64::from(message.layer)),
        o.generator.as_ref().map_or(-1, |group| {
            (group.waves.len() as i64) << 32 | i64::from(group.layer)
        }),
    ]);
    match &o.ui_rect {
        Some(rect) => values.extend(rect.iter().map(|v| i64::from(v.to_bits()))),
        None => values.push(-1),
    }
    values.push(o.images.len() as i64);
    for slot in &o.images {
        values.push(slot.as_ref().map_or(0, |img| hash_text(img.path.relative())));
    }
    values.push(hash_properties(&o.properties));
    // `gfs`/`gfk` write the two goto tables the animation clock branches on
    // without touching the property table.
    values.push(hash_goto_tables(&o.skip_flags, &o.jump_targets));
    // A cached clock publishes drawn state (track times, `lv` enables) that
    // `lsk`/`lst`/`lv`/`skp` change directly.
    for (id, clock) in &o.animation_clocks {
        values.push(*id as i64);
        values.push(clock.digest());
    }
    // A spawn or a take flips the digest once. While the job is pending the
    // frame stays hot: the worker's completion changes no other input, so an
    // idle scene would otherwise never rebuild to take the finished mask.
    values.push(i64::from(o.hit_mask_job.is_some()));
    if o.hit_mask_job.is_some() {
        values.push(frame_tick as i64);
    }
    if object_samples_time(o, now) {
        values.push(now as i64);
    }
    values
}

fn sys_flags_for(vm: &QlieVm, thread: ThreadKind) -> [i32; 4] {
    let sys = vm.objects.get(&QlieVm::builtin("sys", thread));
    let get = |key: &str| {
        sys.and_then(|s| s.properties.get(key))
            .and_then(|v| v.first())
            .and_then(|v| v.integer().ok())
            .unwrap_or(0)
    };
    [get("lk"), get("lkc"), get("ckc"), get("p")]
}

fn button_effective_flags(o: &Object, sys: [i32; 4]) -> (bool, bool) {
    let [sys_lk, sys_lkc, sys_ckc, sys_p] = sys;
    if o.kind != "sbtn" {
        return (o.locked, !o.locked && property_int(o, "ck", 0) != 0);
    }
    let action = o
        .properties
        .get("us")
        .and_then(|v| v.first())
        .map(Value::text)
        .unwrap_or_default()
        .to_ascii_lowercase();
    let ui0 = o
        .properties
        .get("ui")
        .and_then(|v| v.first())
        .and_then(|v| v.integer().ok())
        .unwrap_or(0);
    let ui1 = o
        .properties
        .get("ui")
        .and_then(|v| v.get(1))
        .and_then(|v| v.integer().ok())
        .unwrap_or(0);
    let sys_locked = if action == "custom" {
        ui0 != 0 && (sys_lkc & ui0) != 0
    } else {
        let mask = thread::Callback::lock_mask_for(&action);
        mask != 0 && (sys_lk & mask) != 0
    };
    let effective_locked = o.locked || sys_locked;
    let sys_checked = if effective_locked {
        false
    } else if action == "custom" {
        ui1 != 0 && (sys_ckc & ui1) != 0
    } else {
        match action.as_str() {
            "view" => sys_p == 1,
            "auto" => sys_p == 2,
            "skip" => sys_p == 3,
            "logskip" => sys_p == 4,
            _ => false,
        }
    };
    let effective_checked = !effective_locked && (property_int(o, "ck", 0) != 0 || sys_checked);
    (effective_locked, effective_checked)
}

/// One fingerprint over every input the per-frame rebuild reads: the object
/// table (identity, flags, pose, layer state), the property value domain, the
/// sampled clock of time-dependent objects, engine UI revision, and input frame.
fn sample_frame_inputs(
    vm: &QlieVm,
    host_now: u64,
    channels: &BTreeMap<u32, u32>,
    ui_revision: u64,
) -> u64 {
    let game_sys = sys_flags_for(vm, ThreadKind::Game);
    let system_sys = sys_flags_for(vm, ThreadKind::System);
    let mut values = Vec::with_capacity(28 + vm.objects.len() * 26);
    values.extend([
        i64::from(vm.host_thread == ThreadKind::System),
        i64::from(vm.system_input_active),
        vm.game_pause_ms.map_or(-1, |ms| ms as i64),
        vm.input.buttons_down as i64,
        vm.input.buttons_pressed as i64,
        i64::from(vm.input.pointer_x),
        i64::from(vm.input.pointer_y),
        ui_revision as i64,
        i64::from(game_sys[0]),
        i64::from(game_sys[1]),
        i64::from(game_sys[2]),
        i64::from(game_sys[3]),
        i64::from(system_sys[0]),
        i64::from(system_sys[1]),
        i64::from(system_sys[2]),
        i64::from(system_sys[3]),
        i64::from(vm.output_mask_for(ThreadKind::Game)),
        i64::from(vm.output_mask_for(ThreadKind::System)),
        match vm.effective_display_space_pointer() {
            Some([x, y]) => (i64::from(x) << 32) | i64::from(y as u32),
            None => i64::MIN,
        },
        i64::from(vm.display_space.suppress_left_until_release),
        i64::from(vm.pending_nested_replace.is_some()),
    ]);
    // A btn wait takes the next click instead of running that button's
    // callback, so a wait installed while the scene is otherwise idle must
    // still reach the rebuild's click branch.
    values.push(match vm.wait {
        None => 0,
        Some(Wait::Button { .. }) => 1,
        Some(_) => 2,
    });
    for (id, o) in &vm.objects {
        values.push(hash_text(id));
        values.extend(object_frame_inputs(o, host_now, vm.frame_tick, channels));
    }
    frame_input_fingerprint(&values)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crysirror_core::{
        Error, Result as CoreResult,
        image_processing::{ImageProcess, ImageProcessState, ImageResource},
        path::{Mount, VfsPath},
        service::{ClientStorage, FileSystem, ImageMetadata},
    };
    use std::sync::Arc;

    const BAR_ID: &str = "object/hscroll";

    #[test]
    fn pending_collision_placeholder_covers_quad_until_alpha_mask_is_ready() {
        let plane = crysirror_scene::ui::WidgetHitMask {
            size: [1, 1],
            coverage: Arc::from([255u8]),
            threshold: 1,
            strict_bounds: false,
            source_from_local: None,
            regions: Vec::new(),
        };
        let quad = [[10., 20.], [210., 20.], [210., 60.], [10., 60.]];
        let (bounds, mask) = plane
            .projected_source(quad, [0., 0., 640., 480.])
            .unwrap()
            .unwrap();
        let (bounds, mask) = crysirror_scene::ui::WidgetHitMask::union(
            &[(bounds, mask)],
            [0., 0., 640., 480.],
        )
        .unwrap()
        .unwrap();
        assert_eq!(bounds, [10., 20., 200., 40.]);
        assert!(mask.hit(150, 30, bounds));
        assert!(!mask.hit(9, 30, bounds));
        assert!(!mask.hit(210, 30, bounds));
    }

    #[derive(Debug)]
    struct TestImage([u32; 2]);
    impl ImageResource for TestImage {
        fn client(&self) -> ClientId {
            ClientId(1)
        }
        fn size(&self) -> [u32; 2] {
            self.0
        }
        fn rgba(&self) -> Arc<[u8]> {
            Arc::from(vec![255; (self.0[0] * self.0[1] * 4) as usize])
        }
        fn opaque(&self) -> bool {
            true
        }
    }
    struct ReadyImage(Arc<dyn ImageResource>);
    impl ImageProcess for ReadyImage {
        fn poll(&mut self) -> CoreResult<ImageProcessState> {
            Ok(ImageProcessState::Ready(self.0.clone()))
        }
    }
    struct DelayedComposite(u8);
    impl ImageProcess for DelayedComposite {
        fn poll(&mut self) -> CoreResult<ImageProcessState> {
            if self.0 == 0 {
                return Ok(ImageProcessState::Ready(Arc::new(TestImage([2, 2]))));
            }
            self.0 -= 1;
            Ok(ImageProcessState::Pending)
        }
    }
    struct Images;
    impl ImageMetadata for Images {
        fn begin_process(
            &self,
            _input: crysirror_core::image_processing::ImageInput,
            _effects: Arc<[u8]>,
        ) -> CoreResult<crysirror_core::image_processing::ImageJob> {
            Ok(Box::new(DelayedComposite(2)))
        }
        fn size(&self, name: &str) -> CoreResult<[u32; 2]> {
            Ok(if name.to_ascii_lowercase().contains("thumb") {
                [20, 20]
            } else {
                [200, 20]
            })
        }
        fn begin_encoded(
            &self,
            name: &str,
            _bytes: Arc<[u8]>,
        ) -> CoreResult<crysirror_core::image_processing::ImageJob> {
            let size = if name.to_ascii_lowercase().contains("thumb") {
                [20, 20]
            } else {
                [200, 20]
            };
            Ok(Box::new(ReadyImage(Arc::new(TestImage(size)))))
        }
    }
    struct Storage;
    impl ClientStorage for Storage {
        fn read(&self, _path: &VfsPath) -> CoreResult<Vec<u8>> {
            Ok(b"fixture".to_vec())
        }
        fn write_atomic(&self, _path: &VfsPath, _data: &[u8]) -> CoreResult<()> {
            Err(Error::ReadOnly)
        }
        fn remove(&self, _path: &VfsPath) -> CoreResult<()> {
            Err(Error::ReadOnly)
        }
        fn list(&self, _mount: Mount, _dir: &str) -> CoreResult<Vec<String>> {
            Ok(Vec::new())
        }
    }
    #[derive(Default)]
    struct Host {
        unpublished: Option<u32>,
        canvas_commands: Vec<serde_json::Value>,
        image_lookups: usize,
        now: u64,
        change: Option<f32>,
    }
    impl FileSystem for Host {
        fn read(&mut self, _client: ClientId, _path: &VfsPath) -> CoreResult<Vec<u8>> {
            Err(Error::NotFound)
        }
        fn write_atomic(
            &mut self,
            _client: ClientId,
            _path: &VfsPath,
            _data: &[u8],
        ) -> CoreResult<()> {
            Err(Error::ReadOnly)
        }
    }
    impl HostServices for Host {
        fn now_ms(&self) -> u64 {
            self.now
        }
        fn submit(
            &mut self,
            _client: ClientId,
            _commands: &[crysirror_core::state::Command],
        ) -> CoreResult<()> {
            Ok(())
        }
        fn submit_engine(
            &mut self,
            _client: ClientId,
            _schema: u32,
            data: &[u8],
        ) -> CoreResult<()> {
            let batch: serde_json::Value = serde_json::from_slice(data).unwrap();
            if let Some(commands) = batch["canvases"].as_array() {
                self.canvas_commands.extend(commands.iter().cloned());
            }
            Ok(())
        }
        fn query_engine(&mut self, _client: ClientId, query: EngineQuery) -> CoreResult<Vec<u8>> {
            let value = match query {
                EngineQuery::Layer(id) if Some(id) == self.unpublished => serde_json::Value::Null,
                EngineQuery::Layer(_) => json!({"rect":[10.,20.,0.,0.], "opacity":255}),
                EngineQuery::UiSubtreeEvents(_) => {
                    if let Some(value) = self.change {
                        json!([{"widget":{"owner":1,"id":2},"kind":"change","value":value}])
                    } else {
                        json!([])
                    }
                }
                _ => return Err(Error::Unsupported("test engine query")),
            };
            Ok(serde_json::to_vec(&value).map_err(|error| Error::Io(error.to_string()))?)
        }
        fn storage(&mut self, _client: ClientId) -> CoreResult<Arc<dyn ClientStorage>> {
            Ok(Arc::new(Storage))
        }
        fn image_metadata(&mut self, _client: ClientId) -> CoreResult<Arc<dyn ImageMetadata>> {
            Ok(Arc::new(Images))
        }
        fn published_image_resource(
            &mut self, _client: ClientId, _path: &str,
        ) -> CoreResult<Option<Arc<dyn ImageResource>>> {
            self.image_lookups += 1;
            Ok(Some(Arc::new(TestImage([2, 2]))))
        }
        fn publish_image_resource(
            &mut self,
            _client: ClientId,
            id: u32,
            image: Arc<dyn ImageResource>,
        ) -> CoreResult<UploadedImage> {
            Ok(UploadedImage {
                path: VfsPath::new(Mount::Asset, &format!("decoded/{id}"))?,
                size: image.size(),
                opaque: image.opaque(),
            })
        }
        fn release_image_resource(&mut self, _client: ClientId, _path: &str) -> CoreResult<()> {
            Ok(())
        }
    }

    fn vm() -> QlieVm {
        let script = "layout.s";
        let assets = ["thumb.png", "track.png", "fill.png"]
            .into_iter()
            .map(|name| (name.into(), name.into()))
            .collect();
        let config = Config {
            script: script.into(),
            canvas: [640, 480],
            assets,
            parameters: Vec::new(),
            executable: None,
            loose_overrides: Vec::new(),
            pc_system_data_path: None,
        };
        let mut vm = QlieVm::new(ClientId(1), config).unwrap();
        let program = Program::parse_text(script, "").unwrap();
        vm.machine = Some(
            Machine::new(
                BTreeMap::from([(program.path.clone(), Arc::new(program))]),
                script,
            )
            .unwrap(),
        );
        vm.objects.insert(
            BAR_ID.into(),
            Object {
                kind: "bar".into(),
                layer: 2,
                thread: ThreadKind::Game,
                visible: true,
                gain: 1.,
                ..Default::default()
            },
        );
        vm
    }

    #[test]
    fn capture_keeps_game_and_clear_when_system_root_is_unpublished() {
        let mut vm = vm();
        let game = vm.root_layer_for(ThreadKind::Game);
        let system = vm.root_layer_for(ThreadKind::System);
        let mut host = Host { unpublished: Some(system), ..Default::default() };
        let clear = json!({"op":"clear","id":42,"color":[0,0,0,255]});
        let copy = |source| json!({"op":"copy_subtree","destination":42,"source":source,
                                    "rect":[0,0,640,480],"position":[0,0]});
        let commands = vec![clear.clone(), copy(game), copy(system)];
        assert!(vm.capture_scene(&mut host, commands.clone(), 0xffff, [true,true]).unwrap());
        assert_eq!(host.canvas_commands, vec![clear, copy(game)]);
        host.unpublished = None;
        host.canvas_commands.clear();
        assert!(vm.capture_scene(&mut host, commands.clone(), 0xffff, [true,true]).unwrap());
        assert_eq!(host.canvas_commands, commands);
    }

    fn load_bar(vm: &mut QlieVm, host: &mut Host, thumb: &str) {
        let args = [
            Value::Text(thumb.into()),
            Value::Text("track.png".into()),
            Value::Text("fill.png".into()),
            Value::Int(0),
        ];
        let mut machine = vm.machine.take().unwrap();
        let mut loaded = false;
        for _ in 0..100 {
            if vm
                .bar_method(host, &mut machine, BAR_ID, "l2", &args)
                .unwrap()
            {
                loaded = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(loaded, "l2 resource continuations did not complete");
        vm.bar_method(host, &mut machine, BAR_ID, "e", &[]).unwrap();
        vm.machine = Some(machine);
    }

    #[test]
    fn static_dual_texture_publishes_after_two_pending_frames() {
        let mut vm = vm();
        vm.objects.clear();
        vm.random = Some(animation_clock::RandomTable::new(1));
        let mut key = [0; 115];
        key[1] = 9; // Crossfade the two image members.
        key[10] = 1;
        key[36..39].fill(100);
        key[48] = 0xffffff;
        key[49] = 255;
        key[50] = 128;
        let mut bundle = super::frame_dirty_tests::bundle(&[key]);
        let mut object = Object {
            kind: "img".into(), layer: 7, created: true, visible: true,
            ..Default::default()
        };
        for slot in 0..2 {
            let name = format!("plane{slot}.png");
            object.images.push(Some(UploadedImage {
                path: VfsPath::new(Mount::Asset, &name).unwrap(),
                size: [2, 2], opaque: true,
            }));
            bundle.images.push(resources::Member {
                name, slot, metadata: json!({}), bytes: Arc::from([]),
                nested: None, model: None, scene_model: None,
            });
        }
        object.bundle = Some(bundle);
        vm.objects.insert("image".into(), object);
        let mut host = Host::default();
        for _ in 0..2 {
            update(&mut vm, &mut host).unwrap();
            assert!(vm.objects["image"].published_children.is_empty());
        }
        update(&mut vm, &mut host).unwrap();
        let layers = &vm.objects["image"].published_children;
        assert_eq!(layers.len(), 1);
        let crysirror_scene::layer::Paint::Image { asset, .. } =
            &layers[0].as_ref().unwrap().paint
        else {
            panic!("expected image paint");
        };
        assert_eq!(asset, "decoded/1");
        assert_eq!(host.image_lookups, 2, "both inputs acquired just once");
        assert_eq!(vm.next_image, 1);
        // Entering the animation traversal again would require its random state.
        vm.random = None;
        update(&mut vm, &mut host).unwrap();
    }

    #[test]
    fn glyph_surface_rule_mask_and_mosaic_request_engine_raster_view() {
        let mut vm = vm();
        vm.objects.clear();
        vm.random = Some(animation_clock::RandomTable::new(1));
        let mut message = message::Message::new(42, [320, 80]);
        message.created = true;

        let make_key = |kind: i32, progress: i32, power: i32, crop: [i32; 4]| {
            let mut key = [0; 115];
            key[1] = kind;
            key[9] = 0; // *MesSurface slot
            key[10] = 1; // rule mask slot
            key[20] = crop[0];
            key[21] = crop[1];
            key[22] = crop[2];
            key[23] = crop[3];
            key[36..39].fill(100);
            key[48] = 0xffffff;
            key[49] = 255;
            key[50] = progress;
            key[51] = power;
            key
        };
        let motions = [
            make_key(10, 128, 4, [80, 20, 160, 40]),
            make_key(10, 255, 4, [0, 0, 0, 0]),
            make_key(22, 64, 0, [0, 0, 0, 0]),
        ]
        .into_iter()
        .enumerate()
        .map(|(i, key)| animation::Motion {
            name: format!("m{i}"),
            duration_ms: 1_000,
            layers: vec![animation::Track {
                name: "t".into(),
                enabled: true,
                channel: 0,
                frames: vec![key],
            }],
        })
        .collect();
        let bundle = resources::Bundle {
            id: 1,
            animation: Arc::new(animation::Animation {
                size: [320, 80],
                depth: 1,
                motions,
                capture_both: false,
                external: [0.; 32],
                external_scale: [1.; 32],
                external_aliases: Vec::new(),
                memo: String::new(),
            }),
            images: vec![
                resources::Member {
                    name: "surface.png".into(),
                    slot: 0,
                    metadata: json!({"native_name": "*MesSurface"}),
                    bytes: Arc::from([]),
                    nested: None,
                    model: None,
                    scene_model: None,
                },
                resources::Member {
                    name: "rule.png".into(),
                    slot: 1,
                    metadata: json!({}),
                    bytes: Arc::from([]),
                    nested: None,
                    model: None,
                    scene_model: None,
                },
            ],
            sounds: Vec::new(),
        };

        let object = Object {
            kind: "msg".into(),
            layer: 7,
            created: true,
            visible: true,
            message: Some(message),
            bundle: Some(bundle),
            images: vec![
                None,
                Some(UploadedImage {
                    path: VfsPath::new(Mount::Asset, "rule.png").unwrap(),
                    size: [64, 64],
                    opaque: true,
                }),
            ],
            ..Default::default()
        };
        // Spatial rule mask with an active sub-rect crop uses a raster GlyphView
        // and maps primary_rect through UV instead of shifting glyph_view offset.
        vm.objects.insert("msg".into(), object);
        let mut host = Host::default();
        update(&mut vm, &mut host).unwrap();
        let layer = vm.objects["msg"].published_children[0].as_ref().unwrap();
        let crysirror_scene::layer::Paint::GlyphView {
            source,
            offset,
            raster_size,
            ..
        } = &layer.paint
        else {
            panic!("expected glyph_view");
        };
        assert_eq!(*source, 42);
        assert_eq!(*offset, [0.0, 0.0]);
        assert_eq!(*raster_size, Some([320, 80]));
        assert!(layer.source_crop.is_none());
        assert_eq!(layer.uv, Some([0.25, 0.25, 0.75, 0.75]));
        let mask = layer.filter.as_ref().unwrap().mask.as_ref().unwrap();
        assert_eq!(mask.asset, "rule.png");
        assert_eq!(mask.offset, 640.0);
        assert_eq!(mask.scale, -4.0);
        assert!(mask.preserve_source_alpha);

        // At the fully visible endpoint (mask_progress == 255), stay on the
        // lightweight non-raster GlyphView path.
        vm.objects.get_mut("msg").unwrap().motion = 1;
        update(&mut vm, &mut host).unwrap();
        let layer = vm.objects["msg"].published_children[0].as_ref().unwrap();
        let crysirror_scene::layer::Paint::GlyphView { raster_size, .. } = &layer.paint else {
            panic!("expected glyph_view");
        };
        assert!(raster_size.is_none());
        assert_eq!(layer.source_crop, Some([0.0, 0.0, 320.0, 80.0]));

        // Mosaic distortion (kind 22) on a glyph surface also uses raster_size.
        vm.objects.get_mut("msg").unwrap().motion = 2;
        update(&mut vm, &mut host).unwrap();
        let layer = vm.objects["msg"].published_children[0].as_ref().unwrap();
        let crysirror_scene::layer::Paint::GlyphView { raster_size, .. } = &layer.paint else {
            panic!("expected glyph_view");
        };
        assert_eq!(*raster_size, Some([320, 80]));
        assert!(matches!(
            layer.filter.as_ref().unwrap().distortion,
            Some(crysirror_scene::layer::Distortion::Quantized { .. })
        ));
    }

    fn set_value(vm: &mut QlieVm, host: &mut Host, value: i32, duration: i32) {
        let mut machine = vm.machine.take().unwrap();
        vm.bar_method(
            host,
            &mut machine,
            BAR_ID,
            "v",
            &[Value::Int(value), Value::Int(duration)],
        )
        .unwrap();
        vm.machine = Some(machine);
    }

    fn fill_bundle(vm: &mut QlieVm) {
        let id = vm.objects[BAR_ID].properties["bar/fill_id"][0].text();
        vm.objects.get_mut(&id).unwrap().bundle = Some(resources::Bundle {
            id: 0,
            animation: Arc::new(animation::Animation {
                size: [200, 20],
                depth: 0,
                motions: vec![animation::Motion {
                    name: String::new(),
                    duration_ms: 100,
                    layers: Vec::new(),
                }],
                capture_both: false,
                external: [0.; 32],
                external_scale: [1.; 32],
                external_aliases: Vec::new(),
                memo: String::new(),
            }),
            images: Vec::new(),
            sounds: Vec::new(),
        });
    }

    #[test]
    fn image_position_query_keeps_last_commanded_target() {
        let mut vm = vm();
        let id = "object/image";
        vm.objects.insert(
            id.into(),
            Object {
                kind: "img".into(),
                layer: 7,
                thread: ThreadKind::Game,
                created: true,
                visible: true,
                position: [580, 1125, 100],
                gain: 1.,
                ..Default::default()
            },
        );
        let mut host = Host {
            now: 1000,
            ..Default::default()
        };
        let mut machine = vm.machine.take().unwrap();
        machine.scope = id.into();
        machine.object_types.insert(id.into(), "img".into());
        let instruction = Instruction {
            op: "?p".into(),
            args: Vec::new(),
            line: 0,
            end: None,
            alternate: None,
            preprocess: false,
        };
        vm.object_method(&mut host, &mut machine, &instruction)
            .unwrap();
        assert_eq!(machine.value("resultint[0]").unwrap().integer().unwrap(), 580);
        assert_eq!(machine.value("resultint[1]").unwrap().integer().unwrap(), 1125);
        assert_eq!(machine.value("resultint[2]").unwrap().integer().unwrap(), 100);
    }

    #[test]
    fn system_button_callback_is_prioritized_during_frame_event() {
        let mut vm = vm();
        let id = "object/config";
        vm.objects.insert(
            id.into(),
            Object {
                properties: BTreeMap::from([(
                    "us".into(),
                    vec![Value::Text("@@!Config".into())],
                )]),
                ..Default::default()
            },
        );
        vm.button_callbacks.push_back(id.into());
        vm.frame_event = Some(FrameEvent {
            depth: 0,
            wait: None,
            poll: None,
            scope: String::new(),
            selection: Vec::new(),
            scope_next: 0,
        });
        vm.last_frame_event = Some(1000);
        assert!(vm.pending_system_button());
        vm.objects.get_mut(id).unwrap().properties.insert(
            "us".into(),
            vec![
                Value::Text("@@!Local".into()),
                Value::Text(String::new()),
                Value::Text("self".into()),
            ],
        );
        assert!(!vm.pending_system_button());
    }

    #[test]
    fn button_and_scrollbar_polls_use_the_active_input_thread() {
        let mut vm = vm();
        let input = QlieVm::builtin("inp", ThreadKind::System);
        vm.objects.insert(
            input.clone(),
            Object {
                kind: "inp".into(),
                thread: ThreadKind::System,
                ..Default::default()
            },
        );
        vm.objects.insert(
            "object/config".into(),
            Object {
                kind: "btn".into(),
                layer: 7,
                thread: ThreadKind::Game,
                ui_registered: true,
                properties: BTreeMap::from([(
                    "input/pending_click".into(),
                    vec![Value::Int(1)],
                )]),
                ..Default::default()
            },
        );
        vm.objects.insert(
            "object/scroll".into(),
            Object {
                kind: "bar".into(),
                layer: 8,
                thread: ThreadKind::Game,
                ui_registered: true,
                properties: BTreeMap::from([(
                    "bar/pending_change".into(),
                    vec![Value::Int(1)],
                )]),
                ..Default::default()
            },
        );
        let mut host = Host {
            now: 1000,
            ..Default::default()
        };
        let mut machine = vm.machine.take().unwrap();
        machine.scope = input.clone();
        machine.object_types.insert(input, "inp".into());
        let instruction = |op: &str| Instruction {
            op: op.into(),
            args: Vec::new(),
            line: 0,
            end: None,
            alternate: None,
            preprocess: false,
        };
        vm.object_method(&mut host, &mut machine, &instruction("gbc"))
            .unwrap();
        assert_eq!(
            machine.value("resultobj[0]").unwrap().text(),
            "object/config"
        );
        vm.object_method(&mut host, &mut machine, &instruction("gsc"))
            .unwrap();
        assert_eq!(
            machine.value("resultobj[0]").unwrap().text(),
            "object/scroll"
        );
    }

    #[test]
    fn discarding_system_objects_handles_recursively_freed_bar_parts() {
        let mut vm = vm();
        let child = "system/scroll/bar/thumb";
        vm.objects.insert(
            "system/scroll".into(),
            Object {
                kind: "bar".into(),
                layer: 40,
                thread: ThreadKind::System,
                created: true,
                properties: BTreeMap::from([(
                    "bar/thumb_id".into(),
                    vec![Value::Text(child.into())],
                )]),
                ..Default::default()
            },
        );
        vm.objects.insert(
            child.into(),
            Object {
                kind: "img".into(),
                layer: 41,
                thread: ThreadKind::System,
                created: true,
                ..Default::default()
            },
        );
        let mut host = Host {
            now: 1000,
            ..Default::default()
        };
        vm.discard_system_objects(&mut host).unwrap();
        assert!(!vm.objects.contains_key("system/scroll"));
        assert!(!vm.objects.contains_key(child));
    }

    #[test]
    fn sound_replacement_without_animation_bundle_keeps_vm_running() {
        let mut vm = vm();
        let id = "object/window";
        vm.objects.insert(
            id.into(),
            Object {
                kind: "img".into(),
                layer: 9,
                thread: ThreadKind::Game,
                ..Default::default()
            },
        );
        let mut host = Host {
            now: 1000,
            ..Default::default()
        };
        let mut machine = vm.machine.take().unwrap();
        machine.scope = id.into();
        machine.object_types.insert(id.into(), "img".into());
        let instruction = Instruction {
            op: "ls".into(),
            args: vec!["0".into(), "\"track.png\"".into()],
            line: 0,
            end: None,
            alternate: None,
            preprocess: false,
        };
        let mut completed = false;
        for _ in 0..100 {
            if vm
                .object_method(&mut host, &mut machine, &instruction)
                .unwrap()
            {
                completed = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(completed, "sound replacement continuation did not complete");
        assert_eq!(vm.objects[id].properties["ls/0"][0].text(), "track.png");
        vm.machine = Some(machine);
    }

    #[test]
    fn hidden_bar_does_not_require_loaded_resources() {
        let mut vm = vm();
        let bar = vm.objects.get_mut(BAR_ID).unwrap();
        bar.created = true;
        bar.visible = false;
        let mut host = Host {
            now: 1000,
            ..Default::default()
        };
        let mut commands = Vec::new();
        let mut ui = Vec::new();
        update_bars(&mut vm, &mut host, &mut commands, &mut ui).unwrap();
        assert!(commands.is_empty());
        assert!(ui.is_empty());
    }

    #[test]
    fn abmp_bar_track_publishes_group_carrier_instead_of_stretching_bitmap() {
        let mut vm = vm();
        let bar = vm.objects.get_mut(BAR_ID).unwrap();
        bar.created = true;
        bar.visible = true;
        bar.position = [100, 200, 100];
        bar.properties
            .insert("bar/track_id".into(), vec![Value::Text("bar/track".into())]);
        let anim = Arc::new(animation::Animation {
            size: [308, 18],
            depth: 0,
            motions: vec![],
            capture_both: false,
            external: [0.; 32],
            external_scale: [1.; 32],
            external_aliases: vec![],
            memo: String::new(),
        });
        vm.objects.insert(
            "bar/track".into(),
            Object {
                kind: "img".into(),
                layer: 51,
                thread: ThreadKind::Game,
                properties: BTreeMap::from([
                    ("bar/owner".into(), vec![Value::Text(BAR_ID.into())]),
                    ("bar/part".into(), vec![Value::Text("track".into())]),
                ]),
                bundle: Some(resources::Bundle {
                    id: 7,
                    animation: anim,
                    images: vec![resources::Member {
                        name: "track".into(),
                        bytes: Arc::from([]),
                        metadata: json!({}),
                        slot: 0,
                        nested: None,
                        model: None,
                        scene_model: None,
                    }],
                    sounds: vec![],
                }),
                images: vec![Some(UploadedImage {
                    path: crysirror_core::path::VfsPath::new(
                        crysirror_core::path::Mount::Asset,
                        "__img/track",
                    )
                    .unwrap(),
                    size: [328, 52],
                    opaque: false,
                })],
                ..Default::default()
            },
        );
        let mut host = Host {
            now: 1000,
            ..Default::default()
        };
        let mut commands = Vec::new();
        let mut ui = Vec::new();
        update_bars(&mut vm, &mut host, &mut commands, &mut ui).unwrap();
        assert_eq!(commands.len(), 1);
        let crysirror_scene::layer::LayerCommand::Put { layer } = &commands[0] else {
            panic!("expected Put layer command");
        };
        assert!(matches!(layer.paint, crysirror_scene::layer::Paint::Group { .. }));
        assert_eq!(layer.rect, [0., 0., 308., 18.]);
        assert!(vm.objects["bar/track"].visible);
        assert_eq!(vm.objects["bar/track"].position[2], 100);
    }

    #[test]
    fn ui_dirty_checks_suppress_unchanged_steady_state_batches() {
        use std::cell::RefCell;

        struct RecordingHost {
            now: u64,
            ui_batches: RefCell<Vec<serde_json::Value>>,
        }
        impl FileSystem for RecordingHost {
            fn read(&mut self, _: ClientId, _: &VfsPath) -> CoreResult<Vec<u8>> {
                Err(Error::NotFound)
            }
            fn write_atomic(&mut self, _: ClientId, _: &VfsPath, _: &[u8]) -> CoreResult<()> {
                Ok(())
            }
        }
        impl HostServices for RecordingHost {
            fn now_ms(&self) -> u64 {
                self.now
            }
            fn submit(&mut self, _: ClientId, _: &[crysirror_core::state::Command]) -> CoreResult<()> {
                Ok(())
            }
            fn submit_engine(&mut self, _: ClientId, _: u32, data: &[u8]) -> CoreResult<()> {
                let batch: serde_json::Value =
                    serde_json::from_slice(data).map_err(|e| Error::Io(e.to_string()))?;
                if let Some(ui) = batch.get("ui").and_then(|v| v.as_array()) {
                    if !ui.is_empty() {
                        self.ui_batches.borrow_mut().extend(ui.iter().cloned());
                    }
                }
                Ok(())
            }
            fn query_engine(&mut self, _: ClientId, query: EngineQuery) -> CoreResult<Vec<u8>> {
                let value = match query {
                    EngineQuery::UiInteraction(_) => serde_json::Value::Null,
                    EngineQuery::UiSubtreeEvents(_) => json!([]),
                    EngineQuery::Layer(_) => json!({"rect":[0.,0.,100.,20.]}),
                    _ => return Err(Error::Unsupported("test query")),
                };
                serde_json::to_vec(&value).map_err(|e| Error::Io(e.to_string()))
            }
        }

        let mut vm = vm();
        vm.objects.insert(
            "menu_btn".into(),
            Object {
                kind: "btn".into(),
                layer: 50,
                thread: ThreadKind::Game,
                created: true,
                visible: true,
                hit_bounds: Some([10., 10., 80., 30.]),
                hit_mask: Some(crysirror_scene::ui::WidgetHitMask {
                    size: [1, 1],
                    coverage: Arc::from([255u8]),
                    threshold: 1,
                    strict_bounds: false,
                    source_from_local: None,
                    regions: Vec::new(),
                }),
                gain: 1.,
                ..Default::default()
            },
        );
        let mut host = RecordingHost {
            now: 100,
            ui_batches: RefCell::new(Vec::new()),
        };

        super::update(&mut vm, &mut host).unwrap();
        assert!(!host.ui_batches.borrow().is_empty());

        host.ui_batches.borrow_mut().clear();
        super::update(&mut vm, &mut host).unwrap();
        assert!(
            host.ui_batches.borrow().is_empty(),
            "unchanged steady-state tick emitted redundant UI batches"
        );
    }

    #[test]
    fn shared_hit_mask_plane_cache_reuses_coverage_across_objects() {
        let baseline = hit_coverage_bytes();
        let mut vm = vm();
        let img = UploadedImage {
            path: VfsPath::new(Mount::Asset, "__image_resource/1-1").unwrap(),
            size: [4, 4],
            opaque: false,
        };
        vm.published_image_refs
            .insert(img.path.relative().to_owned(), 2);
        let plane = crysirror_scene::ui::WidgetHitMask {
            size: [4, 4],
            coverage: Arc::from(vec![255u8; 16]),
            threshold: 1,
            strict_bounds: false,
            source_from_local: None,
            regions: Vec::new(),
        };
        reserve_hit_coverage(16).unwrap();
        vm.hit_mask_plane_cache
            .insert(img.path.relative().to_owned(), plane);
        vm.hit_mask_plane_bytes = 16;
        vm.hit_mask_plane_order
            .push_back(img.path.relative().to_owned());

        let mut host = Host {
            image_lookups: 0,
            now: 100,
            change: None,
            ..Default::default()
        };
        assert_eq!(hit_coverage_bytes(), baseline + 16);
        vm.release_published_image(&mut host, img.path.relative())
            .unwrap();
        // Second owner still holds a ref: shared coverage stays resident.
        assert_eq!(hit_coverage_bytes(), baseline + 16);

        vm.release_published_image(&mut host, img.path.relative())
            .unwrap();
        // Final owner released: shared coverage is evicted cleanly.
        assert_eq!(hit_coverage_bytes(), baseline);
    }

    #[test]
    fn nested_bundle_out_of_range_motion_falls_back_to_motion_zero() {
        let mut vm = vm();
        vm.random = Some(animation_clock::RandomTable::new(1));

        let mut nested_key = [0i32; 115];
        nested_key[0] = 0;
        nested_key[1] = 4; // nested bundle selector
        nested_key[9] = 0;
        nested_key[97] = 13; // out-of-range motion index for 1-motion child bundle
        nested_key[36] = 100;
        nested_key[37] = 100;
        nested_key[38] = 100;
        nested_key[49] = 255;

        let mut leaf_key = [0i32; 115];
        leaf_key[0] = 0;
        leaf_key[1] = 0;
        leaf_key[36] = 100;
        leaf_key[37] = 100;
        leaf_key[38] = 100;
        leaf_key[49] = 255;

        let child_one_motion = resources::Bundle {
            id: 2,
            animation: Arc::new(animation::Animation {
                size: [100, 100],
                depth: 0,
                motions: vec![animation::Motion {
                    name: "m0".into(),
                    duration_ms: 1000,
                    layers: vec![animation::Track {
                        name: "leaf".into(),
                        enabled: true,
                        channel: 0,
                        frames: vec![leaf_key],
                    }],
                }],
                capture_both: false,
                external: [0.; 32],
                external_scale: [1.; 32],
                external_aliases: Vec::new(),
                memo: String::new(),
            }),
            images: Vec::new(),
            sounds: Vec::new(),
        };

        let child_zero_motions = resources::Bundle {
            id: 3,
            animation: Arc::new(animation::Animation {
                size: [50, 50],
                depth: 0,
                motions: Vec::new(),
                capture_both: false,
                external: [0.; 32],
                external_scale: [1.; 32],
                external_aliases: Vec::new(),
                memo: String::new(),
            }),
            images: Vec::new(),
            sounds: Vec::new(),
        };

        let parent_bundle = resources::Bundle {
            id: 1,
            animation: Arc::new(animation::Animation {
                size: [640, 480],
                depth: 0,
                motions: vec![animation::Motion {
                    name: "root".into(),
                    duration_ms: 1000,
                    layers: vec![animation::Track {
                        name: "nested".into(),
                        enabled: true,
                        channel: 0,
                        frames: vec![nested_key],
                    }],
                }],
                capture_both: false,
                external: [0.; 32],
                external_scale: [1.; 32],
                external_aliases: Vec::new(),
                memo: String::new(),
            }),
            images: vec![resources::Member {
                name: "child".into(),
                metadata: serde_json::json!({"kind": 0}),
                bytes: Arc::from([]),
                slot: 0,
                nested: Some(Box::new(child_one_motion)),
                model: None,
                scene_model: None,
            }],
            sounds: Vec::new(),
        };

        vm.objects.insert(
            "anim_obj".into(),
            Object {
                kind: "img".into(),
                layer: 30,
                thread: ThreadKind::Game,
                created: true,
                visible: true,
                gain: 1.,
                bundle: Some(parent_bundle),
                ..Default::default()
            },
        );
        vm.objects.insert(
            "empty_motion_obj".into(),
            Object {
                kind: "img".into(),
                layer: 31,
                thread: ThreadKind::Game,
                created: true,
                visible: true,
                gain: 1.,
                bundle: Some(child_zero_motions),
                ..Default::default()
            },
        );

        let mut host = Host {
            image_lookups: 0,
            now: 100,
            change: None,
            ..Default::default()
        };
        super::update(&mut vm, &mut host).unwrap();
    }

    #[test]
    fn external_animation_string_uses_root_rep_aliases_and_defaults_to_zero() {
        let mut vm = vm();
        vm.random = Some(animation_clock::RandomTable::new(1));

        let mut parent_key = [0i32; 115];
        parent_key[1] = 4;
        parent_key[9] = 0;
        parent_key[36] = 100;
        parent_key[37] = 100;
        parent_key[38] = 100;
        parent_key[49] = 255;

        let mut child_key = [0i32; 115];
        child_key[1] = 1; // solid/primitive rect node so position is published
        child_key[33] = 0x10000001; // external[1]
        child_key[36] = 100;
        child_key[37] = 100;
        child_key[38] = 100;
        child_key[49] = 255;

        let child = resources::Bundle {
            id: 12,
            animation: Arc::new(animation::Animation {
                size: [100, 100],
                depth: 0,
                motions: vec![animation::Motion {
                    name: "m0".into(),
                    duration_ms: 1000,
                    layers: vec![animation::Track {
                        name: "child_track".into(),
                        enabled: true,
                        channel: 0,
                        frames: vec![child_key],
                    }],
                }],
                capture_both: false,
                external: [0.; 32],
                external_scale: [1.; 32],
                external_aliases: Vec::new(),
                memo: String::new(),
            }),
            images: Vec::new(),
            sounds: Vec::new(),
        };

        let parent = resources::Bundle {
            id: 11,
            animation: Arc::new(animation::Animation {
                size: [640, 480],
                depth: 0,
                motions: vec![animation::Motion {
                    name: "root".into(),
                    duration_ms: 1000,
                    layers: vec![animation::Track {
                        name: "parent_track".into(),
                        enabled: true,
                        channel: 0,
                        frames: vec![parent_key],
                    }],
                }],
                capture_both: false,
                external: [0.; 32],
                external_scale: [1.; 32],
                external_aliases: vec![
                    ("def".into(), "0".into()),
                    ("route_b".into(), "42".into()),
                ],
                memo: String::new(),
            }),
            images: vec![resources::Member {
                name: "child".into(),
                metadata: serde_json::json!({"kind": 0}),
                bytes: Arc::from([]),
                slot: 0,
                nested: Some(Box::new(child)),
                model: None,
                scene_model: None,
            }],
            sounds: Vec::new(),
        };

        let mut obj = Object {
            kind: "img".into(),
            layer: 40,
            thread: ThreadKind::Game,
            created: true,
            visible: true,
            gain: 1.,
            bundle: Some(parent),
            ..Default::default()
        };
        obj.properties
            .insert("exv/1".into(), vec![Value::Text("route_b".into())]);
        vm.objects.insert("alias_obj".into(), obj);

        let mut host = Host {
            image_lookups: 0,
            now: 100,
            change: None,
            ..Default::default()
        };
        super::update(&mut vm, &mut host).unwrap();
        // Child node inherits root `*rep` alias `"route_b" -> 42` without failing.
        assert_eq!(
            vm.objects["alias_obj"].published_children[1]
                .as_ref()
                .unwrap()
                .rect[0],
            42.0
        );

        // Empty and unknown labels fall back cleanly to 0.0 (matching Delphi StrToFloatDef).
        for raw in ["", "unmapped_label", "$ZZZ", "NaN"] {
            vm.objects
                .get_mut("alias_obj")
                .unwrap()
                .properties
                .insert("exv/1".into(), vec![Value::Text(raw.into())]);
            super::update(&mut vm, &mut host).unwrap();
            assert_eq!(
                vm.objects["alias_obj"].published_children[1]
                    .as_ref()
                    .unwrap()
                    .rect[0],
                0.0
            );
        }
    }

    #[test]
    fn oversized_solid_fill_from_unrecognized_selector_validates_in_scene() {
        let mut vm = vm();
        vm.config.canvas = [1920, 1080];
        vm.random = Some(animation_clock::RandomTable::new(1));

        let mut f0 = [0i32; 115];
        f0[0] = 0;
        f0[1] = 1; // solid fill rect
        f0[36] = 0x10000107; // internal viewport width
        f0[37] = 0x10000108; // internal viewport height
        f0[38] = 100;
        f0[48] = 0xffffff;
        f0[49] = 255;

        let mut f1 = f0;
        f1[0] = 120;
        f1[28] = 50; // centered anchor to verify pivot scaling
        f1[29] = 50;
        f1[33] = 960;
        f1[34] = 540;
        f1[36] = 0x15000107; // unrecognized selector >= 0x10000000 -> clamps to 0xFFFFFF
        f1[37] = 0x15000108;

        let bundle = resources::Bundle {
            id: 99,
            animation: Arc::new(animation::Animation {
                size: [1920, 1080],
                depth: 0,
                motions: vec![animation::Motion {
                    name: "m0".into(),
                    duration_ms: 500,
                    layers: vec![animation::Track {
                        name: "fill".into(),
                        enabled: true,
                        channel: 0,
                        frames: vec![f0, f1],
                    }],
                }],
                capture_both: false,
                external: [0.; 32],
                external_scale: [1.; 32],
                external_aliases: Vec::new(),
                memo: String::new(),
            }),
            images: Vec::new(),
            sounds: Vec::new(),
        };

        vm.objects.insert(
            "flash".into(),
            Object {
                kind: "img".into(),
                layer: 50,
                thread: ThreadKind::Game,
                created: true,
                visible: true,
                gain: 1.,
                bundle: Some(bundle),
                ..Default::default()
            },
        );

        let mut host = Host {
            image_lookups: 0,
            now: 0,
            change: None,
            ..Default::default()
        };
        let validate_child =
            |raw: &Option<crysirror_scene::layer::LayerSpec>| -> crysirror_scene::layer::LayerSpec {
                let mut spec = raw.as_ref().unwrap().clone();
                spec.parent = None;
                spec.paint.validate().expect("paint valid");
                spec.transform.validate().expect("transform valid");
                assert!(
                    spec.rect.iter().all(|v| v.is_finite() && v.abs() <= 1_000_000.)
                        && spec.rect[2] > 0.
                        && spec.rect[3] > 0.,
                    "rect valid: {:?}",
                    spec.rect
                );
                spec
            };

        // Frame 0 also samples frame 1 as the lookahead key; must not fail.
        super::update(&mut vm, &mut host).unwrap();
        let child0 = validate_child(&vm.objects["flash"].published_children[0]);
        assert_eq!(child0.rect[2] * child0.transform.scale_x, 1921.0);
        assert_eq!(child0.rect[3] * child0.transform.scale_y, 1081.0);

        // Frame 1 activates the 0xFFFFFF-clamped solid fill; factored quad must
        // pass crysirror-scene validation and preserve exact native dimensions.
        host.now = 150;
        super::update(&mut vm, &mut host).unwrap();
        let child1 = validate_child(&vm.objects["flash"].published_children[0]);
        assert_eq!(child1.rect[2] * child1.transform.scale_x, 16_777_215.0);
        assert_eq!(child1.rect[3] * child1.transform.scale_y, 16_777_215.0);
        assert_eq!(child1.rect[0] + child1.transform.pivot_x, 960.0);
        assert_eq!(child1.rect[1] + child1.transform.pivot_y, 540.0);
    }

    #[test]
    fn legacy_model_shares_screen_z_space_without_double_reflection() {
        use crysirror_scene::{
            canvas_lens::CanvasLens,
            layer::{Blend, SpriteTransform},
            legacy_mesh::{self, Face, Material, Model, Object as MeshObject, Scene},
            projection::sprite_model_matrix,
        };

        let mut vm = vm();
        vm.config.canvas = [1280, 720];
        vm.random = Some(animation_clock::RandomTable::new(1));

        // Synthetic quad spanning X=[-100,100], Y=0, Z=[-100,100] after TQMO
        // v1.0 legacy upgrade ([1,-1,1] basis + corner swap (1,3)).
        let upgraded_verts = vec![
            [-100., 0., -100.],
            [100., 0., -100.],
            [100., 0., 100.],
            [-100., 0., 100.],
        ];
        let scene_model = Arc::new(Model {
            scene: Scene {
                ambient_argb: [1., 0.25, 0.25, 0.25],
                light_direction: [0., 0., 1.],
                specular_argb: [1.; 4],
                fog_near: 100_000.,
                fog_far: 100_000.,
                fog_power: 1.,
                fog_argb: [1., 0., 0., 0.],
                fog_axes: [0., 0., 1.],
                fog_origin: [0.; 3],
            },
            materials: vec![Material {
                shader: 1,
                vertex_color: false,
                color_argb: [1.; 4],
                diffuse: 1.,
                ambient: 0.,
                emission: 0.,
                specular: 0.,
                power: 0.,
                blend: Blend::Normal,
                linear: false,
            }],
            objects: vec![MeshObject {
                visible: true,
                vertices: upgraded_verts,
                faces: vec![Face {
                    corners: 4,
                    material: 0,
                    vertices: [0, 1, 2, 3],
                    uvs: [[0., 0.], [1., 0.], [1., 1.], [0., 1.]],
                    color_argb: [1.; 4],
                    normal: [0., -1., 0.],
                }],
            }],
        });

        let mut model_key = [0i32; 115];
        model_key[1] = 18;
        model_key[9] = 0;
        model_key[36] = 100;
        model_key[37] = 100;
        model_key[38] = 100;
        model_key[39] = -90;
        model_key[49] = 255;
        model_key[97] = 255;

        let child = resources::Bundle {
            id: 22,
            animation: Arc::new(animation::Animation {
                size: [0, 0],
                depth: 0,
                motions: vec![animation::Motion {
                    name: "m0".into(),
                    duration_ms: 1000,
                    layers: vec![animation::Track {
                        name: "model_track".into(),
                        enabled: true,
                        channel: 0,
                        frames: vec![model_key],
                    }],
                }],
                capture_both: false,
                external: [0.; 32],
                external_scale: [1.; 32],
                external_aliases: Vec::new(),
                memo: String::new(),
            }),
            images: vec![resources::Member {
                name: "quad.mqo".into(),
                metadata: serde_json::json!({"kind": 8}),
                bytes: Arc::from([]),
                slot: 1,
                nested: None,
                model: None,
                scene_model: Some(scene_model),
            }],
            sounds: Vec::new(),
        };

        let mut parent_key = [0i32; 115];
        parent_key[1] = 4;
        parent_key[9] = 0;
        parent_key[33] = 640;
        parent_key[34] = 360;
        parent_key[35] = -600;
        parent_key[36] = 500;
        parent_key[37] = 600;
        parent_key[38] = 500;
        parent_key[49] = 255;

        let parent = resources::Bundle {
            id: 21,
            animation: Arc::new(animation::Animation {
                size: [1280, 720],
                depth: 0,
                motions: vec![animation::Motion {
                    name: "root".into(),
                    duration_ms: 1000,
                    layers: vec![animation::Track {
                        name: "nested_track".into(),
                        enabled: true,
                        channel: 0,
                        frames: vec![parent_key],
                    }],
                }],
                capture_both: false,
                external: [0.; 32],
                external_scale: [1.; 32],
                external_aliases: Vec::new(),
                memo: String::new(),
            }),
            images: vec![resources::Member {
                name: "backdrop".into(),
                metadata: serde_json::json!({"kind": 6}),
                bytes: Arc::from([]),
                slot: 0,
                nested: Some(Box::new(child)),
                model: None,
                scene_model: None,
            }],
            sounds: Vec::new(),
        };

        vm.objects.insert(
            "model_obj".into(),
            Object {
                kind: "img".into(),
                layer: 50,
                thread: ThreadKind::Game,
                created: true,
                visible: true,
                gain: 1.,
                bundle: Some(parent),
                ..Default::default()
            },
        );
        let mut host = Host {
            image_lookups: 0,
            now: 0,
            change: None,
            ..Default::default()
        };
        super::update(&mut vm, &mut host).unwrap();

        let published = &vm.objects["model_obj"].published_children;
        assert_eq!(published.len(), 2);
        let parent_layer = published[0].as_ref().unwrap();
        let model_layer = published[1].as_ref().unwrap();
        let crysirror_scene::layer::Paint::LegacyMesh { spec } = &model_layer.paint else {
            panic!("expected legacy_mesh");
        };
        assert!(
            spec.post_transform.is_none(),
            "model must stay in screen Z space without a second Z reflection"
        );
        let parent_tf = &parent_layer.transform;
        let model_tf = &model_layer.transform;
        let root_tf = SpriteTransform {
            z: 1000.,
            canvas_projection: Some(CanvasLens {
                model_rotation_offset: [0.; 3],
                plane: 1000.,
                near: 50.,
                far: 5000.,
                near_clamp: true,
                affine_uv: true,
                signed_16_xy: false,
            }),
            ..Default::default()
        };
        let parent_rect = parent_layer.rect;
        let model_rect = model_layer.rect;
        let world_matrix = sprite_model_matrix(&root_tf, 0., 0.)
            * sprite_model_matrix(parent_tf, parent_rect[0], parent_rect[1])
            * sprite_model_matrix(model_tf, model_rect[0], model_rect[1]);

        let frame = legacy_mesh::evaluate(spec, world_matrix, &root_tf, vm.config.canvas).unwrap();
        assert_eq!(frame.parts.len(), 1, "front-facing quad must not be culled");
        let xs: Vec<f32> = frame.parts[0]
            .vertices
            .iter()
            .map(|v| v.position[0])
            .collect();
        let min_x = xs.iter().copied().fold(f32::INFINITY, f32::min);
        let max_x = xs.iter().copied().fold(f32::NEG_INFINITY, f32::max);
        // At z = 1000 + (-600) = 400 (plane=1000 -> scale 2.5), X=[-500,+500]
        // projects to [-610, +1890], filling the 1280px canvas. A double Z flip
        // would push z to 1600 and shrink X into [+327.5, +952.5].
        assert!((min_x - -610.).abs() < 1e-2, "min_x={min_x}");
        assert!((max_x - 1890.).abs() < 1e-2, "max_x={max_x}");
    }

}

pub(super) fn update(vm: &mut QlieVm, h: &mut dyn HostServices) -> Result<()> {
    vm.frame_counter = vm.frame_counter.saturating_add(1);
    vm.frame_tick = vm.frame_tick.saturating_add(1);
    let host_now = h.now_ms();
    vm.update_slot_overrides(h)?;
    let channels: BTreeMap<u32, u32> = vm
        .objects
        .values()
        .filter_map(|o| o.wave_channel)
        .map(|index| {
            let channel = vm
                .machine
                .as_ref()
                .and_then(|machine| machine.value(&format!("snd[{index}]")).ok())
                .and_then(|value| vm.objects.get(&value.text()))
                .map(|sound| sound.channel)
                .unwrap_or(0);
            (index, channel)
        })
        .collect();
    // Dirty-frame gate. The fingerprint samples every input the rebuild below
    // reads, so an unchanged frame skips the bar republication, the per-object
    // traversal/collision pass and the UI updates; a changed value, a sampled
    // clock or a changed input forces the full refresh. Coverage audit: object
    // identity and flags, pose/layer state, the property value domain, the two
    // goto tables, cached clock digests, a pending hit-mask job, the wave
    // channel mapping, the reader thread, the pause state, the button wait and
    // the input frame; objects that sample the reader clock (native motion,
    // media, wave/audio tickets, `tmp`/`ost`, generators, bar tweens, running
    // animation clocks) also carry the host clock, so engine-side motion those
    // objects drive cannot go stale behind an idle frame.
    let ui_revision: u64 = h
        .query_engine(vm.client, EngineQuery::UiRevision)
        .ok()
        .and_then(|raw| serde_json::from_slice(&raw).ok())
        .unwrap_or(0);
    let fingerprint = sample_frame_inputs(vm, host_now, &channels, ui_revision);
    let rebuild = vm
        .frame_inputs
        .is_none_or(|previous| should_rebuild(previous, fingerprint));
    if !rebuild {
        return Ok(());
    }
    vm.frame_inputs = Some(fingerprint);
    let frozen_game_ms = vm.game_pause_ms;
    let mut frozen_random = vm.paused_random.clone();
    let input_thread = vm.input_thread();
    let widget_roots = [vm.root_layer_for(ThreadKind::Game), vm.root_layer_for(ThreadKind::System)];
    let mut commands: Vec<crysirror_scene::layer::LayerCommand> = Vec::new();
    let mut ui: Vec<crysirror_scene::ui::UiCommand> = Vec::new();
    update_bars(vm, h, &mut commands, &mut ui)?;
    // Scrollbar part roots must exist before parts query their hierarchy.
    if !commands.is_empty() || !ui.is_empty() {
        vm.submit_batch(
            h,
            crysirror_scene::ServiceBatch {
                layers: std::mem::take(&mut commands),
                ui: std::mem::take(&mut ui),
                ..Default::default()
            },
        )?;
    }
    let message_alpha = vm
        .objects
        .values()
        .find(|o| o.kind == "cfg")
        .map(|o| {
            std::array::from_fn(|i| {
                o.properties
                    .get(&format!("ma/{i}"))
                    .and_then(|v| v.first())
                    .and_then(|v| v.integer().ok())
                    .unwrap_or(255)
                    .clamp(0, 255) as u8
            })
        })
        .unwrap_or([255; 4]);
    let input_masks: [i32; 2] = [ThreadKind::Game, ThreadKind::System].map(|thread| {
        vm.objects
            .get(&QlieVm::builtin("sys", thread))
            .and_then(|s| s.properties.get("in"))
            .and_then(|v| v.first())
            .and_then(|v| v.integer().ok())
            .unwrap_or(0xFFFFFFF)
    });
    let output_masks: [i32; 2] =
        [ThreadKind::Game, ThreadKind::System].map(|thread| vm.output_mask_for(thread));
    let sys_flags: [[i32; 4]; 2] =
        [ThreadKind::Game, ThreadKind::System].map(|thread| sys_flags_for(vm, thread));
    let game_view_mode = sys_flags[0][3] == 1;
    let ds_pointer = vm.effective_display_space_pointer();
    let ds_suppress_widgets = vm.display_space.suppress_left_until_release;
    // 6B1E04 updates objects with pri > 0, then 0, then < 0, each in list order.
    let mut order: Vec<(u8, String)> = vm
        .objects
        .iter()
        .map(|(id, o)| {
            let pri = o
                .properties
                .get("pri")
                .and_then(|v| v.first())
                .and_then(|v| v.integer().ok())
                .unwrap_or(0);
            (if pri > 0 { 0 } else if pri == 0 { 1 } else { 2 }, id.clone())
        })
        .collect();
    order.sort_by_key(|(group, _)| *group);
    let mut layer_frames: BTreeMap<u32, CachedLayerFrame> = BTreeMap::new();
    for (_, object_id) in &order {
        let bar_part_info: Option<(bool, u64)> = {
            let o = &vm.objects[object_id];
            if o.kind == "img" && o.properties.contains_key("bar/owner") {
                let owner_layer = o
                    .properties
                    .get("bar/owner")
                    .and_then(|v| v.first())
                    .map(Value::text)
                    .and_then(|owner_id| vm.objects.get(&owner_id))
                    .map(|owner| owner.layer)
                    .unwrap_or(o.layer);
                let part_name = o
                    .properties
                    .get("bar/part")
                    .and_then(|v| v.first())
                    .map(Value::text);
                let (traverse, z_slot) = match part_name.as_deref() {
                    Some("track") => (o.bundle.is_some(), 0u64),
                    Some("thumb") => (o.bundle.is_some(), 10u64),
                    _ => (false, 5u64),
                };
                Some((traverse, (u64::from(owner_layer) << 32) | (z_slot << 16)))
            } else {
                None
            }
        };
        let o = vm.objects.get_mut(object_id).unwrap();
        if o.thread != vm.host_thread {
            continue;
        }
        let paused = o.thread == ThreadKind::Game && frozen_game_ms.is_some();
        let now = if paused {
            frozen_game_ms.unwrap().max(o.started)
        } else {
            host_now
        };
        let audio_level = animation_clock::wave_level(h, vm.client, o, &channels)?;
        let mut pending = BTreeMap::new();
        for (ticket, channel) in std::mem::take(&mut o.audio_tickets) {
            let status = h.audio_preparation(vm.client, ticket)?;
            match status.phase {
                AudioPreparePhase::Pending => {
                    pending.insert(ticket, channel);
                }
                AudioPreparePhase::Failed => bail!("QLIE animation audio: {:?}", status.error),
                AudioPreparePhase::Ready => h.release_audio(vm.client, ticket)?,
            }
        }
        o.audio_tickets = pending;
        // Loose images bound by `\l,container,slot0,...` replace animation
        // slots asynchronously. Keep the object off screen until every slot is
        // installed; otherwise the first frames show the container defaults
        // before the state is corrected.
        let slot_overrides_pending = o
            .asset
            .as_deref()
            .is_some_and(|path| path.to_ascii_lowercase().ends_with(".b"))
            && o.properties
                .keys()
                .any(|key| key.starts_with("load/slot/"));
        let hidden_by_view =
            o.thread == ThreadKind::Game && game_view_mode && o.position[2] >= 1000;
        let effective_visible = o.visible
            && !hidden_by_view
            && QlieVm::output_mask_allows_with(
                o,
                output_masks[usize::from(o.thread == ThreadKind::System)],
            )
            && QlieVm::display_space_allows_with(o, ds_pointer);
        if o.created
            && QlieVm::has_managed_layer_visibility(o)
            && o.layer_visible != Some(effective_visible)
        {
            commands.push(crysirror_scene::layer::LayerCommand::SetVisible {
                id: o.layer,
                visible: effective_visible,
            });
            o.layer_visible = Some(effective_visible);
        }
        if !o.created || !effective_visible || o.preparing || slot_overrides_pending {
            if o.ui_registered && !effective_visible && o.ui_visible != Some(false) {
                ui.push(crysirror_scene::ui::UiCommand::SetVisible {
                    id: o.layer,
                    visible: false,
                });
                o.ui_visible = Some(false);
            }
            continue;
        }
        // Non-ABMP bar parts and `fill` parts are drawn directly in update_bars;
        // ABMP-backed `track` and `thumb` parts traverse their keyframes under
        // their bar-owned group container without registering collision masks.
        if matches!(bar_part_info, Some((false, _))) {
            continue;
        }
        if o.properties.contains_key("col") {
            let layer: serde_json::Value =
                serde_json::from_slice(&h.query_engine(vm.client, EngineQuery::Layer(o.layer))?)?;
            let multiply: [f32; 3] = layer["filter"]["multiply"]
                .as_array()
                .map(|values| {
                    std::array::from_fn(|i| {
                        values.get(i).and_then(|v| v.as_f64()).unwrap_or(1.) as f32
                    })
                })
                .unwrap_or([1.; 3]);
            o.colour = Some(multiply.map(|v| (v * 255.).clamp(0., 255.) as u8));
            if let Some(message) = o.message.as_ref().filter(|m| m.created) {
                commands.push(crysirror_scene::layer::LayerCommand::SetFilter {
                    id: message.layer,
                    filter: Some(crysirror_scene::layer::LayerFilter {
                        multiply,
                        ..Default::default()
                    }),
                });
            }
        }
        let thread_sys = sys_flags[usize::from(o.thread == ThreadKind::System)];
        let (effective_locked, effective_checked) = if matches!(o.kind.as_str(), "btn" | "sbtn") {
            button_effective_flags(o, thread_sys)
        } else {
            (o.locked, false)
        };
        if matches!(o.kind.as_str(), "btn" | "sbtn") {
            let interaction: Option<crysirror_scene::ui::WidgetInteraction> =
                serde_json::from_slice(
                    &h.query_engine(vm.client, EngineQuery::UiInteraction(o.layer))?,
                )?;
            let state = interaction
                .map(|input| (input.hovered, input.pressed, input.activation_serial))
                .unwrap_or(o.button_state);
            let cur_flags = (effective_locked, effective_checked);
            let flags_changed = match o.button_flags {
                None => effective_locked || effective_checked,
                Some(prev) => prev != cur_flags,
            };
            o.button_flags = Some(cur_flags);
            let state_changed = interaction.is_some() && state != o.button_state;
            if state_changed || flags_changed {
                // A re-registered widget restarts its activation serial
                // at 0 (config close re-puts the in-game buttons). That
                // reset is not a click; only a new nonzero serial is.
                let activated =
                    state_changed && state.2 != o.button_state.2 && state.2 != 0 && !effective_locked;
                // 6A1xxx counts clicks at button +3844 for ?bc.
                if activated {
                    let count = property_int(o, "native/bc", 0).saturating_add(1);
                    o.properties.insert("native/bc".into(), vec![Value::Int(count)]);
                    // Drain this button's queued subtree activation event now
                    // that `activation_serial` has routed it, preventing stale
                    // events from replaying on later `inp\gbc` polls or filling
                    // the shared UI event ring buffer.
                    let _ = h.query_engine(vm.client, EngineQuery::UiSubtreeEvents(o.layer))?;
                }
                // 6D474C mode 9: a btn wait takes the click (no callback).
                let button_wait = matches!(vm.wait, Some(Wait::Button { .. }))
                    && o.thread == vm.host_thread;
                if button_wait && activated && vm.button_clicked.is_none() {
                    vm.button_clicked = Some(object_id.clone());
                } else if activated {
                    if o.kind == "btn" {
                        o.properties
                            .insert("input/pending_click".into(), vec![Value::Int(1)]);
                    } else if o.kind == "sbtn" {
                        ensure!(
                            vm.button_callbacks.len() < 256,
                            "QLIE pending button callback budget"
                        );
                        vm.button_callbacks.push_back(object_id.clone());
                    }
                }
                let name = if activated {
                    "*OnClick"
                } else if state.1 && !effective_locked {
                    "*OnMouseDown"
                } else if state.0 && !effective_locked {
                    "*OnMouse"
                } else {
                    "*OffMouse"
                };
                let family = if effective_locked {
                    Some("*OnLock")
                } else if effective_checked {
                    Some("*OnCheck")
                } else {
                    None
                };
                let mut names = Vec::new();
                if let Some(prefix) = family {
                    names.push(format!("{prefix}{}", name.trim_start_matches('*')));
                    names.push(prefix.to_owned());
                }
                names.push(name.to_owned());
                if let Some(index) = o.bundle.as_ref().and_then(|b| {
                    names.iter().find_map(|name| {
                        b.animation
                            .motions
                            .iter()
                            .position(|m| m.name.eq_ignore_ascii_case(name))
                    })
                }) {
                    o.motion = index;
                    o.started = now;
                    o.offset = 0;
                    o.events.clear();
                    o.animation_clocks.clear();
                }
                if state_changed {
                    o.button_state = state;
                }
            }
        }
        let speed = o
            .properties
            .get("ps")
            .and_then(|v| v.first())
            .map(Value::integer)
            .transpose()?
            .unwrap_or(100)
            .max(0) as u64;
        // 5CE5C8: tmp (+D2B) advances the TABMP by 0 ahead of the ost clock.
        let hold = o.properties.contains_key("tmp");
        if hold {
            o.started = now;
        }
        let mut time = now.saturating_sub(o.started).saturating_mul(speed) / 100 + o.offset;
        // 5CE5C8: with ost enabled the timeline follows the bound sc sound
        // channel's position (5C49EC), optionally looped over [start,start+len).
        if let Some(ost) = o.properties.get("ost").filter(|_| !hold).filter(|v| v.first().is_some_and(|f| f.integer().ok() == Some(1))) {
            let start = ost.get(1).and_then(|v| v.integer().ok()).unwrap_or(0) as i64;
            let length = ost.get(2).and_then(|v| v.integer().ok()).unwrap_or(0) as i64;
            let channel = o.wave_channel.and_then(|index| channels.get(&index).copied()).unwrap_or(0);
            let position = if channel == 0 {
                0
            } else {
                h.audio_info(vm.client, channel)?
                    .map(|i| ((i.position_frames as f64 * 1000. / f64::from(i.source_rate.max(1))).round()) as i64)
                    .unwrap_or(0)
            };
            let mut t = position;
            if length > 0 {
                // Delphi mod keeps the dividend's sign; negatives clamp to 0.
                t = start + (position - start) % length;
            }
            time = t.max(0) as u64;
        }
        let parent = o.layer;
        let priority=o.position[2]as f32;
        if let Some(message) = &mut o.message {
            message.bound_parent = None;
        }
        if o.kind != "theora" {
            if let Some(id) = o.media {
                h.media_request(vm.client, MediaRequest::SetClock { id, now_ms: time })?;
            }
        }
        for state in o.draw_images.values_mut() {
            state.used = false;
        }
        //Native collision preparation is synchronous. Its worker equivalent
        //must publish a whole replacement shape, not hide the live widget
        //between a pointer-down and release while the new mask is pending.
        let collision_pass = o.bundle.is_some() && bar_part_info.is_none();
        let tie_order_base = bar_part_info.map_or(u64::from(o.layer) << 32, |(_, base)| base);
        let previous_hit = if collision_pass {
            o.hit_bounds.take().zip(o.hit_mask.take())
        } else {
            None
        };
        let image_paths=o.images.iter().filter_map(|image|image.as_ref().map(|image|image.path.relative().to_owned())).collect::<BTreeSet<_>>();
        let stale_sources:Vec<String>=o.hit_mask_sources.keys()
            .filter(|path|!image_paths.contains(*path)).cloned().collect();
        for path in stale_sources {
            if let Some(plane)=o.hit_mask_sources.remove(&path) {
                release_hit_coverage(plane.coverage.len());
            }
        }
        let mut collision_pending = false;
        let mut collision_entries = Vec::new();
        let mut collision_keys = Vec::new();
        let mut collision_sources = Vec::new();
        let active = if let Some(bundle) = o.bundle.take() {
            let mut traversal = Traversal {
                host: h,
                client: vm.client,
                object_id,
                object: o,
                ids: &mut vm.media_ids,
                next_layer: &mut vm.next_layer,
                next_image: &mut vm.next_image,
                commands: &mut commands,
                layer_frames: &mut layer_frames,
                hierarchy_frames: BTreeMap::new(),
                hit_mask_planes: &mut vm.hit_mask_plane_cache,
                hit_mask_plane_bytes: &mut vm.hit_mask_plane_bytes,
                hit_mask_plane_order: &mut vm.hit_mask_plane_order,
                active: 0,
                canvas: vm.config.canvas,
                random: if paused {
                    frozen_random
                        .as_mut()
                        .context("QLIE paused animation random snapshot")?
                } else {
                    vm.random
                        .as_mut()
                        .context("QLIE animation random seed not ready")?
                },
                pool: &vm.pool,
                audio_level,
                message_alpha,
                matte: None,
                collision_pending: false,
                collision_entries: Vec::new(),
                collision_keys: Vec::new(),
                collision_sources: Vec::new(),
                direct_sample: false,
                instance_scope: 0,
                paused,
                priority,
                coverage_write:false,
                inherited_blend: None,
                collect_collision: bar_part_info.is_none(),
                tie_order_base,
                root_aliases: &bundle.animation.external_aliases,
            };
            let result = traversal.bundle(&bundle, time, parent, traversal.object.motion, 0);
            let active = traversal.active;
            collision_pending = traversal.collision_pending;
            collision_entries = std::mem::take(&mut traversal.collision_entries);
            collision_keys = std::mem::take(&mut traversal.collision_keys);
            collision_sources = std::mem::take(&mut traversal.collision_sources);
            o.bundle = Some(bundle);
            result?;
            active
        } else {
            let spec = if o.media.is_some() {
                let info = if let Some(id) = o.media {
                    Some(h.media_info(vm.client, id)?)
                } else {
                    None
                };
                if let Some(size) = info.and_then(|s| s.size) {
                    let asset = o
                        .properties
                        .get("media_image")
                        .and_then(|v| v.first())
                        .context("QLIE movie image resource missing")?
                        .text();
                    let rect_size = media_display_size(o, size);
                    Some(default_layer_spec(
                        Some(o.layer),
                        [0., 0., rect_size[0] as f32, rect_size[1] as f32],
                        crysirror_scene::layer::Paint::Image {
                            asset,
                            tint: [255; 4],
                        },
                    ))
                } else {
                    None
                }
            } else {
                o.images.first().and_then(|i| i.as_ref()).map(|image| {
                    let mut spec = default_layer_spec(
                        Some(o.layer),
                        [0., 0., image.size[0] as f32, image.size[1] as f32],
                        crysirror_scene::layer::Paint::Image {
                            asset: image.path.relative().to_owned(),
                            tint: [255; 4],
                        },
                    );
                    spec.blend = animation::blend(0);
                    spec.sampling = crysirror_scene::layer::ImageSampling {
                        profile: crysirror_scene::layer::ImageSampleProfile::StoredByte128,
                        linear: false,
                        ..Default::default()
                    };
                    spec
                })
            };
            if let Some(spec) = spec {
                let mut traversal = Traversal {
                    host: h,
                    client: vm.client,
                    object_id,
                    object: o,
                    ids: &mut vm.media_ids,
                    next_layer: &mut vm.next_layer,
                    next_image: &mut vm.next_image,
                    commands: &mut commands,
                    layer_frames: &mut layer_frames,
                    hierarchy_frames: BTreeMap::new(),
                    hit_mask_planes: &mut vm.hit_mask_plane_cache,
                    hit_mask_plane_bytes: &mut vm.hit_mask_plane_bytes,
                    hit_mask_plane_order: &mut vm.hit_mask_plane_order,
                    active: 0,
                    canvas: vm.config.canvas,
                    random: if paused {
                        frozen_random
                            .as_mut()
                            .context("QLIE paused animation random snapshot")?
                    } else {
                        vm.random
                            .as_mut()
                            .context("QLIE animation random seed not ready")?
                    },
                    pool: &vm.pool,
                    audio_level,
                    message_alpha,
                    matte: None,
                    collision_pending: false,
                    collision_entries: Vec::new(),
                    collision_keys: Vec::new(),
                    collision_sources: Vec::new(),
                    direct_sample: false,
                    instance_scope: 0,
                    paused,
                    priority,
                    coverage_write:false,
                    inherited_blend: None,
                    collect_collision: bar_part_info.is_none(),
                    tie_order_base,
                    root_aliases: &[],
                };
                traversal.layer(spec, 0., 0)?;
                1
            } else {
                0
            }
        };
        if collision_pass {
            if !collision_pending {
                //A complete table supersedes any finished preparation task.
                o.hit_mask_job = None;
            }
            let reuse_previous = !collision_pending
                && previous_hit.is_some()
                && o.hit_mask_key.as_ref() == Some(&collision_keys);
            let published = if reuse_previous {
                previous_hit
            } else if collision_pending {
                collision_publication(
                    true,
                    previous_hit,
                    &[],
                    [0., 0., vm.config.canvas[0] as f32, vm.config.canvas[1] as f32],
                )?
            } else {
                let clip = [0., 0., vm.config.canvas[0] as f32, vm.config.canvas[1] as f32];
                let mut collision_regions = Vec::with_capacity(collision_entries.len());
                for entry in collision_entries {
                    match entry {
                        CollisionEntry::Rect(quad) => {
                            let plane = crysirror_scene::ui::WidgetHitMask {
                                size: [1, 1],
                                coverage: Arc::from([255u8]),
                                threshold: 1,
                                strict_bounds: false,
                                source_from_local: None,
                                regions: Vec::new(),
                            };
                            if let Some((bounds, mask)) = plane.projected_source(quad, clip)? {
                                collision_regions.push((bounds, mask));
                            }
                        }
                        CollisionEntry::Image(source, quad) => {
                            if let Some(plane) = vm
                                .hit_mask_plane_cache
                                .get(&source)
                                .or_else(|| o.hit_mask_sources.get(&source))
                            {
                                if let Some((bounds, mask)) = plane.projected_source(quad, clip)? {
                                    collision_regions.push((bounds, mask));
                                }
                            }
                        }
                    }
                }
                collision_publication(false, previous_hit, &collision_regions, clip)?
            };
            match published {
                Some((bounds, mask)) => {
                    o.hit_bounds = Some(bounds);
                    o.hit_mask = Some(mask);
                    if !collision_pending && !reuse_previous {
                        if o.hit_mask_key.as_ref() != Some(&collision_keys) {
                            o.hit_mask_key = Some(collision_keys);
                            let property = if o.hit_mask_plane_key.as_ref() == Some(&collision_sources) {
                                "prepared_hit_geometry_changed"
                            } else {
                                "prepared_hit_mask_changed"
                            };
                            o.hit_mask_plane_key = Some(collision_sources);
                            o.properties.insert(property.into(), vec![Value::Int(1)]);
                        }
                    }
                }
                None => {
                    o.hit_bounds = None;
                    o.hit_mask = None;
                    if !collision_pending {
                        o.hit_mask_key = None;
                        o.hit_mask_plane_key = None;
                    }
                }
            }
        }
        let mut retired = Vec::new();
        for (id, state) in &o.draw_images {
            if !state.used {
                retired.push(*id);
            } else if state.job.is_some() {
                // The worker cannot invalidate the frame when it finishes.
                // Revisit this draw next tick, even with a frozen scene clock.
                vm.frame_inputs = None;
            }
        }
        for id in retired {
            if let Some(state) = o.draw_images.remove(&id) {
                if let Some(image) = state.image {
                    h.release_image_resource(vm.client, image.path.relative())?;
                }
            }
        }
        if let Some(message) = &o.message {
            if message.created && o.bundle.is_some() && message.bound_parent.is_none() {
                commands.push(crysirror_scene::layer::LayerCommand::SetVisible {
                    id: message.layer,
                    visible: false,
                });
            }
        }
        for i in active..o.children.len() {
            if o.published_children.get(i).is_some_and(Option::is_some) {
                commands.push(crysirror_scene::layer::LayerCommand::SetVisible {
                    id: o.children[i],
                    visible: false,
                });
                o.published_children[i] = None;
            }
        }
        if matches!(o.kind.as_str(), "btn" | "sbtn") {
            let Some(rect) = o.hit_bounds else {
                if o.ui_registered && o.ui_visible != Some(false) {
                    ui.push(crysirror_scene::ui::UiCommand::SetVisible {
                        id: o.layer,
                        visible: false,
                    });
                    o.ui_visible = Some(false);
                }
                continue;
            };
            // The collision pass samples its quads in canvas space through
            // the same ancestor frame as the drawing, so the widget rect is
            // the published bounds — never a re-read of the previously
            // applied layer rect (audit A5).
            let group = o
                .properties
                .get("in")
                .and_then(|v| v.first())
                .and_then(|v| v.integer().ok())
                .unwrap_or(255);
            let enabled = o.thread == input_thread
                && !effective_locked
                && !(ds_suppress_widgets && QlieVm::object_display_space_rect(o).is_some())
                && group & input_masks[usize::from(o.thread == ThreadKind::System)] != 0;
            if o.ui_registered {
                if o.ui_visible != Some(effective_visible) {
                    ui.push(crysirror_scene::ui::UiCommand::SetVisible {
                        id: o.layer,
                        visible: effective_visible,
                    });
                }
                if o.ui_enabled != Some(enabled) {
                    ui.push(crysirror_scene::ui::UiCommand::SetEnabled {
                        id: o.layer,
                        enabled,
                    });
                }
                if o.ui_rect != Some(rect) {
                    ui.push(crysirror_scene::ui::UiCommand::SetRect { id: o.layer, rect });
                }
            } else {
                let mut widget = default_widget_spec(
                    o.layer,
                    widget_roots[usize::from(o.thread == ThreadKind::System)],
                    rect,
                    o.position[2],
                    crysirror_scene::ui::WidgetKind::Button,
                    effective_visible,
                    enabled,
                );
                widget.hit_mask = o.hit_mask.clone();
                ui.push(crysirror_scene::ui::UiCommand::Put { widget });
                o.ui_registered = true;
            }
            if o.properties.remove("prepared_hit_mask_changed").is_some() {
                o.properties.remove("prepared_hit_geometry_changed");
                ui.push(crysirror_scene::ui::UiCommand::SetHitMask {
                    id: o.layer,
                    mask: o.hit_mask.clone(),
                });
            } else if o.properties.remove("prepared_hit_geometry_changed").is_some() {
                if let Some(mask) = &o.hit_mask {
                    ui.push(crysirror_scene::ui::UiCommand::SetHitMaskGeometry {
                        id: o.layer,
                        geometry: mask.geometry(),
                    });
                }
            }
            o.ui_rect = Some(rect);
            o.ui_visible = Some(effective_visible);
            o.ui_enabled = Some(enabled);
        }
    }
    if !commands.is_empty() || !ui.is_empty() {
        vm.submit_batch(
            h,
            crysirror_scene::ServiceBatch {
                layers: commands,
                ui,
                ..Default::default()
            },
        )?;
    }
    Ok(())
}

/// Resolve the layer rectangle size for a `theora` movie object, honoring an
/// explicit positive `\ss,w,h` scale override over the decoded video size.
fn media_display_size(o: &Object, decoded: [u32; 2]) -> [u32; 2] {
    o.properties
        .get("movie/ss")
        .and_then(|v| {
            let w = v.first()?.integer().ok()?;
            let h = v.get(1)?.integer().ok()?;
            (w > 0 && h > 0).then_some([w as u32, h as u32])
        })
        .unwrap_or(decoded)
}

/// Native TBar progress geometry: the fill member's image is cropped by UV to
/// the value fraction (not scaled) and centered on the track's cross axis;
/// vertical bars fill from the bottom up.
fn bar_fill_geometry(
    track: [f32; 2],
    image: [u32; 2],
    current: f32,
    maximum: i32,
    vertical: bool,
) -> Option<([f32; 4], [f32; 4])> {
    if maximum <= 0 || !current.is_finite() {
        return None;
    }
    let norm = (current / maximum as f32).clamp(0., 1.);
    if norm <= 0. {
        return None;
    }
    let image = [image[0] as f32, image[1] as f32];
    if image.iter().any(|value| *value <= 0.) {
        return None;
    }
    if vertical {
        let height = (track[1] * norm).min(image[1]);
        if height <= 0. {
            return None;
        }
        let x = ((track[0] - image[0]) * 0.5).floor();
        let uv_top = 1. - height / image[1];
        Some(([x, track[1] - height, image[0], height], [0., uv_top, 1., 1.]))
    } else {
        let width = (track[0] * norm).min(image[0]);
        if width <= 0. {
            return None;
        }
        let y = ((track[1] - image[1]) * 0.5).floor();
        let uv_right = width / image[0];
        Some(([0., y, width, image[1]], [0., 0., uv_right, 1.]))
    }
}

#[cfg(test)]
mod hardening_presentation_tests {
    use super::{bar_fill_geometry, update_bars};

    #[test]
    fn test_hardening_volume_fill_geometry() {
        let _ = update_bars;
        let (rect, uv) = bar_fill_geometry([376., 22.], [376, 15], 7., 10, false).unwrap();
        assert!((rect[2] - 263.2).abs() <= 0.6, "rect width {rect:?}");
        assert!((uv[2] - 0.7).abs() <= 0.01, "uv right {uv:?}");
        assert_eq!(rect[0], 0.);
        assert_eq!(rect[1], 3.);
        assert_eq!(rect[3], 15.);
        let (vrect, vuv) = bar_fill_geometry([26., 450.], [26, 450], 5., 10, true).unwrap();
        assert_eq!(vrect, [0., 225., 26., 225.]);
        assert_eq!(vuv, [0., 0.5, 1., 1.]);
    }

    #[test]
    fn test_hardening_bar_fill_zero_and_full() {
        assert_eq!(bar_fill_geometry([376., 22.], [376, 15], 0., 10, false), None);
        assert_eq!(bar_fill_geometry([376., 22.], [376, 15], -1., 10, false), None);
        assert_eq!(bar_fill_geometry([376., 22.], [376, 15], 1., 0, false), None);
        let (rect, uv) = bar_fill_geometry([376., 22.], [376, 15], 10., 10, false).unwrap();
        assert_eq!(rect[2], 376.);
        assert_eq!(uv[2], 1.);
        let (vrect, vuv) = bar_fill_geometry([26., 450.], [26, 450], 10., 10, true).unwrap();
        assert_eq!(vrect[3], 450.);
        assert_eq!(vuv[1], 0.);
    }

    #[test]
    fn test_hardening_presentation_reopen_consistent() {
        let _ = update_bars;
        let first = bar_fill_geometry([376., 22.], [376, 15], 5., 10, false);
        let second = bar_fill_geometry([376., 22.], [376, 15], 5., 10, false);
        assert_eq!(first, second);
        let (rect, _) = first.unwrap();
        assert_eq!(rect[2], 188.);
    }
}

#[cfg(test)]
mod hardening_presentation_hit_tests {
    use super::{
        collision_publication, hit_coverage_bytes, release_hit_coverage, required_layer,
        reserve_hit_coverage, sprite_quad, update_bars, ObjectPose, Object,
        HIT_COVERAGE_BUDGET, Traversal,
    };
    use crysirror_scene::layer::SpriteTransform;
    use crysirror_scene::projection::HierarchyFrame;
    use crysirror_scene::ui::WidgetHitMask;
    use serde_json::json;
    use std::sync::Arc;

    /// One opaque 1x1 coverage plane covering `rect` — the smallest region a
    /// collision record can publish.
    fn opaque_region(rect: [f32; 4]) -> ([f32; 4], WidgetHitMask) {
        let width = rect[2].max(1.) as usize;
        let height = rect[3].max(1.) as usize;
        (
            rect,
            WidgetHitMask {
                size: [width as u32, height as u32],
                coverage: Arc::from(vec![255u8; width * height]),
                threshold: 1,
                strict_bounds: false,
                source_from_local: None,
                regions: Vec::new(),
            },
        )
    }

    #[test]
    fn test_hardening_title_button_hit_matches_draw() {
        let _ = (Traversal::collision_frame, Traversal::collision_quad, update_bars);
        // The collision quad is the drawn sprite rect through the same
        // ancestor frame and sprite transform, so a moved ancestor moves both.
        let mut frame = HierarchyFrame::default();
        frame.push(&SpriteTransform::default(), [40., 10.]).unwrap();
        let quad = sprite_quad(
            &frame,
            &SpriteTransform::default(),
            [100., 50.],
            [80., 30.],
            [1280., 720.],
        )
        .unwrap();
        let mut points: Vec<[f32; 2]> = quad.to_vec();
        points.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let mut expected = vec![[140., 60.], [220., 60.], [220., 90.], [140., 90.]];
        expected.sort_by(|a, b| a.partial_cmp(b).unwrap());
        assert_eq!(points, expected, "hit quad must equal the drawn rect");

        // A rotated sprite turns its hit area with it; a previous-frame
        // layer rectangle would stay axis-aligned and unrotated.
        let rotated = SpriteTransform {
            rotate: std::f32::consts::FRAC_PI_2,
            ..Default::default()
        };
        let quad = sprite_quad(&frame, &rotated, [100., 50.], [80., 30.], [1280., 720.]).unwrap();
        let extent = |axis: usize| {
            let low = quad.iter().map(|p| p[axis]).fold(f32::INFINITY, f32::min);
            let high = quad
                .iter()
                .map(|p| p[axis])
                .fold(f32::NEG_INFINITY, f32::max);
            high - low
        };
        assert!((extent(0) - 30.).abs() <= 1e-3, "width {}", extent(0));
        assert!((extent(1) - 80.).abs() <= 1e-3, "height {}", extent(1));
    }

    #[test]
    fn test_hardening_hit_mask_pending_not_full_aabb() {
        let _ = Traversal::collision_frame;
        let clip = [0., 0., 1280., 720.];
        let regions = [opaque_region([1133., 420., 32., 88.])];
        // No stable table yet: a pending member publishes nothing, so the
        // control stays non-interactive instead of exposing a placeholder.
        assert!(
            collision_publication(true, None, &regions, clip).unwrap().is_none(),
            "a pending mask must not publish any rectangle"
        );
        let (bounds, _) = collision_publication(false, None, &regions, clip)
            .unwrap()
            .unwrap();
        assert_eq!(bounds, [1133., 420., 32., 88.]);
        // With a live table the last stable table is retained unchanged.
        let retained = collision_publication(true, Some(opaque_region(bounds)), &regions, clip)
            .unwrap()
            .unwrap();
        assert_eq!(retained.0, bounds);
        assert!(bounds != clip, "published rect must not be the canvas");
    }

    #[test]
    fn test_hardening_missing_layer_named_error() {
        let _ = Traversal::collision_frame;
        let error = required_layer(None, "object/8", "script/title/button.b").unwrap_err();
        let message = error.to_string();
        assert!(message.contains("object/8"), "{message}");
        assert!(message.contains("script/title/button.b"), "{message}");
        // A not-yet-applied node is a distinct state the call site tolerates.
        assert!(required_layer(Some(json!({"id": 8})), "object/8", "asset").is_ok());
    }

    #[test]
    fn test_hardening_position_query_space() {
        let object = Object {
            position: [120, 45, 7],
            ..Default::default()
        };
        let pose = ObjectPose::of(&object);
        // Both queries answer from one adapter record: canvas space, this
        // frame's pose, never the applied engine layer (a frame behind).
        assert_eq!(pose.position_query(), [120, 45, 7]);
        let p4 = pose.p4_query();
        assert_eq!(&p4[0..2], &pose.position_query()[0..2]);
        assert_eq!(p4[9], 7);
        assert_eq!(&p4[2..9], &[0, 100, 100, 100, 0, 0, 0]);
        let moved = ObjectPose::of(&Object {
            position: [121, 45, 7],
            ..Default::default()
        });
        assert_eq!(moved.position_query(), [121, 45, 7]);
        assert_eq!(moved.p4_query()[0], 121);
    }

    #[test]
    fn test_hardening_hit_budget_global() {
        let baseline = hit_coverage_bytes();
        reserve_hit_coverage(4096).unwrap();
        assert_eq!(hit_coverage_bytes(), baseline + 4096);
        // A second object sees the first object's plane: the ceiling is
        // process-wide, not per object.
        let error = reserve_hit_coverage(HIT_COVERAGE_BUDGET as usize)
            .unwrap_err()
            .to_string();
        assert!(error.contains("hit coverage budget"), "{error}");
        assert_eq!(
            hit_coverage_bytes(),
            baseline + 4096,
            "a rejected admission must consume nothing"
        );
        release_hit_coverage(4096);
        assert_eq!(hit_coverage_bytes(), baseline);
    }
}

#[cfg(test)]
mod hardening_animation_tests {
    use super::QlieVm;
    use std::sync::Arc;
    use crate::adapter::{
        animation::{Animation, Motion, Track, Values},
        animation_clock::{Clock, RandomTable},
        resources::Bundle,
        Config,
    };
    use crysirror_core::state::ClientId;
    use std::collections::BTreeMap;

    fn key(time: i32, event: i32) -> [i32; 115] {
        let mut key = [0; 115];
        key[0] = time;
        key[52] = event;
        key
    }

    /// One motion, one track. `event` marks every key so a crossed key is
    /// observable through the ring-1 cursor.
    fn bundle(keys: &[[i32; 115]]) -> Bundle {
        Bundle {
            id: 0,
            animation: Arc::new(Animation {
                size: [1, 1],
                depth: 1,
                motions: vec![Motion {
                    name: "m".into(),
                    duration_ms: 1_000,
                    layers: vec![Track {
                        name: "t".into(),
                        enabled: true,
                        channel: 0,
                        frames: keys.to_vec(),
                    }],
                }],
                capture_both: false,
                external: [0.; 32],
                external_scale: [1.; 32],
                external_aliases: Vec::new(),
                memo: String::new(),
            }),
            images: Vec::new(),
            sounds: Vec::new(),
        }
    }

    fn values(elapsed: u64) -> Values {
        Values {
            external: [0.; 32],
            elapsed,
            size: [1, 1],
            canvas: [1, 1],
        }
    }

    #[test]
    fn test_hardening_system_input_reset_paths() {
        // The production halt path itself: a process halt releases a System
        // reader and its frozen game clocks, and only while it owns the input.
        let config = Config {
            script: "script/main.ss".into(),
            canvas: [640, 480],
            assets: BTreeMap::new(),
            parameters: Vec::new(),
            executable: None,
            loose_overrides: Vec::new(),
            pc_system_data_path: None,
        };
        let mut vm = QlieVm::new(ClientId(0), config.clone()).unwrap();
        vm.system_input_active = true;
        vm.game_pause_ms = Some(1_500);
        vm.reset_system_input_on_halt();
        assert!(!vm.system_input_active, "a halt ends the System reader");
        assert_eq!(vm.game_pause_ms, None, "a halt releases the frozen clock");
        vm.game_pause_ms = Some(1_500);
        vm.reset_system_input_on_halt();
        assert_eq!(
            vm.game_pause_ms,
            Some(1_500),
            "a reader that does not own the input keeps the paused clock"
        );
    }

    #[test]
    fn test_hardening_delay_draws_follow_the_timeline_not_the_frame_step() {
        // Twenty delay keys, ten milliseconds apart, each drawing from ring 1.
        let keys = (0..20).map(|i| key(i * 10, 3)).collect::<Vec<_>>();
        let bundle = bundle(&keys);
        let (flags, targets) = ([false; 32], BTreeMap::new());
        let mut fine = RandomTable::new(11);
        let mut coarse = RandomTable::new(11);
        let mut fine_clock = Clock::default();
        let mut coarse_clock = Clock::default();
        let mut frame = None;
        for input in 1..=200 {
            frame = Some(
                fine_clock
                    .advance(
                        &bundle,
                        0,
                        input,
                        &values(input),
                        &flags,
                        &targets,
                        &mut fine,
                        0,
                    )
                    .unwrap(),
            );
        }
        let coarse_frame = coarse_clock
            .advance(
                &bundle,
                0,
                200,
                &values(200),
                &flags,
                &targets,
                &mut coarse,
                0,
            )
            .unwrap();
        // The ring records one draw per entered key: a coarse step must not
        // skip the keys it jumps over, or a replay at another step consumes a
        // different sequence.
        assert_eq!(
            fine.state(),
            coarse.state(),
            "the delay draws must not depend on the frame step"
        );
        assert_eq!(frame.unwrap().tracks, coarse_frame.tracks);
    }

    #[test]
    fn coarse_step_preserves_backward_loop_before_trailing_empty_keys() {
        let mut loop_1000 = vec![key(0, 0), key(1000, 1), key(2000, 0), key(3000, 0)];
        loop_1000[0][1] = 4; // active image key before trailing empty keys
        let mut loop_990 = vec![key(0, 0), key(490, 0), key(990, 1), key(1990, 0), key(2990, 0)];
        loop_990[0][1] = 4;
        loop_990[1][1] = 4;
        let oneshot = vec![key(0, 8), key(1000, 0), key(2000, 0), key(3000, 0)];
        let multi = Bundle {
            id: 1,
            animation: Arc::new(Animation {
                size: [160, 90],
                depth: 0,
                motions: vec![Motion {
                    name: "*Enable".into(),
                    duration_ms: 3000,
                    layers: vec![
                        Track { name: "a".into(), enabled: true, channel: 0, frames: loop_1000.clone() },
                        Track { name: "b".into(), enabled: true, channel: 0, frames: loop_990 },
                        Track { name: "c".into(), enabled: true, channel: 0, frames: oneshot },
                    ],
                }],
                capture_both: false,
                external: [0.; 32],
                external_scale: [1.; 32],
                external_aliases: Vec::new(),
                memo: String::new(),
            }),
            images: Vec::new(),
            sounds: Vec::new(),
        };
        let (flags, targets) = ([false; 32], BTreeMap::new());
        let mut fine_rng = RandomTable::new(3);
        let mut coarse_rng = RandomTable::new(3);
        let mut fine_clock = Clock::default();
        let mut coarse_clock = Clock::default();
        let mut fine_frame = None;
        for input in 1..=4500 {
            fine_frame = Some(
                fine_clock
                    .advance(&multi, 0, input, &values(input), &flags, &targets, &mut fine_rng, 0)
                    .unwrap(),
            );
        }
        let coarse_frame = coarse_clock
            .advance(&multi, 0, 4500, &values(4500), &flags, &targets, &mut coarse_rng, 0)
            .unwrap();
        assert_eq!(coarse_frame.tracks[0].0, 500);
        assert_eq!(coarse_frame.tracks[1].0, 4500 % 990);
        assert_eq!(coarse_frame.tracks[2].0, 3000);
        assert_eq!(coarse_frame.tracks, fine_frame.unwrap().tracks);

        // Resuming from mid-cycle after a multi-second gap must also stay inside [0, 1000).
        let single = bundle(&loop_1000);
        let mut resumed = Clock::default();
        let mut rng = RandomTable::new(5);
        resumed
            .advance(&single, 0, 400, &values(400), &flags, &targets, &mut rng, 0)
            .unwrap();
        let after_gap = resumed
            .advance(&single, 0, 4900, &values(4900), &flags, &targets, &mut rng, 0)
            .unwrap();
        assert_eq!(after_gap.tracks[0].0, 900);

        // Arbitrarily large periodic delta folds in O(1) without losing phase.
        let mut huge = Clock::default();
        let huge_t = 10_000_000_250_u64;
        let huge_frame = huge
            .advance(&single, 0, huge_t, &values(huge_t), &flags, &targets, &mut rng, 0)
            .unwrap();
        assert_eq!(huge_frame.tracks[0].0, 250);

        // Self-jump key remains pinned instead of stepping into the following key.
        let pinned = bundle(&[key(0, 1), key(1000, 0)]);
        let mut pin_clock = Clock::default();
        let pin_frame = pin_clock
            .advance(&pinned, 0, 50_000, &values(50_000), &flags, &targets, &mut rng, 0)
            .unwrap();
        assert_eq!(pin_frame.tracks[0].0, 0);

        // Non-zero fixed delay (event 6: seconds) matches fine stepping across coarse deltas.
        let mut delay_k0 = key(0, 6);
        delay_k0[53] = 1; // 1000 ms delay
        let delayed = bundle(&[delay_k0, key(500, 0), key(1500, 0)]);
        let mut d_fine = Clock::default();
        let mut d_coarse = Clock::default();
        let mut d_fine_frame = None;
        for input in 1..=1200 {
            d_fine_frame = Some(
                d_fine
                    .advance(&delayed, 0, input, &values(input), &flags, &targets, &mut rng, 0)
                    .unwrap(),
            );
        }
        let d_coarse_frame = d_coarse
            .advance(&delayed, 0, 1200, &values(1200), &flags, &targets, &mut rng, 0)
            .unwrap();
        assert_eq!(d_coarse_frame.tracks[0].0, 200);
        assert_eq!(d_coarse_frame.tracks, d_fine_frame.unwrap().tracks);

        // Zero-duration mutual motion switch terminates cleanly.
        let mut to_m1 = key(0, 5);
        to_m1[53] = 1;
        let mut to_m0 = key(0, 5);
        to_m0[53] = 0;
        let zero_cycle = Bundle {
            id: 2,
            animation: Arc::new(Animation {
                size: [1, 1],
                depth: 0,
                motions: vec![
                    Motion {
                        name: "m0".into(),
                        duration_ms: 0,
                        layers: vec![Track { name: "t".into(), enabled: true, channel: 0, frames: vec![to_m1] }],
                    },
                    Motion {
                        name: "m1".into(),
                        duration_ms: 0,
                        layers: vec![Track { name: "t".into(), enabled: true, channel: 0, frames: vec![to_m0] }],
                    },
                ],
                capture_both: false,
                external: [0.; 32],
                external_scale: [1.; 32],
                external_aliases: Vec::new(),
                memo: String::new(),
            }),
            images: Vec::new(),
            sounds: Vec::new(),
        };
        let mut z_clock = Clock::default();
        let _ = z_clock
            .advance(&zero_cycle, 0, 100, &values(100), &flags, &targets, &mut rng, 0)
            .unwrap();
    }
}

#[cfg(test)]
mod frame_dirty_tests {
    use super::{
        frame_input_fingerprint, object_frame_inputs, object_samples_time, should_rebuild, update,
        Object,
    };
    use crate::adapter::{
        animation::{Animation, Motion, Track, Values},
        animation_clock::{Clock, RandomTable},
        resources::Bundle,
    };
    use std::collections::BTreeMap;
    use std::sync::Arc;

    fn key(time: i32, event: i32) -> [i32; 115] {
        let mut key = [0; 115];
        key[0] = time;
        key[52] = event;
        key
    }

    /// One motion, one track.
    pub(super) fn bundle(keys: &[[i32; 115]]) -> Bundle {
        Bundle {
            id: 0,
            animation: Arc::new(Animation {
                size: [1, 1],
                depth: 1,
                motions: vec![Motion {
                    name: "m".into(),
                    duration_ms: 1_000,
                    layers: vec![Track {
                        name: "t".into(),
                        enabled: true,
                        channel: 0,
                        frames: keys.to_vec(),
                    }],
                }],
                capture_both: false,
                external: [0.0; 32],
                external_scale: [1.0; 32],
                external_aliases: Vec::new(),
                memo: String::new(),
            }),
            images: Vec::new(),
            sounds: Vec::new(),
        }
    }

    fn values(elapsed: u64) -> Values {
        Values {
            external: [0.; 32],
            elapsed,
            size: [1, 1],
            canvas: [1, 1],
        }
    }

    /// A clock that has played `bundle` up to `input`.
    fn played(bundle: &Bundle, input: u64, seed: u32) -> Clock {
        let mut clock = Clock::default();
        let (flags, targets) = ([false; 32], BTreeMap::new());
        clock
            .advance(
                bundle,
                0,
                input,
                &values(input),
                &flags,
                &targets,
                &mut RandomTable::new(seed),
                0,
            )
            .unwrap();
        clock
    }

    #[test]
    fn test_idle_frames_skip_rebuild() {
        let _ = update;
        let first = frame_input_fingerprint(&[1, 2, 3]);
        let same = frame_input_fingerprint(&[1, 2, 3]);
        let changed = frame_input_fingerprint(&[1, 2, 4]);
        assert_eq!(first, same);
        assert_ne!(first, changed);
        assert!(!should_rebuild(first, same), "idle frame must skip rebuild");
        assert!(should_rebuild(first, changed), "changed input must rebuild");
    }

    #[test]
    fn test_idle_cache_invalidates_on_change() {
        let _ = update;
        let base = frame_input_fingerprint(&[5]);
        let changed = frame_input_fingerprint(&[6]);
        assert_ne!(base, changed, "input change must move the fingerprint");
        assert!(should_rebuild(base, changed));
    }

    #[test]
    fn test_goto_tables_move_the_frame_fingerprint() {
        let _ = update;
        let channels = BTreeMap::new();
        let mut object = Object {
            kind: "img".into(),
            ..Default::default()
        };
        let base = object_frame_inputs(&object, 1_000, 1, &channels);
        // gfs writes the skip slots without a property write.
        object.skip_flags[3] = true;
        let flagged = object_frame_inputs(&object, 1_000, 1, &channels);
        assert_ne!(base, flagged, "a skip flag must move the fingerprint");
        // gfk writes the indirect jump table.
        object.jump_targets.insert(2, 7);
        let targeted = object_frame_inputs(&object, 1_000, 1, &channels);
        assert_ne!(
            flagged, targeted,
            "a jump target must move the fingerprint"
        );
        assert_ne!(base, targeted);
        object.jump_targets.insert(2, 8);
        assert_ne!(
            targeted,
            object_frame_inputs(&object, 1_000, 1, &channels),
            "a retargeted slot must move the fingerprint"
        );
    }

    #[test]
    fn test_pending_hit_mask_keeps_the_frame_hot() {
        let _ = update;
        let channels = BTreeMap::new();
        let mut object = Object::default();
        let idle = object_frame_inputs(&object, 1_000, 1, &channels);
        let pool = crysirror_tasks::TaskPool::new("qlie-fingerprint", 1, 1).unwrap();
        let mask = crysirror_scene::ui::WidgetHitMask {
            size: [1, 1],
            coverage: Arc::from([255u8]),
            threshold: 1,
            strict_bounds: false,
            source_from_local: None,
            regions: Vec::new(),
        };
        object.hit_mask_job =
            Some(("object/1/button.png".into(), pool.spawn(move |_| Ok(mask)).unwrap()));
        let spawned = object_frame_inputs(&object, 1_000, 1, &channels);
        assert_ne!(
            idle, spawned,
            "a spawned mask job must move the fingerprint"
        );
        // The worker's completion flips no other input, so the pending job must
        // keep the frame hot until the traversal takes it.
        let later = object_frame_inputs(&object, 1_000, 2, &channels);
        assert_ne!(
            spawned, later,
            "a pending mask job must keep the frame rebuilding"
        );
        object.hit_mask_job = None;
        let taken = object_frame_inputs(&object, 1_000, 2, &channels);
        assert_ne!(
            later, taken,
            "taking the mask job must move the fingerprint once"
        );
    }

    #[test]
    fn test_idle_animation_clock_stops_sampling() {
        let _ = update;
        let channels = BTreeMap::new();
        // One static key: the first draw still creates a clock, but nothing in
        // it follows the reader clock, so the scene has to go idle.
        let still = bundle(&[key(0, 0)]);
        let idle = Object {
            kind: "img".into(),
            bundle: Some(bundle(&[key(0, 0)])),
            animation_clocks: BTreeMap::from([(0, played(&still, 1_000, 3))]),
            ..Default::default()
        };
        assert!(
            !object_samples_time(&idle, 1_000),
            "a single static key does not sample the reader clock"
        );
        let first = object_frame_inputs(&idle, 1_000, 1, &channels);
        let second = object_frame_inputs(&idle, 1_016, 2, &channels);
        assert_eq!(first, second, "an idle clock must keep the fingerprint");
        assert!(!should_rebuild(
            frame_input_fingerprint(&first),
            frame_input_fingerprint(&second)
        ));
        // A motion with a key ahead still samples every frame.
        let moving = bundle(&[key(0, 0), key(1_000, 0)]);
        let running = Object {
            kind: "img".into(),
            bundle: Some(bundle(&[key(0, 0), key(1_000, 0)])),
            animation_clocks: BTreeMap::from([(0, played(&moving, 500, 3))]),
            ..Default::default()
        };
        assert!(
            object_samples_time(&running, 500),
            "a key ahead still samples the reader clock"
        );
        assert_ne!(
            object_frame_inputs(&running, 500, 1, &channels),
            object_frame_inputs(&running, 516, 2, &channels),
            "a running motion must move the fingerprint"
        );
        // A single-key track with a periodic modifier (fn=7 sine wave, target=13 pos.x)
        // must keep sampling the reader clock even though its clock has no key ahead.
        let mut wave_key = key(0, 0);
        wave_key[57] = 7;
        wave_key[58] = 13;
        wave_key[63] = 1000;
        let waving_bundle = bundle(&[wave_key]);
        let waving = Object {
            kind: "img".into(),
            bundle: Some(bundle(&[wave_key])),
            animation_clocks: BTreeMap::from([(0, played(&waving_bundle, 1_000, 3))]),
            ..Default::default()
        };
        assert!(
            object_samples_time(&waving, 1_000),
            "a periodic key modifier must keep sampling the reader clock"
        );
        // A nested bundle carrying a periodic modifier must keep sampling the
        // reader clock when referenced by the active motion, while an idle
        // motion that does not reference the nested bundle (or selects a static
        // nested motion) must stay idle.
        let mut draw_nested_key = key(0, 0);
        draw_nested_key[1] = 4; // image / nested draw kind
        draw_nested_key[9] = 1; // nested member at images[1]
        draw_nested_key[97] = 1; // child motion 1 (waving)
        let mut draw_plain_key = key(0, 0);
        draw_plain_key[1] = 4;
        draw_plain_key[9] = 0; // plain bitmap at images[0]
        let mut draw_static_nested_key = draw_nested_key;
        draw_static_nested_key[97] = 0; // child motion 0 (static)

        let mut child_two_motions = bundle(&[key(0, 0)]);
        child_two_motions.id = 1;
        Arc::make_mut(&mut child_two_motions.animation)
            .motions
            .push(Motion {
                name: "wave".into(),
                duration_ms: 1_000,
                layers: vec![Track {
                    name: "t".into(),
                    enabled: true,
                    channel: 0,
                    frames: vec![wave_key],
                }],
            });

        let mut parent_with_nested = bundle(&[draw_plain_key]);
        Arc::make_mut(&mut parent_with_nested.animation)
            .motions
            .push(Motion {
                name: "hover_wave".into(),
                duration_ms: 1_000,
                layers: vec![Track {
                    name: "t".into(),
                    enabled: true,
                    channel: 0,
                    frames: vec![draw_nested_key],
                }],
            });
        Arc::make_mut(&mut parent_with_nested.animation)
            .motions
            .push(Motion {
                name: "hover_static".into(),
                duration_ms: 1_000,
                layers: vec![Track {
                    name: "t".into(),
                    enabled: true,
                    channel: 0,
                    frames: vec![draw_static_nested_key],
                }],
            });
        parent_with_nested.images.push(super::resources::Member {
            name: "plain_base".into(),
            bytes: Arc::from([]),
            metadata: serde_json::Value::Null,
            slot: 0,
            nested: None,
            model: None,
            scene_model: None,
        });
        parent_with_nested.images.push(super::resources::Member {
            name: "nested_wave".into(),
            bytes: Arc::from([]),
            metadata: serde_json::Value::Null,
            slot: 1,
            nested: Some(Box::new(child_two_motions)),
            model: None,
            scene_model: None,
        });
        let idle_parent = Object {
            kind: "img".into(),
            motion: 0,
            bundle: Some(parent_with_nested.clone()),
            animation_clocks: BTreeMap::from([(0, played(&parent_with_nested, 1_000, 3))]),
            ..Default::default()
        };
        assert!(
            !object_samples_time(&idle_parent, 1_000),
            "an idle motion not referencing a nested waving bundle must stay idle"
        );
        let nested_waving = Object {
            kind: "img".into(),
            motion: 1,
            bundle: Some(parent_with_nested.clone()),
            animation_clocks: BTreeMap::from([(0, played(&parent_with_nested, 1_000, 3))]),
            ..Default::default()
        };
        assert!(
            object_samples_time(&nested_waving, 1_000),
            "a nested bundle periodic key modifier must keep sampling the reader clock"
        );
        let nested_static_motion = Object {
            kind: "img".into(),
            motion: 2,
            bundle: Some(parent_with_nested.clone()),
            animation_clocks: BTreeMap::from([(0, played(&parent_with_nested, 1_000, 3))]),
            ..Default::default()
        };
        assert!(
            !object_samples_time(&nested_static_motion, 1_000),
            "a nested bundle on an inactive waving motion must stay idle when its active motion is static"
        );
        // Common-key tracks (channel 1) sample even with track.enabled == false,
        // and `lv` overrides on normal tracks must govern modifier sampling.
        let mut common_wave_bundle = bundle(&[wave_key]);
        {
            let track = &mut Arc::make_mut(&mut common_wave_bundle.animation).motions[0].layers[0];
            track.enabled = false;
            track.channel = 1;
        }
        let common_waving = Object {
            kind: "img".into(),
            bundle: Some(common_wave_bundle.clone()),
            animation_clocks: BTreeMap::from([(0, played(&common_wave_bundle, 1_000, 3))]),
            ..Default::default()
        };
        assert!(
            object_samples_time(&common_waving, 1_000),
            "a channel-1 common-key modifier must sample even when track.enabled is false"
        );
        let mut lv_muted_waving = Object {
            kind: "img".into(),
            bundle: Some(waving_bundle.clone()),
            animation_clocks: BTreeMap::from([(0, played(&waving_bundle, 1_000, 3))]),
            ..Default::default()
        };
        lv_muted_waving
            .animation_clocks
            .get_mut(&0)
            .unwrap()
            .set_track_enabled(Some(0), false);
        assert!(
            !object_samples_time(&lv_muted_waving, 1_000),
            "an lv-disabled waving track must stop sampling"
        );
        let mut disabled_wave_bundle = bundle(&[wave_key]);
        Arc::make_mut(&mut disabled_wave_bundle.animation).motions[0].layers[0].enabled = false;
        let mut lv_enabled_waving = Object {
            kind: "img".into(),
            bundle: Some(disabled_wave_bundle.clone()),
            animation_clocks: BTreeMap::from([(0, played(&disabled_wave_bundle, 1_000, 3))]),
            ..Default::default()
        };
        assert!(
            !object_samples_time(&lv_enabled_waving, 1_000),
            "a disabled waving track must stay idle before lv enables it"
        );
        lv_enabled_waving
            .animation_clocks
            .get_mut(&0)
            .unwrap()
            .set_track_enabled(Some(0), true);
        assert!(
            object_samples_time(&lv_enabled_waving, 1_000),
            "an lv-enabled waving track must sample the reader clock"
        );
        // `lv` writes only the clock; the fingerprint must still see it.
        let mut muted = Object {
            kind: "img".into(),
            bundle: Some(bundle(&[key(0, 0), key(1_000, 0)])),
            animation_clocks: BTreeMap::from([(0, played(&moving, 500, 3))]),
            ..Default::default()
        };
        let enabled = object_frame_inputs(&muted, 500, 1, &channels);
        muted
            .animation_clocks
            .get_mut(&0)
            .unwrap()
            .set_track_enabled(Some(0), false);
        assert_ne!(
            enabled,
            object_frame_inputs(&muted, 500, 1, &channels),
            "an lv override must move the fingerprint"
        );
    }

    #[test]
    fn ui_revision_and_sbtn_sys_flags_move_fingerprint_and_button_state() {
        use super::{button_effective_flags, sample_frame_inputs};
        use crate::{
            adapter::{Config, QlieVm, ThreadKind},
            expression::Value,
        };
        use crysirror_core::state::ClientId;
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
        let channels = BTreeMap::new();
        let fp0 = sample_frame_inputs(&vm, 1_000, &channels, 10);
        let fp1 = sample_frame_inputs(&vm, 1_000, &channels, 11);
        assert_ne!(
            fp0, fp1,
            "engine UI revision change must wake idle render::update"
        );

        let skip_btn = Object {
            kind: "sbtn".into(),
            properties: BTreeMap::from([("us".into(), vec![Value::Text("skip".into())])]),
            ..Default::default()
        };
        assert_eq!(button_effective_flags(&skip_btn, [256, 0, 0, 0]), (true, false));
        assert_eq!(button_effective_flags(&skip_btn, [0, 0, 0, 3]), (false, true));
        assert_eq!(button_effective_flags(&skip_btn, [256, 0, 0, 3]), (true, false));

        let voice_btn = Object {
            kind: "sbtn".into(),
            properties: BTreeMap::from([
                ("us".into(), vec![Value::Text("custom".into())]),
                ("ui".into(), vec![Value::Int(1), Value::Int(2)]),
            ]),
            ..Default::default()
        };
        assert_eq!(button_effective_flags(&voice_btn, [0, 1, 0, 0]), (true, false));
        assert_eq!(button_effective_flags(&voice_btn, [0, 0, 2, 0]), (false, true));
        assert_eq!(button_effective_flags(&voice_btn, [0, 0, 0, 0]), (false, false));

        vm.objects.insert(
            "sys".into(),
            Object {
                kind: "sys".into(),
                thread: ThreadKind::Game,
                properties: BTreeMap::from([("lk".into(), vec![Value::Int(256)])]),
                ..Default::default()
            },
        );
        let fp_locked = sample_frame_inputs(&vm, 1_000, &channels, 11);
        assert_ne!(fp1, fp_locked, "sys \\lk change must move frame fingerprint");
    }

    #[test]
    fn media_display_size_honors_positive_movie_ss_override() {
        use super::media_display_size;
        use crate::expression::Value;
        let mut movie = Object {
            kind: "theora".into(),
            ..Default::default()
        };
        assert_eq!(media_display_size(&movie, [1280, 720]), [1280, 720]);
        movie
            .properties
            .insert("movie/ss".into(), vec![Value::Int(1920), Value::Int(1080)]);
        assert_eq!(media_display_size(&movie, [1280, 720]), [1920, 1080]);
        movie
            .properties
            .insert("movie/ss".into(), vec![Value::Int(0), Value::Int(0)]);
        assert_eq!(media_display_size(&movie, [1280, 720]), [1280, 720]);
    }
}

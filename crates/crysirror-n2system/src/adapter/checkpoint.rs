// SPDX-License-Identifier: MPL-2.0
//! ADR 0104 slot checkpoint, stage 2: full scene & runtime-bitmap capture and
//! validation. A checkpoint is a CrySirror file (`n2system-v1/slots/NNNN.json`),
//! never an original NPF slot. It records script, identity, retained-layer,
//! text, backlog, interactive widgets, effects, and runtime-generated bitmaps
//! at the instant `Save` completes.
use super::*;
use crysirror_core::image_processing::ImageResource;
use crysirror_scene::animation::ScalarTween;
use crysirror_scene::layer::render_target::RenderTargetSpec;

pub(super) const FORMAT: &str = "n2system-slot";
pub(super) const SCHEMA: u32 = 1;
const MAX_THREADS: usize = 4096;
const MAX_ENTITIES: usize = 65536;
const MAX_EMBEDDED_IMAGES: usize = 512;
pub(super) const MAX_EMBEDDED_RGBA_BYTES: u64 = 128 * 1024 * 1024;
const MAX_PATH_SEGMENTS: usize = 4096;
const MAX_BLUR_COUNT: usize = 128;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct TweenCp {
    pub start: f32,
    pub end: f32,
    pub elapsed_ms: u64,
    pub duration_ms: u64,
    pub easing: crysirror_scene::layer::Easing,
}
impl TweenCp {
    pub(super) fn capture(tween: &ScalarTween, now: u64) -> Self {
        Self {
            start: tween.start,
            end: tween.end,
            elapsed_ms: now.saturating_sub(tween.started_ms),
            duration_ms: tween.duration_ms,
            easing: tween.easing,
        }
    }
    pub(super) fn restore(&self, now: u64) -> Result<ScalarTween> {
        rebase_tween_from(
            self.start,
            self.end,
            self.elapsed_ms,
            self.duration_ms,
            self.easing,
            now,
        )
    }
}

pub(super) fn rebase_tween_from(
    start: f32,
    end: f32,
    elapsed_ms: u64,
    duration_ms: u64,
    easing: crysirror_scene::layer::Easing,
    now: u64,
) -> Result<ScalarTween> {
    if elapsed_ms >= duration_ms {
        return ScalarTween::new(end, end, now, 0, easing);
    }
    if now >= elapsed_ms {
        ScalarTween::new(start, end, now - elapsed_ms, duration_ms, easing)
    } else {
        // Fresh session clock `now` is smaller than original elapsed time;
        // sample at the exact capture instant and continue smoothly over the remaining duration.
        let synthetic = ScalarTween::new(start, end, 0, duration_ms, easing)?;
        let current = synthetic.sample(elapsed_ms);
        ScalarTween::new(current, end, now, duration_ms - elapsed_ms, easing)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) enum WaitCp {
    None,
    Frame(u64),
    Until(u64),
    Input(Option<u64>),
    Motion {
        ids: Vec<u32>,
        properties: Vec<String>,
        until: Option<u64>,
    },
    Audio {
        ids: Vec<u32>,
        allow_movie_skip: bool,
    },
    Actions {
        ids: Vec<u32>,
        until: Option<u64>,
    },
    Join(u32),
    Text {
        ids: Vec<u32>,
        until: Option<u64>,
    },
    Line(u32),
    Frames(Vec<u32>),
    Shakes {
        ids: Vec<u32>,
        until: Option<u64>,
    },
}
/// Clock-relative form: absolute millisecond/frame stamps become offsets from the
/// capture instant, and are rebased at the restore instant.
impl WaitCp {
    pub(super) fn capture(wait: &Wait, now: u64, frame: u64) -> Self {
        let ms = |t: &Option<u64>| t.map(|t| t.saturating_sub(now));
        match wait {
            Wait::None => Self::None,
            Wait::Frame(n) => Self::Frame(n.saturating_sub(frame)),
            Wait::Until(n) => Self::Until(n.saturating_sub(now)),
            Wait::Input(n) => Self::Input(ms(n)),
            Wait::Motion {
                ids,
                properties,
                until,
            } => Self::Motion {
                ids: ids.clone(),
                properties: properties.iter().map(|p| (*p).to_owned()).collect(),
                until: ms(until),
            },
            Wait::Audio {
                ids,
                allow_movie_skip,
            } => Self::Audio {
                ids: ids.clone(),
                allow_movie_skip: *allow_movie_skip,
            },
            Wait::Actions { ids, until, .. } => Self::Actions {
                ids: ids.clone(),
                until: ms(until),
            },
            Wait::Join(n) => Self::Join(*n),
            Wait::Text { ids, until } => Self::Text {
                ids: ids.clone(),
                until: ms(until),
            },
            Wait::Line(n) => Self::Line(*n),
            Wait::Frames(ids) => Self::Frames(ids.clone()),
            Wait::Shakes { ids, until } => Self::Shakes {
                ids: ids.clone(),
                until: ms(until),
            },
        }
    }
    pub(super) fn restore(&self, now: u64, frame: u64) -> Result<Wait> {
        let ms = |t: &Option<u64>| t.map(|t| now.saturating_add(t));
        Ok(match self {
            Self::None => Wait::None,
            Self::Frame(n) => Wait::Frame(frame.saturating_add(*n)),
            Self::Until(n) => Wait::Until(now.saturating_add(*n)),
            Self::Input(n) => Wait::Input(ms(n)),
            Self::Motion {
                ids,
                properties,
                until,
            } => Wait::Motion {
                ids: ids.clone(),
                properties: properties
                    .iter()
                    .map(|p| {
                        Ok(match p.as_str() {
                            "x" => "x",
                            "y" => "y",
                            "z" => "z",
                            "scale_x" => "scale_x",
                            "scale_y" => "scale_y",
                            "scale_z" => "scale_z",
                            "rotation_x" => "rotation_x",
                            "rotation_y" => "rotation_y",
                            "rotation_z" => "rotation_z",
                            "opacity" => "opacity",
                            other => bail!("N2System checkpoint wait property {other:?}"),
                        })
                    })
                    .collect::<Result<_>>()?,
                until: ms(until),
            },
            Self::Audio {
                ids,
                allow_movie_skip,
            } => Wait::Audio {
                ids: ids.clone(),
                allow_movie_skip: *allow_movie_skip,
            },
            Self::Actions { ids, until } => Wait::Actions {
                ids: ids.clone(),
                until: ms(until),
                hint: std::cell::Cell::new(0),
            },
            Self::Join(n) => Wait::Join(*n),
            Self::Text { ids, until } => Wait::Text {
                ids: ids.clone(),
                until: ms(until),
            },
            Self::Line(n) => Wait::Line(*n),
            Self::Frames(ids) => Wait::Frames(ids.clone()),
            Self::Shakes { ids, until } => Wait::Shakes {
                ids: ids.clone(),
                until: ms(until),
            },
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct ThreadCp {
    pub id: u32,
    pub thread: Thread,
    pub entry: vm::Frame,
    pub wait: WaitCp,
    pub enabled: bool,
    pub page: Option<u32>,
    pub dialog: Option<u32>,
    #[serde(default)]
    pub interrupt: bool,
    #[serde(default)]
    pub retire_when_done: bool,
    #[serde(default)]
    pub destroy_on_done: bool,
    #[serde(default)]
    pub owned_scenes: Vec<u32>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct EntityCp {
    pub entity: crate::entity::Entity,
    /// Retained layer description as published to the scene.
    pub layer: Json,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct ChoiceCp {
    pub state: u8,
    pub next: [Option<u32>; 4],
    pub disabled: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct SoundCp {
    pub pan: f32,
    pub rate: f32,
    pub position_ms: u64,
    pub loop_region: Option<[u64; 2]>,
    pub echo: Option<crysirror_core::service::StereoEchoSpec>,
    #[serde(default)]
    pub stereo_effect: Option<crysirror_core::service::StereoEffectSpec>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct PlainEffectCp {
    pub passive: bool,
    pub color: Option<graphics::ColorEffect>,
    pub rebuild_view: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct MaskTrackCp {
    pub progress: TweenCp,
    pub asset: String,
    pub feather: f32,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct PathTrackCp {
    pub segments: Vec<crysirror_scene::animation::CubicBezierPath>,
    pub progress: TweenCp,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct EmbeddedImageCp {
    pub size: [u32; 2],
    pub png_base64: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct SlotCheckpoint {
    pub format: String,
    pub schema: u32,
    pub slot: u32,
    pub entry: String,
    pub canvas: [u32; 2],
    pub modules: Vec<String>,
    pub variables: BTreeMap<String, Value>,
    pub flags: BTreeMap<String, Value>,
    pub arrays: crate::array::Arrays,
    pub main: u32,
    pub threads: Vec<ThreadCp>,
    pub entities: Vec<EntityCp>,
    pub aliases: BTreeMap<String, u32>,
    pub next_entity: u32,
    pub pages: BTreeMap<u32, crate::text::Page>,
    pub history: Vec<(String, String, String)>,
    pub read_marks: BTreeMap<String, BTreeMap<String, bool>>,
    pub no_log: BTreeSet<u32>,
    pub disused: BTreeSet<u32>,
    pub voices: BTreeMap<String, u32>,
    pub choices: BTreeMap<u32, ChoiceCp>,
    pub sounds: BTreeMap<u32, SoundCp>,
    pub style: crate::text::Style,
    // --- Stage 2 extensions (all #[serde(default)] for schema 1 compatibility) ---
    #[serde(default)]
    pub scrollbars: BTreeMap<u32, scrollbar::Scrollbar>,
    #[serde(default)]
    pub cameras: BTreeMap<u32, camera::CameraCp>,
    #[serde(default)]
    pub blurs: BTreeMap<u32, blur::BlurCp>,
    #[serde(default)]
    pub cubes: BTreeMap<u32, cube::CubeCp>,
    #[serde(default)]
    pub backlogs: BTreeMap<u32, backlog::BacklogCp>,
    #[serde(default)]
    pub shakes: BTreeMap<u32, shake::ShakeSpec>,
    #[serde(default)]
    pub paths: BTreeMap<u32, PathTrackCp>,
    #[serde(default)]
    pub mask_transitions: BTreeMap<u32, MaskTrackCp>,
    #[serde(default)]
    pub alpha_masks: BTreeMap<u32, String>,
    #[serde(default)]
    pub stencils: BTreeMap<u32, [f32; 2]>,
    #[serde(default)]
    pub rgba_masks: BTreeSet<u32>,
    #[serde(default)]
    pub surfaces: BTreeMap<u32, RenderTargetSpec>,
    #[serde(default)]
    pub effects: BTreeMap<u32, PlainEffectCp>,
    #[serde(default)]
    pub ripples: BTreeMap<u32, ripple::RippleCp>,
    #[serde(default)]
    pub lenses: BTreeMap<u32, lens::LensCp>,
    #[serde(default)]
    pub particles: BTreeMap<u32, particles::ParticlesCp>,
    #[serde(default)]
    pub movies: BTreeMap<u32, media::Movie>,
    #[serde(default)]
    pub frame_animations: BTreeMap<u32, frame_animation::Animation>,
    #[serde(default)]
    pub shades: BTreeMap<u32, shade::ShadeCp>,
    #[serde(default)]
    pub captured_images: BTreeMap<u32, String>,
    #[serde(default)]
    pub animation_image_leases: BTreeMap<u32, Vec<String>>,
    #[serde(default)]
    pub framed_images: BTreeSet<u32>,
    #[serde(default)]
    pub bitmap_formats: BTreeMap<u32, bitmap_read::BitmapFormat>,
    #[serde(default)]
    pub shortcuts: BTreeMap<u64, String>,
    #[serde(default)]
    pub hidden_for_text: BTreeSet<u32>,
    #[serde(default)]
    pub history_newline: bool,
    #[serde(default)]
    pub interrupt: Option<u32>,
    #[serde(default)]
    pub fullscreen: Option<bool>,
    #[serde(default)]
    pub video_hold: Option<String>,
    #[serde(default)]
    pub stencil_plane_ids: BTreeSet<u32>,
    #[serde(default)]
    pub stencil_bitmap_ids: BTreeSet<u32>,
    #[serde(default)]
    pub tone_backup_ids: BTreeSet<u32>,
    #[serde(default)]
    pub embedded_images: BTreeMap<String, EmbeddedImageCp>,
}

/// Checkpoint payload plus raw runtime `ImageResource` leases captured
/// synchronously on the VM thread; PNG + base64 encoding runs off the VM thread
/// in `storage.rs`.
pub(super) struct PendingCheckpoint {
    pub checkpoint: SlotCheckpoint,
    pub images: Vec<(String, Arc<dyn ImageResource>)>,
}

impl SlotCheckpoint {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.format == FORMAT && self.schema == SCHEMA,
            "N2System slot checkpoint format/version"
        );
        ensure!(
            (1..=9999).contains(&self.slot)
                && self.threads.len() <= MAX_THREADS
                && self.entities.len() <= MAX_ENTITIES
                && self.modules.len() <= 4096
                && self.history.len() <= 1 << 20
                && self.embedded_images.len() <= MAX_EMBEDDED_IMAGES,
            "N2System slot checkpoint counts"
        );
        for name in &self.modules {
            vm::module_name(name)?;
        }
        for sound in self.sounds.values() {
            if let Some(spec) = sound.echo {
                spec.validate()?;
            }
            if let Some(spec) = sound.stereo_effect {
                spec.validate()?;
            }
        }
        for spec in self.surfaces.values() {
            spec.validate()?;
        }
        let mut embedded_rgba_total: u64 = 0;
        for img in self.embedded_images.values() {
            ensure!(
                img.size.iter().all(|&n| (1..=16384).contains(&n)),
                "N2System slot checkpoint embedded image extent"
            );
            let pixels = u64::from(img.size[0])
                .checked_mul(u64::from(img.size[1]))
                .and_then(|p| p.checked_mul(4))
                .context("N2System slot checkpoint embedded image RGBA size overflow")?;
            embedded_rgba_total = embedded_rgba_total
                .checked_add(pixels)
                .filter(|&total| total <= MAX_EMBEDDED_RGBA_BYTES)
                .context("N2System slot checkpoint cumulative embedded RGBA budget exceeded")?;
        }
        self.arrays.validate()?;
        let ids = self
            .entities
            .iter()
            .map(|e| e.entity.id)
            .collect::<BTreeSet<_>>();
        ensure!(
            ids.len() == self.entities.len(),
            "N2System slot checkpoint duplicate entity"
        );
        for e in &self.entities {
            ensure!(
                e.entity.parent.is_none_or(|p| ids.contains(&p)),
                "N2System slot checkpoint dangling parent"
            );
        }
        ensure!(
            self.aliases.values().all(|id| ids.contains(id)),
            "N2System slot checkpoint dangling alias"
        );
        ensure!(
            self.threads.iter().any(|t| t.id == self.main),
            "N2System slot checkpoint lacks the main thread"
        );

        // Validate all entity-keyed Stage 1/2 maps and sets against `ids` so
        // untrusted checkpoints cannot inject dangling or unbounded entries.
        let all_keys_valid = self.pages.keys().all(|id| ids.contains(id))
            && self.choices.keys().all(|id| ids.contains(id))
            && self.sounds.keys().all(|id| ids.contains(id))
            && self.no_log.iter().all(|id| ids.contains(id))
            && self.disused.iter().all(|id| ids.contains(id))
            && self.voices.values().all(|id| ids.contains(id))
            && self.scrollbars.keys().all(|id| ids.contains(id))
            && self.cameras.keys().all(|id| ids.contains(id))
            && self.blurs.keys().all(|id| ids.contains(id))
            && self.cubes.keys().all(|id| ids.contains(id))
            && self.backlogs.keys().all(|id| ids.contains(id))
            && self.shakes.keys().all(|id| ids.contains(id))
            && self.paths.keys().all(|id| ids.contains(id))
            && self.mask_transitions.keys().all(|id| ids.contains(id))
            && self.alpha_masks.keys().all(|id| ids.contains(id))
            && self.stencils.keys().all(|id| ids.contains(id))
            && self.rgba_masks.iter().all(|id| ids.contains(id))
            && self.surfaces.keys().all(|id| ids.contains(id))
            && self.effects.keys().all(|id| ids.contains(id))
            && self.ripples.keys().all(|id| ids.contains(id))
            && self.lenses.keys().all(|id| ids.contains(id))
            && self.particles.keys().all(|id| ids.contains(id))
            && self.movies.keys().all(|id| ids.contains(id))
            && self.frame_animations.keys().all(|id| ids.contains(id))
            && self.shades.keys().all(|id| ids.contains(id))
            && self.captured_images.keys().all(|id| ids.contains(id))
            && self.animation_image_leases.keys().all(|id| ids.contains(id))
            && self.framed_images.iter().all(|id| ids.contains(id))
            && self.bitmap_formats.keys().all(|id| ids.contains(id))
            && self.hidden_for_text.iter().all(|id| ids.contains(id))
            && self.stencil_plane_ids.iter().all(|id| ids.contains(id))
            && self.stencil_bitmap_ids.iter().all(|id| ids.contains(id))
            && self.tone_backup_ids.iter().all(|id| ids.contains(id))
            && self.interrupt.is_none_or(|id| ids.contains(&id));
        ensure!(
            all_keys_valid,
            "N2System slot checkpoint dangling entity reference in stage 2 state"
        );
        ensure!(
            self.shortcuts.len() <= 256
                && self
                    .animation_image_leases
                    .values()
                    .all(|leases| leases.len() <= 4096),
            "N2System slot checkpoint metadata count limit"
        );

        // Validate path tracks: empty segments would panic via `len() - 1`.
        let valid_segments = |segments: &[crysirror_scene::animation::CubicBezierPath]| -> bool {
            !segments.is_empty()
                && segments.len() <= MAX_PATH_SEGMENTS
                && segments
                    .iter()
                    .all(|seg| seg.control.iter().flatten().all(|v| v.is_finite()))
        };
        for track in self.paths.values() {
            ensure!(
                valid_segments(&track.segments)
                    && track.progress.start.is_finite()
                    && track.progress.end.is_finite(),
                "N2System slot checkpoint invalid path track"
            );
        }

        // Validate blur echo counts and finite channel/path state to prevent
        // unbounded `1..=count` loops or non-finite pose transforms.
        for blur in self.blurs.values() {
            ensure!(
                blur.count <= MAX_BLUR_COUNT
                    && blur.opacity <= 1000
                    && blur.channels.len() <= 64
                    && blur.seed.position.iter().all(|v| v.is_finite())
                    && blur
                        .channels
                        .iter()
                        .all(|ch| ch.start.is_finite() && ch.end.is_finite()),
                "N2System slot checkpoint invalid blur state"
            );
            if let Some(path) = &blur.path {
                ensure!(
                    valid_segments(&path.segments)
                        && path.start.is_finite()
                        && path.end.is_finite(),
                    "N2System slot checkpoint invalid blur path"
                );
            }
        }

        // Validate backlog viewport geometry so `rows * pitch` cannot overflow.
        for backlog in self.backlogs.values() {
            ensure!(
                (1..=16384).contains(&backlog.width)
                    && (1..=16384).contains(&backlog.rows)
                    && (1..=16384).contains(&backlog.pitch)
                    && (1..=512).contains(&backlog.style.size)
                    && backlog
                        .rows
                        .checked_mul(backlog.pitch)
                        .is_some_and(|height| (1..=16384).contains(&height)),
                "N2System slot checkpoint invalid backlog dimensions"
            );
        }

        for origin in self.stencils.values() {
            ensure!(
                origin.iter().all(|v| v.is_finite()),
                "N2System slot checkpoint non-finite stencil origin"
            );
        }
        for mask in self.mask_transitions.values() {
            ensure!(
                mask.feather.is_finite()
                    && mask.progress.start.is_finite()
                    && mask.progress.end.is_finite(),
                "N2System slot checkpoint non-finite mask transition"
            );
        }
        Ok(())
    }
}

pub(super) fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(b2 & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

pub(super) fn decode_base64(input: &str) -> Result<Vec<u8>> {
    let bytes = input.as_bytes();
    ensure!(bytes.len() % 4 == 0, "N2System checkpoint base64 length");
    let decode_val = |b: u8| -> Result<u8> {
        match b {
            b'A'..=b'Z' => Ok(b - b'A'),
            b'a'..=b'z' => Ok(b - b'a' + 26),
            b'0'..=b'9' => Ok(b - b'0' + 52),
            b'+' => Ok(62),
            b'/' => Ok(63),
            _ => bail!("N2System checkpoint invalid base64 byte"),
        }
    };
    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    for chunk in bytes.chunks_exact(4) {
        let v0 = decode_val(chunk[0])?;
        let v1 = decode_val(chunk[1])?;
        out.push((v0 << 2) | (v1 >> 4));
        if chunk[2] != b'=' {
            let v2 = decode_val(chunk[2])?;
            out.push((v1 << 4) | (v2 >> 2));
            if chunk[3] != b'=' {
                let v3 = decode_val(chunk[3])?;
                out.push((v2 << 6) | v3);
            }
        }
    }
    Ok(out)
}

pub(super) fn stencil_plane_key(id: u32) -> String {
    format!("__stencil_plane:{id}")
}
pub(super) fn stencil_bitmap_key(id: u32) -> String {
    format!("__stencil_bitmap:{id}")
}
pub(super) fn tone_backup_key(id: u32) -> String {
    format!("__tone_backup:{id}")
}

impl N2SystemVm {
    /// Capture full Stage 2 checkpoint at the completion of the running `Save` call.
    pub(super) fn capture_checkpoint(
        &self,
        host: &mut dyn HostServices,
        current: u32,
        state: &Execution,
        slot: u32,
    ) -> Result<PendingCheckpoint> {
        let now = host.now_ms();
        // When `Save(slot > 0)` is invoked from an active shortcut interrupt
        // (e.g. `sys_save.nss` or QuickSave), exclude the interrupt thread and
        // its entity subtree so `Load(slot)` restores directly back to gameplay
        // rather than resuming inside the save screen or post-save toast.
        let excluding_interrupt = self.interrupt.is_some() && state.interrupt;
        let mut threads = Vec::new();
        let mut capture_thread = |id: u32, execution: &Execution, completed: bool| -> Result<()> {
            let mut thread = execution.thread.clone();
            if completed {
                // The stored position is the instruction after Save (415060).
                self.machine_clone_complete(&mut thread)?;
            }
            threads.push(ThreadCp {
                id,
                thread,
                entry: execution.entry.clone(),
                wait: WaitCp::capture(&execution.wait, now, self.frame),
                enabled: execution.enabled,
                page: execution.page,
                dialog: execution.dialog,
                interrupt: execution.interrupt,
                retire_when_done: execution.retire_when_done,
                destroy_on_done: execution.destroy_on_done,
                owned_scenes: execution.owned_scenes.clone(),
            });
            Ok(())
        };
        if !excluding_interrupt {
            capture_thread(current, state, true)?;
        }
        for (&id, execution) in &self.threads {
            if id == current {
                continue;
            }
            if excluding_interrupt && (execution.interrupt || self.is_interrupt_entity(id)) {
                continue;
            }
            capture_thread(id, execution, false)?;
        }

        let (nodes, aliases, next_entity) = self.entities.export();
        let mut entities = Vec::with_capacity(nodes.len());
        let mut published_paths = BTreeSet::new();
        for entity in nodes {
            // Skip ephemeral legacy transition overlay entities; their underlying scene remains intact.
            if self.legacy_transitions.contains_key(&entity.id) {
                continue;
            }
            if excluding_interrupt && self.is_interrupt_entity(entity.id) {
                continue;
            }
            let layer = self.layer(host, entity.id)?;
            if let Some(asset) = layer
                .get("paint")
                .and_then(|p| p.get("asset"))
                .and_then(Json::as_str)
            {
                published_paths.insert(asset.to_owned());
            }
            if let Kind::Image { paint, .. } = &entity.kind
                && let Some(asset) = paint.get("asset").and_then(Json::as_str)
            {
                published_paths.insert(asset.to_owned());
            }
            entities.push(EntityCp { entity, layer });
        }

        let entity_ids: BTreeSet<u32> = entities.iter().map(|e| e.entity.id).collect();
        let filtered_aliases: BTreeMap<String, u32> = aliases
            .into_iter()
            .filter(|(_, id)| entity_ids.contains(id))
            .collect();

        // Collect all runtime-published image resource paths for included entities only.
        for (id, path) in &self.captured_images {
            if entity_ids.contains(id) {
                published_paths.insert(path.clone());
            }
        }
        for (id, paths) in &self.animation_image_leases {
            if entity_ids.contains(id) {
                for path in paths {
                    published_paths.insert(path.clone());
                }
            }
        }
        for (id, path) in &self.alpha_masks {
            if entity_ids.contains(id) {
                published_paths.insert(path.clone());
            }
        }
        for (id, spec) in &self.surfaces {
            if entity_ids.contains(id)
                && let Some(path) = &spec.initial
            {
                published_paths.insert(path.clone());
            }
        }
        for (id, ripple) in &self.ripples {
            if entity_ids.contains(id) && !ripple.gpu {
                published_paths.insert(ripple.original_alias.clone());
                if let Some(path) = &ripple.output {
                    published_paths.insert(path.clone());
                }
            }
        }
        for (id, shade) in &self.shades {
            if entity_ids.contains(id) {
                if let Some(path) = &shade.original_alias {
                    published_paths.insert(path.clone());
                }
                if let Some(path) = &shade.output {
                    published_paths.insert(path.clone());
                }
                if let Some(path) = shade.source_paint.get("asset").and_then(Json::as_str) {
                    published_paths.insert(path.to_owned());
                }
            }
        }
        if let Some(path) = &self.video_hold {
            published_paths.insert(path.clone());
        }

        let mut images_map: BTreeMap<String, Arc<dyn ImageResource>> = BTreeMap::new();
        for path in published_paths {
            if let Some(resource) = host.published_image_resource(self.client, &path)? {
                images_map.insert(path, resource);
            }
        }
        for (id, ripple) in &self.ripples {
            if entity_ids.contains(id)
                && !ripple.gpu
                && let Some(source) = &ripple.source
            {
                images_map
                    .entry(ripple.original_alias.clone())
                    .or_insert_with(|| source.clone());
            }
        }
        for (&id, plane) in &self.stencil_planes {
            if entity_ids.contains(&id) {
                images_map.insert(stencil_plane_key(id), plane.clone());
            }
        }
        for (&id, bitmap) in &self.stencil_bitmaps {
            if entity_ids.contains(&id) {
                images_map.insert(stencil_bitmap_key(id), bitmap.clone());
            }
        }
        for (&id, backup) in &self.tone_backups {
            if entity_ids.contains(&id) {
                images_map.insert(tone_backup_key(id), backup.clone());
            }
        }
        ensure!(
            images_map.len() <= MAX_EMBEDDED_IMAGES,
            "N2System slot checkpoint embedded image capacity"
        );

        let mut variables = self.machine.variables.clone();
        if excluding_interrupt {
            for transient in [
                "SYSTEM_menu_enable",
                "SYSTEM_menu_save_enable",
                "SYSTEM_menu_load_enable",
                "SYSTEM_menu_config_enable",
                "SYSTEM_menu_close_enable",
                "SYSTEM_backlog_enable",
                "SYSTEM_r_button_down",
                "SYSTEM_l_button_down",
                "SYSTEM_keydown_enter",
                "SYSTEM_keydown_esc",
            ] {
                if variables.contains_key(transient) {
                    variables.insert(transient.into(), Value::Boolean(false));
                }
            }
        }

        let checkpoint = SlotCheckpoint {
            format: FORMAT.into(),
            schema: SCHEMA,
            slot,
            entry: self.config.entry.clone(),
            canvas: self.config.canvas,
            modules: self.machine.modules.keys().cloned().collect(),
            variables,
            flags: self.machine.flags.clone(),
            arrays: self.machine.arrays.clone(),
            main: self.main,
            threads,
            entities,
            aliases: filtered_aliases,
            next_entity,
            pages: self
                .pages
                .iter()
                .filter(|(id, _)| entity_ids.contains(id))
                .map(|(&id, p)| (id, p.clone()))
                .collect(),
            history: self.history.clone(),
            read_marks: self.read_marks.clone(),
            no_log: self
                .no_log
                .iter()
                .copied()
                .filter(|id| entity_ids.contains(id))
                .collect(),
            disused: self
                .disused
                .iter()
                .copied()
                .filter(|id| entity_ids.contains(id))
                .collect(),
            voices: self
                .voices
                .iter()
                .filter(|(_, id)| entity_ids.contains(id))
                .map(|(k, &v)| (k.clone(), v))
                .collect(),
            choices: self
                .choices
                .iter()
                .filter(|(id, _)| entity_ids.contains(id))
                .map(|(&id, c)| {
                    (
                        id,
                        ChoiceCp {
                            state: c.state,
                            next: c.next.map(|t| t.filter(|tid| entity_ids.contains(tid))),
                            disabled: c.disabled,
                        },
                    )
                })
                .collect(),
            sounds: self
                .sound_resources
                .iter()
                .filter(|(id, _)| entity_ids.contains(id))
                .map(|(&id, r)| {
                    (
                        id,
                        SoundCp {
                            pan: r.pan,
                            rate: r.rate,
                            position_ms: r.position_ms,
                            loop_region: r.loop_region,
                            echo: r.echo,
                            stereo_effect: r.stereo_effect,
                        },
                    )
                })
                .collect(),
            style: self.style.clone(),
            scrollbars: self
                .scrollbars
                .iter()
                .filter(|(id, _)| entity_ids.contains(id))
                .map(|(&id, s)| (id, s.clone()))
                .collect(),
            cameras: self
                .cameras
                .iter()
                .filter(|(id, _)| entity_ids.contains(id))
                .map(|(&id, c)| (id, c.snapshot(now)))
                .collect(),
            blurs: self
                .blurs
                .iter()
                .filter(|(id, _)| entity_ids.contains(id))
                .map(|(&id, b)| (id, b.snapshot(now)))
                .collect(),
            cubes: self
                .cubes
                .iter()
                .filter(|(id, _)| entity_ids.contains(id))
                .map(|(&id, c)| (id, c.snapshot(now)))
                .collect(),
            backlogs: self
                .backlogs
                .iter()
                .filter(|(id, _)| entity_ids.contains(id))
                .map(|(&id, b)| (id, b.snapshot()))
                .collect(),
            shakes: self
                .shakes
                .iter()
                .filter(|(id, _)| entity_ids.contains(id))
                .map(|(&id, s)| (id, s.snapshot(now)))
                .collect(),
            paths: self
                .paths
                .iter()
                .filter(|(id, _)| entity_ids.contains(id))
                .map(|(&id, p)| {
                    (
                        id,
                        PathTrackCp {
                            segments: p.segments.clone(),
                            progress: TweenCp::capture(&p.progress, now),
                        },
                    )
                })
                .collect(),
            mask_transitions: self
                .mask_transitions
                .iter()
                .filter(|(id, _)| entity_ids.contains(id))
                .map(|(&id, m)| {
                    (
                        id,
                        MaskTrackCp {
                            progress: TweenCp::capture(&m.progress, now),
                            asset: m.asset.clone(),
                            feather: m.feather,
                        },
                    )
                })
                .collect(),
            alpha_masks: self
                .alpha_masks
                .iter()
                .filter(|(id, _)| entity_ids.contains(id))
                .map(|(&id, p)| (id, p.clone()))
                .collect(),
            stencils: self
                .stencils
                .iter()
                .filter(|(id, _)| entity_ids.contains(id))
                .map(|(&id, &v)| (id, v))
                .collect(),
            rgba_masks: self
                .rgba_masks
                .iter()
                .copied()
                .filter(|id| entity_ids.contains(id))
                .collect(),
            surfaces: self
                .surfaces
                .iter()
                .filter(|(id, _)| entity_ids.contains(id))
                .map(|(&id, s)| (id, s.clone()))
                .collect(),
            effects: self
                .effects
                .iter()
                .filter(|(id, _)| entity_ids.contains(id))
                .map(|(&id, e)| {
                    (
                        id,
                        PlainEffectCp {
                            passive: e.passive,
                            color: e.color,
                            rebuild_view: e.rebuild_view,
                        },
                    )
                })
                .collect(),
            ripples: self
                .ripples
                .iter()
                .filter(|(id, _)| entity_ids.contains(id))
                .map(|(&id, r)| (id, r.snapshot(now)))
                .collect(),
            lenses: self
                .lenses
                .iter()
                .filter(|(id, _)| entity_ids.contains(id))
                .map(|(&id, l)| (id, l.snapshot()))
                .collect(),
            particles: self
                .particles
                .iter()
                .filter(|(id, _)| entity_ids.contains(id))
                .map(|(&id, p)| (id, p.snapshot()))
                .collect(),
            movies: self
                .movies
                .iter()
                .filter(|(id, _)| entity_ids.contains(id))
                .map(|(&id, m)| (id, m.clone()))
                .collect(),
            frame_animations: self
                .frame_animations
                .iter()
                .filter(|(id, _)| entity_ids.contains(id))
                .map(|(&id, a)| (id, a.clone()))
                .collect(),
            shades: self
                .shades
                .iter()
                .filter(|(id, _)| entity_ids.contains(id))
                .map(|(&id, s)| (id, s.snapshot()))
                .collect(),
            captured_images: self
                .captured_images
                .iter()
                .filter(|(id, _)| entity_ids.contains(id))
                .map(|(&id, p)| (id, p.clone()))
                .collect(),
            animation_image_leases: self
                .animation_image_leases
                .iter()
                .filter(|(id, _)| entity_ids.contains(id))
                .map(|(&id, p)| (id, p.clone()))
                .collect(),
            framed_images: self
                .framed_images
                .iter()
                .copied()
                .filter(|id| entity_ids.contains(id))
                .collect(),
            bitmap_formats: self
                .bitmap_formats
                .iter()
                .filter(|(id, _)| entity_ids.contains(id))
                .map(|(&id, f)| (id, f.clone()))
                .collect(),
            shortcuts: self.shortcuts.clone(),
            hidden_for_text: self
                .hidden_for_text
                .iter()
                .copied()
                .filter(|id| entity_ids.contains(id))
                .collect(),
            history_newline: self.history_newline,
            interrupt: if excluding_interrupt {
                None
            } else {
                self.interrupt.filter(|id| entity_ids.contains(id))
            },
            fullscreen: self.fullscreen,
            video_hold: self.video_hold.clone(),
            stencil_plane_ids: self
                .stencil_planes
                .keys()
                .copied()
                .filter(|id| entity_ids.contains(id))
                .collect(),
            stencil_bitmap_ids: self
                .stencil_bitmaps
                .keys()
                .copied()
                .filter(|id| entity_ids.contains(id))
                .collect(),
            tone_backup_ids: self
                .tone_backups
                .keys()
                .copied()
                .filter(|id| entity_ids.contains(id))
                .collect(),
            embedded_images: BTreeMap::new(),
        };
        checkpoint.validate()?;
        Ok(PendingCheckpoint {
            checkpoint,
            images: images_map.into_iter().collect(),
        })
    }
    fn machine_clone_complete(&self, thread: &mut Thread) -> Result<()> {
        // `Machine::complete` mutates only the supplied thread.
        let mut scratch = Machine::default();
        scratch.complete(thread, Value::Null)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn minimal_checkpoint() -> SlotCheckpoint {
        SlotCheckpoint {
            format: FORMAT.into(),
            schema: SCHEMA,
            slot: 1,
            entry: "main.nss".into(),
            canvas: [800, 600],
            modules: vec!["main".into()],
            variables: BTreeMap::new(),
            flags: BTreeMap::new(),
            arrays: crate::array::Arrays::default(),
            main: 1,
            threads: vec![ThreadCp {
                id: 1,
                thread: Thread {
                    name: "main".into(),
                    frames: Vec::new(),
                    stack: Vec::new(),
                    scopes: Vec::new(),
                    pending: None,
                    selected: false,
                    halted: false,
                },
                entry: vm::Frame {
                    module: "main".into(),
                    routine: "main".into(),
                    pc: 0,
                    base: 0,
                    result: false,
                },
                wait: WaitCp::None,
                enabled: true,
                page: None,
                dialog: None,
                interrupt: false,
                retire_when_done: false,
                destroy_on_done: false,
                owned_scenes: Vec::new(),
            }],
            entities: vec![EntityCp {
                entity: crate::entity::Entity {
                    id: 1,
                    name: "main".into(),
                    parent: None,
                    kind: Kind::Thread,
                    size: [0.0, 0.0],
                    locked: false,
                    hideable: false,
                    container: None,
                    pivot_auto: false,
                },
                layer: Json::Null,
            }],
            aliases: BTreeMap::new(),
            next_entity: 2,
            pages: BTreeMap::new(),
            history: Vec::new(),
            read_marks: BTreeMap::new(),
            no_log: BTreeSet::new(),
            disused: BTreeSet::new(),
            voices: BTreeMap::new(),
            choices: BTreeMap::new(),
            sounds: BTreeMap::new(),
            style: crate::text::Style {
                vertical_glyphs: false,
                font: "default".into(),
                size: 24,
                color: [255; 4],
                outline: None,
                bold: false,
                italic_font: None,
            },
            scrollbars: BTreeMap::new(),
            cameras: BTreeMap::new(),
            blurs: BTreeMap::new(),
            cubes: BTreeMap::new(),
            backlogs: BTreeMap::new(),
            shakes: BTreeMap::new(),
            paths: BTreeMap::new(),
            mask_transitions: BTreeMap::new(),
            alpha_masks: BTreeMap::new(),
            stencils: BTreeMap::new(),
            rgba_masks: BTreeSet::new(),
            surfaces: BTreeMap::new(),
            effects: BTreeMap::new(),
            ripples: BTreeMap::new(),
            lenses: BTreeMap::new(),
            particles: BTreeMap::new(),
            movies: BTreeMap::new(),
            frame_animations: BTreeMap::new(),
            shades: BTreeMap::new(),
            captured_images: BTreeMap::new(),
            animation_image_leases: BTreeMap::new(),
            framed_images: BTreeSet::new(),
            bitmap_formats: BTreeMap::new(),
            shortcuts: BTreeMap::new(),
            hidden_for_text: BTreeSet::new(),
            history_newline: false,
            interrupt: None,
            fullscreen: None,
            video_hold: None,
            stencil_plane_ids: BTreeSet::new(),
            stencil_bitmap_ids: BTreeSet::new(),
            tone_backup_ids: BTreeSet::new(),
            embedded_images: BTreeMap::new(),
        }
    }

    #[test]
    fn validate_rejects_crafted_stage2_checkpoint_anomalies() {
        let base = minimal_checkpoint();
        base.validate().expect("minimal checkpoint valid");

        // 1. Empty path segments (would panic via segments.len() - 1)
        let mut cp = base.clone();
        cp.paths.insert(
            1,
            PathTrackCp {
                segments: Vec::new(),
                progress: TweenCp {
                    start: 0.0,
                    end: 1.0,
                    elapsed_ms: 0,
                    duration_ms: 100,
                    easing: crysirror_scene::layer::Easing::Linear,
                },
            },
        );
        assert!(cp.validate().is_err(), "empty path segments must fail");

        // 2. Unbounded blur count (would hang in 1..=count loop)
        let mut cp = base.clone();
        cp.blurs.insert(
            1,
            blur::BlurCp {
                seed: crysirror_scene::layer::pose_copies::PoseCopy {
                    position: [0.0, 0.0],
                    transform: Default::default(),
                },
                channels: Vec::new(),
                path: None,
                count: 1_000_000,
                interval: 16,
                opacity: 500,
                before: false,
            },
        );
        assert!(cp.validate().is_err(), "unbounded blur count must fail");

        // 3. Overflowing backlog rows * pitch
        let mut cp = base.clone();
        cp.backlogs.insert(
            1,
            backlog::BacklogCp {
                style: base.style.clone(),
                width: 400,
                rows: 100_000,
                pitch: 100_000,
            },
        );
        assert!(cp.validate().is_err(), "overflowing backlog geometry must fail");

        // 4. Dangling Stage 2 entity ID not present in entities
        let mut cp = base.clone();
        cp.alpha_masks.insert(999, "cg/mask.png".into());
        assert!(cp.validate().is_err(), "dangling stage 2 entity ID must fail");

        // 5. Cumulative embedded RGBA budget overflow (> 128 MiB across multiple images)
        let mut cp = base.clone();
        for i in 0..3 {
            // Each 4096x4096 RGBA image = 64 MiB; 3 images = 192 MiB > 128 MiB cap.
            cp.embedded_images.insert(
                format!("img_{i}"),
                EmbeddedImageCp {
                    size: [4096, 4096],
                    png_base64: String::new(),
                },
            );
        }
        assert!(
            cp.validate().is_err(),
            "cumulative embedded RGBA > 128 MiB must fail"
        );
    }
}

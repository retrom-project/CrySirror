// SPDX-License-Identifier: MPL-2.0
//! CreateEffect "Rain", "Drop", "FloatBubble" and "LookupRain" (setup 438A10,
//! 437100, 4385C0, 4390D0; per-frame callbacks 438E90, 437D60, 4389B0, 439360).
//! Each effect owns a fresh transparent w*h surface. Particles walk precomputed
//! straight paths; the native clock adds `speed` path points per 16 ms. The
//! original seeds `rand()` from wall-clock time, so a deterministic generator
//! seeded from the entity id replaces it: motion is statistically equivalent,
//! never frame-identical. Pixel work stays in shared `streak_field` and
//! `tile_compose` operations.
use super::*;
use crysirror_core::image_processing::{ImageInput, ImageJob, ImageProcessState};
use crysirror_scene::projected_mesh::{MeshFrame, Part, Vertex};

/// Direct typed submission batch for GPU particle meshes so updating 256
/// sprites skips building an intermediate `serde_json::Value` DOM tree.
#[derive(Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum ParticleLayerOp {
    SetBlend {
        id: u32,
        blend: &'static str,
    },
    SetPaint {
        id: u32,
        paint: crysirror_scene::layer::Paint,
    },
}
#[derive(Serialize)]
struct ParticleSubmitBatch<'a> {
    layers: &'a [ParticleLayerOp],
    ui: [u8; 0],
}

/// Linear RGB value corresponding to sRGB byte `173` (`0xAD`), used by native
/// rain streaks (`((e+20)<<24)|0xADADAD`).
const RAIN_LINEAR_RGB: f32 = 0.417_885_07;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum Kind {
    Rain,
    Drop,
    Bubble,
    /// 4390D0 creates its own white strip with46EC10(1,16,-1,0x80),
    /// wraps it with491B80, and selects one fixed random Z angle. The width
    /// rounds to4; packed -1 OR alpha<<24 yields alpha255, not128.
    Lookup,
}
impl Kind {
    pub(super) fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "Rain" => Self::Rain,
            "Drop" => Self::Drop,
            "FloatBubble" => Self::Bubble,
            "LookupRain" => Self::Lookup,
            _ => return None,
        })
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Particle {
    from: [i32; 2],
    to: [i32; 2],
    points: i32,
    /// 16.16 path index.
    index: u64,
    speed: i32,
    /// Sprite scale in per mille.
    scale: i32,
    rotation: [i32; 3],
    angle: [i32; 3],
}
impl Particle {
    fn at(&self, i: i32) -> [i32; 2] {
        let n = i64::from(self.points.max(1));
        let i = i64::from(i.clamp(0, self.points));
        let lerp = |a: i32, b: i32| (i64::from(a) + (i64::from(b) - i64::from(a)) * i / n) as i32;
        [
            lerp(self.from[0], self.to[0]),
            lerp(self.from[1], self.to[1]),
        ]
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct ParticlesCp {
    pub kind: Kind,
    pub size: [u32; 2],
    pub particles: Vec<Particle>,
    pub sprite: Option<(String, [u32; 2])>,
    pub lookup_angle: i32,
}
pub(super) struct Particles {
    kind: Kind,
    size: [u32; 2],
    particles: Vec<Particle>,
    sprite: Option<(String, [u32; 2])>,
    last: u64,
    job: Option<ImageJob>,
    lookup_angle: i32,
    gpu_published: bool,
    gpu_blend_checked: bool,
}
impl Particles {
    pub(super) fn snapshot(&self) -> ParticlesCp {
        ParticlesCp {
            kind: self.kind,
            size: self.size,
            particles: self.particles.clone(),
            sprite: self.sprite.clone(),
            lookup_angle: self.lookup_angle,
        }
    }
    pub(super) fn from_cp(cp: ParticlesCp) -> Self {
        Self {
            kind: cp.kind,
            size: cp.size,
            particles: cp.particles,
            sprite: cp.sprite,
            last: 0,
            job: None,
            lookup_angle: cp.lookup_angle,
            gpu_published: false,
            gpu_blend_checked: false,
        }
    }
    /// Build a single-part GPU `ProjectedMesh` representing all currently
    /// visible particles clipped to `[0..w, 0..h]`, matching `tile_compose` /
    /// `streak_field` geometry with 1 GPU draw call and zero CPU rasterization.
    fn build_mesh(&self) -> Result<Option<MeshFrame>> {
        let [w, h] = self.size;
        let (wf, hf) = (w as f32, h as f32);
        let (v_cap, i_cap) = match self.kind {
            Kind::Drop | Kind::Bubble => (self.particles.len() * 4, self.particles.len() * 6),
            Kind::Rain => (self.particles.len() * 8, self.particles.len() * 12),
            Kind::Lookup => (4, 6),
        };
        let mut vertices = Vec::with_capacity(v_cap);
        let mut indices = Vec::with_capacity(i_cap);
        let texture;
        let linear;
        let mut push_quad = |x0: f32,
                             y0: f32,
                             x1: f32,
                             y1: f32,
                             u0: f32,
                             v0: f32,
                             u1: f32,
                             v1: f32,
                             c_top: [f32; 4],
                             c_bot: [f32; 4]| {
            let base = vertices.len() as u32;
            vertices.push(Vertex {
                position: [x0, y0, 0., 1.],
                uv: [u0, v0],
                color: c_top,
                varyings: Vec::new(),
            });
            vertices.push(Vertex {
                position: [x1, y0, 0., 1.],
                uv: [u1, v0],
                color: c_top,
                varyings: Vec::new(),
            });
            vertices.push(Vertex {
                position: [x1, y1, 0., 1.],
                uv: [u1, v1],
                color: c_bot,
                varyings: Vec::new(),
            });
            vertices.push(Vertex {
                position: [x0, y1, 0., 1.],
                uv: [u0, v1],
                color: c_bot,
                varyings: Vec::new(),
            });
            indices.extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
        };
        match self.kind {
            Kind::Drop | Kind::Bubble => {
                let (path, [sw, sh]) = self
                    .sprite
                    .as_ref()
                    .context("N2System particle sprite")?;
                texture = Some(path.clone());
                linear = true;
                let (sw_i, sh_i) = (*sw as i64, *sh as i64);
                for p in &self.particles {
                    let [px, py] = p.at((p.index >> 16) as i32);
                    let k = p.scale * 256 / 1000;
                    let flip = |degrees: i32| {
                        (f64::from(degrees).to_radians().cos() * f64::from(k)) as i64
                    };
                    let kx = flip(p.angle[1]);
                    let ky = flip(p.angle[0]);
                    let dw = sw_i * kx.abs() / 256;
                    let dh = sh_i * ky.abs() / 256;
                    if dw == 0 || dh == 0 {
                        continue;
                    }
                    let dst_x = i64::from(px) - sw_i / 2;
                    let dst_y = i64::from(py) - sh_i / 2;
                    let left = ((dst_x * 2 + sw_i - dw) / 2) as f32;
                    let top = ((dst_y * 2 + sh_i - dh) / 2) as f32;
                    let right = left + dw as f32;
                    let bottom = top + dh as f32;
                    if right <= 0. || bottom <= 0. || left >= wf || top >= hf {
                        continue;
                    }
                    let (raw_u0, raw_u1) = if kx < 0 { (1., 0.) } else { (0., 1.) };
                    let (raw_v0, raw_v1) = if ky < 0 { (1., 0.) } else { (0., 1.) };
                    let cx0 = left.max(0.);
                    let cy0 = top.max(0.);
                    let cx1 = right.min(wf);
                    let cy1 = bottom.min(hf);
                    if cx1 <= cx0 || cy1 <= cy0 {
                        continue;
                    }
                    let tx0 = (cx0 - left) / (right - left);
                    let tx1 = (cx1 - left) / (right - left);
                    let ty0 = (cy0 - top) / (bottom - top);
                    let ty1 = (cy1 - top) / (bottom - top);
                    let u0 = raw_u0 + (raw_u1 - raw_u0) * tx0;
                    let u1 = raw_u0 + (raw_u1 - raw_u0) * tx1;
                    let v0 = raw_v0 + (raw_v1 - raw_v0) * ty0;
                    let v1 = raw_v0 + (raw_v1 - raw_v0) * ty1;
                    push_quad(cx0, cy0, cx1, cy1, u0, v0, u1, v1, [1.; 4], [1.; 4]);
                }
            }
            Kind::Rain => {
                texture = None;
                linear = false;
                const A0: f32 = 20. / 255.;
                const A_MID: f32 = 130. / 255.;
                const A1: f32 = 32. / 255.;
                let mut push_segment = |x: f32, y0: f32, y1: f32, a0: f32, a1: f32| {
                    let cy0 = y0.max(0.);
                    let cy1 = y1.min(hf);
                    if cy1 <= cy0 {
                        return;
                    }
                    let len = (y1 - y0).max(1.);
                    let ca0 = a0 + (a1 - a0) * ((cy0 - y0) / len);
                    let ca1 = a0 + (a1 - a0) * ((cy1 - y0) / len);
                    push_quad(
                        x,
                        cy0,
                        x + 1.,
                        cy1,
                        0.,
                        0.,
                        1.,
                        1.,
                        [RAIN_LINEAR_RGB, RAIN_LINEAR_RGB, RAIN_LINEAR_RGB, ca0],
                        [RAIN_LINEAR_RGB, RAIN_LINEAR_RGB, RAIN_LINEAR_RGB, ca1],
                    );
                };
                for p in &self.particles {
                    let [sx, sy] = p.at((p.index >> 16) as i32);
                    if sx < 0 || sx >= w as i32 {
                        continue;
                    }
                    let x = sx as f32;
                    let y = sy as f32;
                    if y + 196. <= 0. || y >= hf {
                        continue;
                    }
                    push_segment(x, y, y + 97., A0, A_MID);
                    push_segment(x, y + 97., y + 196., A_MID, A1);
                }
            }
            Kind::Lookup => {
                texture = None;
                linear = false;
                let (sin, cos) = f64::from(self.lookup_angle).to_radians().sin_cos();
                let (sin, cos) = (sin as f32, cos as f32);
                let cx = wf * 0.5;
                let cy = hf * 0.5;
                let corners = [(-2.0f32, -8.0f32), (2.0, -8.0), (2.0, 8.0), (-2.0, 8.0)];
                let base = vertices.len() as u32;
                for (lx, ly) in corners {
                    let rx = cx + cos * lx - sin * ly;
                    let ry = cy + sin * lx + cos * ly;
                    vertices.push(Vertex {
                        position: [rx, ry, 0., 1.],
                        uv: [0.5, 0.5],
                        color: [1.; 4],
                        varyings: Vec::new(),
                    });
                }
                indices.extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
            }
        }
        if indices.is_empty() {
            return Ok(None);
        }
        Ok(Some(MeshFrame {
            size: [wf, hf],
            parts: vec![Part {
                vertices,
                indices,
                texture,
                blend: None,
                add: [0.; 3],
                linear,
                program: None,
                depth_test: false,
                depth_write: false,
            }],
        }))
    }
}
pub(super) struct Rng(u64);
impl Rng {
    pub(super) fn new(seed: u64) -> Self {
        Self(seed | 1)
    }
    fn next(&mut self) -> i32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        ((self.0 >> 33) & 0x7fff_ffff) as i32
    }
    /// `(rand() + 1) % n` as used throughout the native setups.
    fn below(&mut self, n: i32) -> i32 {
        (self.next() + 1) % n.max(1)
    }
}
/// 4325A0: alpha ramp of one rain drop, `((e+20)<<24)|0xADADAD`.
fn rain_ramp() -> Vec<u8> {
    let mut e = Vec::with_capacity(196);
    for k in 0..98 {
        e.push((f64::from(k) * 1.142857193946838) as i32);
    }
    for k in 98..196 {
        let previous: i32 = e[k - 1];
        e.push(previous - 1);
    }
    e.into_iter().map(|v| (v + 20) as u8).collect()
}
impl N2SystemVm {
    fn effect_number(&self, name: &str) -> Option<f64> {
        self.machine
            .variables
            .get(name)
            .and_then(|v| v.number().ok())
            .map(f64::from)
    }
    pub(super) fn native_create_particles(
        &mut self,
        host: &mut dyn HostServices,
        current: u32,
        state: &mut Execution,
        args: &Arguments<'_>,
        kind: Kind,
    ) -> Result<bool> {
        let (w, h) = (args.integer(4)?, args.integer(5)?);
        ensure!(
            (1..=2048).contains(&w) && (1..=2048).contains(&h),
            "N2System {kind:?} extent"
        );
        let size = [w as u32, h as u32];
        let sprite_path = match kind {
            Kind::Drop => self
                .machine
                .variables
                .get("SYSTEM_effect_drop_image")
                .and_then(|v| v.string().ok())
                .filter(|s| !s.is_empty()),
            Kind::Bubble => Some("data/particle.png".to_owned()),
            _ => None,
        };
        let mut sprite = None;
        if let Some(raw_path) = sprite_path {
            let path = self.resolve_asset(&raw_path).unwrap_or_else(|_| {
                raw_path
                    .trim()
                    .replace('\\', "/")
                    .trim_start_matches('/')
                    .to_owned()
            });
            if state.particle_sprite.is_none() {
                let metadata = self.images.as_ref().unwrap().clone();
                let probe = path.clone();
                let prefetch = self.asset_prefetch_span(&probe, Some(64 * 1024));
                match self
                    .pool
                    .as_ref()
                    .unwrap()
                    .spawn_with_prefetch(prefetch, move |cancel| {
                    cancel.check()?;
                    Ok(metadata.size(&probe)?)
                }) {
                    Ok(task) => state.particle_sprite = Some(task),
                    Err(e) if e.is::<crysirror_tasks::CapacityExceeded>() => return Ok(false),
                    Err(e) => return Err(e),
                }
            }
            let task = state.particle_sprite.as_mut().unwrap();
            let measured = match task.try_take() {
                Ok(Some(size)) => size,
                Ok(None) => return Ok(false),
                Err(_) => {
                    // 4385C0/437100 abort the effect when the sprite cannot
                    // be loaded; the script continues without it.
                    state.particle_sprite = None;
                    host.append_log(
                        self.client,
                        &format!(
                            "N2System: {kind:?} sprite {path:?} unavailable; effect not created"
                        ),
                    )?;
                    self.machine.complete(&mut state.thread, Value::Null)?;
                    return Ok(true);
                }
            };
            state.particle_sprite = None;
            ensure!(
                measured.iter().all(|n| (1..=4096).contains(n)),
                "N2System particle sprite extent"
            );
            sprite = Some((path, measured));
        }
        let id = self.visual(host, current, args, json!({"kind":"group"}), size, None)?;
        self.submit(
            host,
            vec![json!({"op":"set_clip","id":id,"clip":[0., 0., size[0] as f32, size[1] as f32]})],
            vec![],
        )?;
        self.bitmap_formats.insert(
            id,
            bitmap_read::BitmapFormat {
                origin: None,
                alpha: Some(true),
            },
        );
        let mut rng = Rng::new((u64::from(id) << 32) ^ host.now_ms() ^ 0xa076_1d64_78bd_642f);
        let particles = self.spawn_particles(kind, size, sprite.as_ref().map(|s| s.1), &mut rng);
        let lookup_angle = if kind == Kind::Lookup {
            rng.next() % 360
        } else {
            0
        };
        self.particles.insert(
            id,
            Particles {
                kind,
                size,
                particles,
                sprite,
                last: 0,
                job: None,
                lookup_angle,
                gpu_published: false,
                gpu_blend_checked: true,
            },
        );
        self.machine.complete(&mut state.thread, Value::Null)?;
        Ok(true)
    }
    fn spawn_particles(
        &self,
        kind: Kind,
        size: [u32; 2],
        sprite: Option<[u32; 2]>,
        rng: &mut Rng,
    ) -> Vec<Particle> {
        let (w, h) = (size[0] as i32, size[1] as i32);
        let mut out = Vec::new();
        match kind {
            Kind::Rain => {
                let count = self
                    .effect_number("SYSTEM_effect_rain_dencity")
                    .map_or(128, |v| (v as i32).min(128))
                    .max(0);
                let mut speeds: [i32; 12] = std::array::from_fn(|k| 152 - 8 * k as i32);
                if let Some(v) = self.effect_number("SYSTEM_effect_rain_speed") {
                    let mut value = v as i32;
                    for slot in &mut speeds {
                        *slot = value.max(1);
                        value -= 8;
                    }
                }
                for i in 0..count {
                    let seed = if i == 0 { 64 } else { rng.next() };
                    let x0 = rng.below(w);
                    let y0 = -(seed % 128 + rng.below(h >> 1));
                    let delta = rng.below(64);
                    let x1 = if seed % 2 != 0 {
                        x0 + delta
                    } else {
                        x0 - delta
                    };
                    let x1 = x1.clamp(0, w);
                    out.push(Particle {
                        from: [x0, y0],
                        to: [x1, h],
                        points: (h - y0).clamp(1, 3999),
                        index: 0,
                        speed: speeds[rng.below(12) as usize],
                        scale: 1000,
                        rotation: [0; 3],
                        angle: [0; 3],
                    });
                }
            }
            Kind::Drop => {
                let [sw, sh] = sprite.unwrap_or([64, 64]).map(|n| n as i32);
                let count = self
                    .effect_number("SYSTEM_effect_drop_dencity")
                    .map_or(256, |v| (v as i32).min(256))
                    .max(0);
                let base = [4, 3, 4, 3, 2, 3, 1, 2, 2, 1, 1, 2];
                let weight = [1., 0.75, 1., 0.75, 0.5, 0.75, 0.3, 0.5, 0.5, 0.3, 0.3, 0.5];
                let faster = self.effect_number("SYSTEM_effect_drop_speed");
                let table: Vec<i32> = (0..12)
                    .map(|k| base[k] + faster.map_or(0, |v| (v * weight[k]) as i32))
                    .collect();
                let swing = self
                    .effect_number("SYSTEM_effect_drop_swing")
                    .map_or(0, |v| v as i32);
                let axis = |name: &str| self.effect_number(name).map_or(0, |v| v as i32);
                let turns = [
                    axis("SYSTEM_effect_drop_rotate_x"),
                    axis("SYSTEM_effect_drop_rotate_y"),
                    axis("SYSTEM_effect_drop_rotate_z"),
                ];
                let scales = [1000, 400, 800, 200];
                for i in 0..count {
                    let kind = rng.below(4) as usize;
                    let x0 = rng.below(w);
                    let y0 = -rng.below(h >> 1);
                    let sway = if swing > 0 {
                        rng.below(swing * 2 + 1) - swing
                    } else {
                        0
                    };
                    let delta = rng.below(128) * if rng.next() % 2 == 0 { 1 } else { -1 };
                    let y1 = h + 2 * sh;
                    out.push(Particle {
                        from: [x0, y0],
                        to: [x0 + delta + sway, y1],
                        points: (y1 - y0).clamp(1, 3999),
                        index: 0,
                        speed: table[3 * kind + rng.below(3) as usize].max(1),
                        scale: scales[kind],
                        rotation: turns.map(|n| if n > 0 { i % n + 1 } else { 0 }),
                        angle: [0; 3],
                    });
                    let _ = sw;
                }
            }
            Kind::Bubble => {
                let [_, sh] = sprite.unwrap_or([64, 64]).map(|n| n as i32);
                let scales = [1000, 600, 800, 200];
                let speeds = [10, 9, 8, 7, 6, 5, 4, 3, 4, 3, 2, 3];
                for _ in 0..16 {
                    let kind = rng.below(4) as usize;
                    let x0 = rng.below(w);
                    let top = -rng.below((h >> 1).max(1));
                    let drift = rng.below(128) * if rng.next() % 2 == 0 { 1 } else { -1 };
                    let y0 = h + sh + 128;
                    out.push(Particle {
                        from: [x0 + drift, y0],
                        to: [x0, top],
                        points: (y0 - top).clamp(1, 3999),
                        index: 0,
                        speed: speeds[3 * kind + rng.below(3) as usize],
                        scale: scales[kind],
                        rotation: [0; 3],
                        angle: [0; 3],
                    });
                }
            }
            Kind::Lookup => {}
        }
        out
    }
    pub(super) fn update_particles(&mut self, host: &mut dyn HostServices) -> Result<()> {
        let now = host.now_ms();
        let ids = self.particles.keys().copied().collect::<Vec<_>>();
        let mut gpu_ops: Vec<ParticleLayerOp> = Vec::new();
        for id in ids {
            if !self.layer_effectively_visible(host, id)? {
                let fx = self.particles.get_mut(&id).unwrap();
                if fx.last != 0 {
                    fx.last = now;
                }
                continue;
            }
            let use_gpu = !self.has_rgba_mask_ancestor(id) && !self.shades.contains_key(&id);
            if use_gpu {
                let need_blend_check = !self.particles[&id].gpu_blend_checked;
                if need_blend_check {
                    let layer = self.layer(host, id)?;
                    if layer["blend"].get("stored_byte").is_some() {
                        let mode = Self::blend_mode_name(&layer["blend"]);
                        gpu_ops.push(ParticleLayerOp::SetBlend { id, blend: mode });
                    }
                    self.particles.get_mut(&id).unwrap().gpu_blend_checked = true;
                }
                let fx = self.particles.get_mut(&id).unwrap();
                fx.job = None;
                // LookupRain is a static rotated strip after its first draw.
                if fx.kind == Kind::Lookup && fx.gpu_published {
                    continue;
                }
                let interval = match fx.kind {
                    Kind::Rain | Kind::Drop => 42,
                    Kind::Lookup => 32,
                    _ => 16,
                };
                if fx.last != 0 && now.saturating_sub(fx.last) < interval {
                    continue;
                }
                let elapsed = if fx.last == 0 {
                    16
                } else {
                    now.saturating_sub(fx.last).min(250)
                };
                fx.last = now;
                for p in &mut fx.particles {
                    p.index += (i64::from(p.speed) * elapsed as i64 * 65536 / 16) as u64;
                    if (p.index >> 16) as i32 >= p.points {
                        p.index = 0;
                    }
                    for axis in 0..3 {
                        p.angle[axis] = (p.angle[axis] + p.rotation[axis] * 3) % 360;
                    }
                }
                let paint = match fx.build_mesh()? {
                    Some(frame) => crysirror_scene::layer::Paint::ProjectedMesh {
                        frame: Arc::new(frame),
                        tint: [255; 4],
                    },
                    None => crysirror_scene::layer::Paint::Group {
                        tint: [255; 4],
                        add: [0.; 3],
                    },
                };
                fx.gpu_published = true;
                gpu_ops.push(ParticleLayerOp::SetPaint { id, paint });
                if let Some(old) = self.captured_images.remove(&id) {
                    host.release_image_resource(self.client, &old)?;
                }
                continue;
            }
            let fx = self.particles.get_mut(&id).unwrap();
            fx.gpu_published = false;
            if let Some(job) = &mut fx.job {
                match job.poll()? {
                    ImageProcessState::Pending => continue,
                    ImageProcessState::Failed(e) => bail!("N2System {:?}: {e}", fx.kind),
                    ImageProcessState::Ready(image) => {
                        fx.job = None;
                        self.publish_capture(host, id, image)?;
                    }
                }
            }
            let fx = self.particles.get_mut(&id).unwrap();
            // Rain/Drop update after 42 ms (438E90/437D60); the others every frame.
            let interval = match fx.kind {
                Kind::Rain | Kind::Drop => 42,
                Kind::Lookup => 32,
                _ => 16,
            };
            if now.saturating_sub(fx.last) < interval {
                continue;
            }
            let elapsed = if fx.last == 0 {
                16
            } else {
                now.saturating_sub(fx.last).min(250)
            };
            fx.last = now;
            for p in &mut fx.particles {
                p.index += (i64::from(p.speed) * elapsed as i64 * 65536 / 16) as u64;
                if (p.index >> 16) as i32 >= p.points {
                    p.index = 0;
                }
                for axis in 0..3 {
                    p.angle[axis] = (p.angle[axis] + p.rotation[axis] * 3) % 360;
                }
            }
            let [w, h] = fx.size;
            let (input, effects) = match fx.kind {
                Kind::Rain => {
                    let streaks = fx
                        .particles
                        .iter()
                        .map(|p| p.at((p.index >> 16) as i32))
                        .collect::<Vec<_>>();
                    (
                        ImageInput::Solid {
                            size: fx.size,
                            color: [0; 4],
                        },
                        serde_json::to_vec(&json!([{"kind":"streak_field","spec":{
                            "streaks":streaks,"ramp":rain_ramp(),"color":[173,173,173]}}]))?,
                    )
                }
                Kind::Drop | Kind::Bubble => {
                    let (path, [sw, sh]) = fx.sprite.clone().context("N2System particle sprite")?;
                    let tiles = fx
                        .particles
                        .iter()
                        .map(|p| {
                            let [x, y] = p.at((p.index >> 16) as i32);
                            let k = p.scale * 256 / 1000;
                            let flip = |degrees: i32| {
                                ((f64::from(degrees).to_radians().cos()) * f64::from(k)) as i32
                            };
                            json!({"src":[0,0,sw,sh],
                                "dst":[x - sw as i32 / 2, y - sh as i32 / 2],
                                "scale":[flip(p.angle[1]), flip(p.angle[0])],"opacity":255})
                        })
                        .collect::<Vec<_>>();
                    (
                        ImageInput::Asset {
                            path,
                            size: [sw, sh],
                            fingerprint: None,
                        },
                        serde_json::to_vec(&json!([{"kind":"tile_compose","spec":{
                            "canvas":[w,h],"tiles":tiles}}]))?,
                    )
                }
                // 439360 clears/repaints after32ms, but never advances the
                // angle or its unused speed slot. Do not invent a spinner or
                // an external texture dependency from the effect's name.
                Kind::Lookup => (
                    ImageInput::Solid {
                        size: [4, 16],
                        color: [255; 4],
                    },
                    serde_json::to_vec(&json!([{"kind":"tile_compose","spec":{
                        "canvas":fx.size,"tiles":[{"src":[0,0,4,16],
                            "dst":[(w/2) as i32-2,(h/2) as i32-8],
                            "scale":[256,256],"opacity":255,"rotation_degrees":fx.lookup_angle}]
                    }}]))?,
                ),
            };
            match self
                .images
                .as_ref()
                .unwrap()
                .begin_process(input, Arc::from(effects))
            {
                Ok(job) => self.particles.get_mut(&id).unwrap().job = Some(job),
                Err(Error::Limit("image preparation task capacity")) => {}
                Err(e) => return Err(e.into()),
            }
        }
        if !gpu_ops.is_empty() {
            let payload = serde_json::to_vec(&ParticleSubmitBatch {
                layers: &gpu_ops,
                ui: [],
            })?;
            host.submit_engine(self.client, 1, &payload)?;
        }
        Ok(())
    }
}

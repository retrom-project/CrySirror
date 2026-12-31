// SPDX-License-Identifier: MPL-2.0
//! SetBlur413600/44B830/457840/465B80 configures pose echoes, not a bitmap
//! blur. 45B850 draws oldest first at a constant thousandths opacity; the
//! final flag chooses before/after the live sprite. 465E80 independently
//! rewinds movement/rotation/scale channels; replacements reset that channel.
use super::*;
use crysirror_scene::{
    animation::{CubicBezierPath, ScalarTween},
    layer::{
        LayerSpec, MotionProperty,
        pose_copies::{LaggedPose, PoseCopies, PoseCopy},
    },
};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct BlurChannelCp {
    pub property: MotionProperty,
    pub start: f32,
    pub end: f32,
    pub elapsed_ms: u64,
    pub duration_ms: u64,
    pub easing: crysirror_scene::layer::Easing,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct BlurPathCp {
    pub start: f32,
    pub end: f32,
    pub elapsed_ms: u64,
    pub duration_ms: u64,
    pub easing: crysirror_scene::layer::Easing,
    pub segments: Vec<CubicBezierPath>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct BlurCp {
    pub seed: PoseCopy,
    pub channels: Vec<BlurChannelCp>,
    pub path: Option<BlurPathCp>,
    pub count: usize,
    pub interval: u64,
    pub opacity: u16,
    pub before: bool,
}

pub(super) struct Blur {
    poses: LaggedPose,
    seed: PoseCopy,
    channels: BTreeMap<MotionProperty, ScalarTween>,
    path: Option<(ScalarTween, Vec<CubicBezierPath>)>,
    count: usize,
    interval: u64,
    opacity: u16,
    before: bool,
    published: bool,
}
impl Blur {
    pub(super) fn snapshot(&self, now: u64) -> BlurCp {
        let channels = self
            .channels
            .iter()
            .map(|(&property, t)| BlurChannelCp {
                property,
                start: t.start,
                end: t.end,
                elapsed_ms: now.saturating_sub(t.started_ms),
                duration_ms: t.duration_ms,
                easing: t.easing,
            })
            .collect();
        let path = self.path.as_ref().map(|(t, segments)| BlurPathCp {
            start: t.start,
            end: t.end,
            elapsed_ms: now.saturating_sub(t.started_ms),
            duration_ms: t.duration_ms,
            easing: t.easing,
            segments: segments.clone(),
        });
        BlurCp {
            seed: self.seed.clone(),
            channels,
            path,
            count: self.count,
            interval: self.interval,
            opacity: self.opacity,
            before: self.before,
        }
    }
    pub(super) fn restore(cp: &BlurCp, now: u64) -> Result<Self> {
        let mut poses = LaggedPose::new(cp.seed.clone())?;
        let mut channels = BTreeMap::new();
        for ch in &cp.channels {
            let tween = super::checkpoint::rebase_tween_from(
                ch.start,
                ch.end,
                ch.elapsed_ms,
                ch.duration_ms,
                ch.easing,
                now,
            )?;
            poses.begin(ch.property, tween)?;
            channels.insert(ch.property, tween);
        }
        let path = if let Some(p) = &cp.path {
            let tween = super::checkpoint::rebase_tween_from(
                p.start,
                p.end,
                p.elapsed_ms,
                p.duration_ms,
                p.easing,
                now,
            )?;
            poses.begin_path(tween, p.segments.clone())?;
            Some((tween, p.segments.clone()))
        } else {
            None
        };
        Ok(Self {
            poses,
            seed: cp.seed.clone(),
            channels,
            path,
            count: cp.count,
            interval: cp.interval,
            opacity: cp.opacity,
            before: cp.before,
            published: false,
        })
    }
    pub(super) fn active(&self, now: u64) -> Result<bool> {
        let current = self.poses.sample(now)?;
        for age in 1..=self.count {
            if self
                .poses
                .sample(now.saturating_sub(age as u64 * self.interval))?
                != current
            {
                return Ok(true);
            }
        }
        Ok(false)
    }
}
impl N2SystemVm {
    pub(super) fn native_blur(
        &mut self,
        host: &mut dyn HostServices,
        current: u32,
        args: &Arguments<'_>,
    ) -> Result<()> {
        ensure!(
            matches!(args.len(), 2 | 5 | 6),
            "N2System SetBlur signature"
        );
        let (enabled, count, opacity, interval, before) = if args.len() == 2 {
            (args.truth(1).unwrap_or(false), 0, 0, 0, false)
        } else if args.len() == 5
            && matches!(args.value(1), Value::Number(_))
            && matches!(args.value(2), Value::Boolean(_))
        {
            // Swapped 5-argument form: SetBlur(target, count, enabled, opacity, interval)
            (
                args.truth(2)?,
                args.integer(1)?,
                args.integer(3)?,
                args.integer(4)?,
                false,
            )
        } else {
            let enabled = args.truth(1)?;
            let count = args.integer(2)?;
            let opacity = args.integer(3)?;
            let interval = args.integer(4)?;
            let before = if args.len() >= 6 {
                args.truth(5)?
            } else {
                false
            };
            (enabled, count, opacity, interval, before)
        };
        // 465B80 rejects these before changing the previous allocation.
        if enabled && (count > 128 || !(1..=1000).contains(&opacity)) {
            return Ok(());
        }
        ensure!(
            !enabled || interval >= 0,
            "N2System negative echo interval has an unaudited native clock conversion"
        );
        let mut targets = BTreeSet::new();
        for root in self.query(current, &args.string(0)?)? {
            targets.extend(self.entities.bitmap_targets(root));
        }
        let mut updates = Vec::new();
        for id in targets {
            if !matches!(self.entities.nodes[&id].kind, Kind::Visual) {
                continue;
            }
            let layer: LayerSpec = serde_json::from_value(self.layer(host, id)?)?;
            if !matches!(
                layer.paint,
                crysirror_scene::layer::Paint::Image { .. }
                    | crysirror_scene::layer::Paint::Solid { .. }
            ) {
                continue;
            }
            if enabled {
                ensure!(
                    !self.movies.contains_key(&id) && !self.frame_animations.contains_key(&id),
                    "N2System pose echo over mutable playback requires native reset hooks"
                );
            }
            let blur = if enabled && count > 0 {
                let seed = PoseCopy {
                    position: [layer.rect[0], layer.rect[1]],
                    transform: layer.transform,
                };
                Some(Blur {
                    poses: LaggedPose::new(seed.clone())?,
                    seed,
                    channels: BTreeMap::new(),
                    path: None,
                    count: count as usize,
                    interval: interval as u64,
                    opacity: opacity as u16,
                    before,
                    published: false,
                })
            } else {
                None
            };
            updates.push((id, blur));
        }
        ensure!(
            self.blurs
                .iter()
                .filter(|(id, _)| !updates.iter().any(|(n, _)| n == *id))
                .map(|(_, b)| b.count)
                .sum::<usize>()
                + updates
                    .iter()
                    .filter_map(|(_, b)| b.as_ref())
                    .map(|b| b.count)
                    .sum::<usize>()
                <= 4096,
            "N2System pose echo budget"
        );
        self.submit(
            host,
            updates
                .iter()
                .map(|(id, _)| json!({"op":"set_pose_copies","id":id,"copies":null}))
                .collect(),
            vec![],
        )?;
        for (id, blur) in updates {
            if let Some(blur) = blur {
                self.blurs.insert(id, blur);
            } else {
                self.blurs.remove(&id);
            }
        }
        Ok(())
    }
    pub(super) fn record_blur_motion(
        &mut self,
        host: &mut dyn HostServices,
        id: u32,
        property: &str,
        to: f32,
        duration: u64,
        easing: Json,
    ) -> Result<()> {
        if !self.blurs.contains_key(&id) {
            return Ok(());
        }
        let property: MotionProperty = serde_json::from_value(json!(property))?;
        if property == MotionProperty::Opacity {
            return Ok(());
        }
        let layer: LayerSpec = serde_json::from_value(self.layer(host, id)?)?;
        let from = match property {
            MotionProperty::X => layer.rect[0],
            MotionProperty::Y => layer.rect[1],
            MotionProperty::Z => layer.transform.z,
            MotionProperty::ScaleX => layer.transform.scale_x,
            MotionProperty::ScaleY => layer.transform.scale_y,
            MotionProperty::ScaleZ => layer.transform.scale_z,
            MotionProperty::RotationX => layer.transform.rotate_x,
            MotionProperty::RotationY => layer.transform.rotate_y,
            MotionProperty::RotationZ => layer.transform.rotate,
            _ => bail!("N2System unsupported pose echo channel"),
        };
        let curve = ScalarTween::new(
            from,
            to,
            host.now_ms(),
            duration,
            serde_json::from_value(easing)?,
        )?;
        let blur = self.blurs.get_mut(&id).unwrap();
        blur.poses.begin(property, curve)?;
        blur.channels.insert(property, curve);
        Ok(())
    }
    pub(super) fn record_blur_path(&mut self, id: u32, path: &graphics::PathTrack) -> Result<()> {
        if let Some(blur) = self.blurs.get_mut(&id) {
            blur.poses
                .begin_path(path.progress, path.segments.clone())?;
            blur.path = Some((path.progress, path.segments.clone()));
        }
        Ok(())
    }
    pub(super) fn sample_blurs(&mut self, host: &mut dyn HostServices) -> Result<()> {
        let now = host.now_ms();
        let mut commands = Vec::new();
        let mut published = Vec::new();
        for (&id, blur) in &self.blurs {
            let current = blur.poses.sample(now)?;
            let poses = (1..=blur.count)
                .rev()
                .map(|age| {
                    blur.poses
                        .sample(now.saturating_sub(age as u64 * blur.interval))
                })
                .collect::<Result<Vec<_>>>()?;
            let visible = poses.iter().any(|pose| pose != &current);
            if visible || blur.published {
                let copies = visible.then_some(PoseCopies {
                    before: blur.before,
                    opacity: blur.opacity,
                    poses,
                });
                commands.push(json!({"op":"set_pose_copies","id":id,"copies":copies}));
                published.push((id, visible));
            }
        }
        self.submit(host, commands, vec![])?;
        for (id, visible) in published {
            self.blurs.get_mut(&id).unwrap().published = visible;
        }
        Ok(())
    }
    pub(super) fn reset_blur_bitmap(&mut self, host: &mut dyn HostServices, id: u32) -> Result<()> {
        if !self.blurs.contains_key(&id) {
            return Ok(());
        }
        let layer: LayerSpec = serde_json::from_value(self.layer(host, id)?)?;
        let seed = PoseCopy {
            position: [layer.rect[0], layer.rect[1]],
            transform: layer.transform,
        };
        let poses = LaggedPose::new(seed.clone())?;
        self.submit(
            host,
            vec![json!({"op":"set_pose_copies","id":id,"copies":null})],
            vec![],
        )?;
        let blur = self.blurs.get_mut(&id).unwrap();
        blur.poses = poses;
        blur.seed = seed;
        blur.channels.clear();
        blur.path = None;
        blur.published = false;
        Ok(())
    }
}

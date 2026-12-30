// SPDX-License-Identifier: MPL-2.0
//! Destination-reading byte kernels share the image worker's colour contract.
use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum GammaHwBlend {
    Normal = 0,
    Screen = 1,
    Multiply = 2,
    Lighten = 3,
    Darken = 4,
    Add = 5,
    Subtract = 6,
    LinearBurn = 7,
}

impl GammaHwBlend {
    pub(super) const COUNT: usize = 8;
    pub(super) const ALL: [Self; Self::COUNT] = [
        Self::Normal,
        Self::Screen,
        Self::Multiply,
        Self::Lighten,
        Self::Darken,
        Self::Add,
        Self::Subtract,
        Self::LinearBurn,
    ];

    #[inline]
    pub(super) fn index(self) -> usize {
        self as usize
    }
}

/// Returns the fixed-function gamma-space hardware blend equivalent for a
/// `Blend::StoredByte` mode when the destination attachment is gamma-encoded
/// UNORM and destination alpha already satisfies `force_output_opaque`.
/// Exotic modes (`Overlay`, `HardLight`, `Difference`, `Exclusion`, `LinearLight`,
/// `PinLight`, `Scalar256..Table`) and non-opaque targets with `force_output_opaque`
/// return `None` and stay on `fs_stored` with destination capture.
#[inline]
pub(super) fn gamma_hw_blend(blend: Blend, target_alpha_opaque: bool) -> Option<GammaHwBlend> {
    let Blend::StoredByte {
        mode,
        force_output_opaque,
        ..
    } = blend
    else {
        return None;
    };
    if force_output_opaque && !target_alpha_opaque {
        return None;
    }
    use crysirror_image::rgb_lut::ConstantByteBlend as M;
    match mode {
        M::Normal => Some(GammaHwBlend::Normal),
        M::Screen => Some(GammaHwBlend::Screen),
        M::Multiply => Some(GammaHwBlend::Multiply),
        M::Lighten => Some(GammaHwBlend::Lighten),
        M::Darken => Some(GammaHwBlend::Darken),
        M::Add => Some(GammaHwBlend::Add),
        M::Subtract => Some(GammaHwBlend::Subtract),
        M::LinearBurn => Some(GammaHwBlend::LinearBurn),
        _ => None,
    }
}

pub(super) fn uses_stored(p: &Primitive) -> bool {
    matches!(p.blend, Blend::StoredByte { .. })
        || match &p.paint {
            Paint::ProjectedMesh { frame, .. } => frame
                .parts
                .iter()
                .any(|part| matches!(part.blend, Some(Blend::StoredByte { .. }))),
            _ => false,
        }
}

/// Whether `p` may require a destination backdrop copy into `BACKDROP_KEY`
/// even when the main frame supports hardware gamma-space `StoredByte` blending.
pub(super) fn needs_backdrop_capture(
    p: &Primitive,
    flushing_target_writes: bool,
    frame_alpha_opaque: bool,
) -> bool {
    let can_use_main_gamma = !flushing_target_writes
        && p.output.is_none()
        && p.coverage == crysirror_scene::layer::coverage::Operation::None
        && p.filter.as_ref().and_then(|f| f.program.as_ref()).is_none()
        && !p
            .filter
            .as_ref()
            .and_then(|f| f.stencil.as_ref())
            .is_some_and(|s| s.rgba);
    if matches!(p.blend, Blend::StoredByte { .. }) {
        if !can_use_main_gamma || gamma_hw_blend(p.blend, frame_alpha_opaque).is_none() {
            return true;
        }
    }
    if let Paint::ProjectedMesh { frame, .. } = &p.paint {
        for part in &frame.parts {
            let blend = part.blend.unwrap_or(p.blend);
            if matches!(blend, Blend::StoredByte { .. })
                && (!can_use_main_gamma || gamma_hw_blend(blend, frame_alpha_opaque).is_none())
            {
                return true;
            }
        }
    }
    false
}
pub(super) fn configure(record: &mut FilterGpu, blend: Blend, origin: [f32; 2], opacity: u8) {
    if let Blend::StoredByte {
        mode,
        force_source_opaque,
        force_output_opaque,
    } = blend
    {
        use crysirror_image::rgb_lut::ConstantByteBlend as M;
        let id = match mode {
            M::Normal => 1,
            M::Screen => 2,
            M::Multiply => 3,
            M::Difference => 4,
            M::Lighten => 5,
            M::Darken => 6,
            M::Add => 7,
            M::Subtract => 8,
            M::LinearBurn => 9,
            M::Overlay => 10,
            M::HardLight => 11,
            M::Exclusion => 12,
            M::LinearLight => 13,
            M::PinLight => 14,
            M::Scalar256 => 15,
            M::OpaqueScalar256 => 16,
            M::OpaqueScreen255 => 17,
            M::OpaqueMultiply255 => 18,
            M::MaskSeparate256 => 19,
            M::MaskPiecewise256{..} => 20,
            M::AlphaOver255 => 21,
            M::Table { .. } => 22,
        };
        // Exact binary fraction; do not overfill the packed flag/opacity word.
        let kind=match mode {
            M::MaskPiecewise256{weight}=>id as f32+f32::from(weight)/512.,
            // 15-bit payload: op (5 bits), opacity 0..=256 (9), alpha flag (1).
            M::Table{blend,opacity,alpha_channel}=>{
                let payload=u32::from(blend.index())|(u32::from(opacity.min(256))<<5)|(u32::from(alpha_channel)<<14);
                id as f32+payload as f32/32768.
            }
            _=>id as f32,
        };
        record.i = [
            kind,
            origin[0],
            origin[1],
            (u32::from(force_source_opaque)
                | (u32::from(force_output_opaque) << 1)
                | (u32::from(opacity) << 8)) as f32,
        ];
    }
}

//! Native ABMP key records. Field names/strides are checked against
//! TABMPLayer10.LoadFromStream/ExportStringList; interpolation uses the engine
//! ScalarTween. Native records are never rendered to a private framebuffer.
use super::*;
mod compact;
mod legacy;
use compact::compact_key;
#[derive(Clone)]
pub(super) struct Animation {
    pub size: [u32; 2],
    pub depth: u32,
    pub motions: Vec<Motion>,
    pub capture_both: bool,
    /// `*value[n]` defaults in the same raw units the script writes through
    /// `exv`; the third field is the display scale applied by the value bank.
    pub external: [f32; 32],
    pub external_scale: [f32; 32],
    /// `*rep[0..31]=alias,value` symbolic aliases applied before numeric `exv`
    /// and `*value[n]` conversion (native TABMP header memo).
    pub external_aliases: Vec<(String, String)>,
    /// Header memo (TABMPData+3C), assigned to a list by `mem`.
    pub memo: String,
}
#[derive(Clone)]
pub(super) struct Motion {
    pub name: String,
    pub duration_ms: u64,
    pub layers: Vec<Track>,
}
#[derive(Clone)]
pub(super) struct Track {
    pub name: String,
    /// Native track+45 initializes its renderer enable slot (59DEC0) and
    /// independently gates its sound events (59EE58).
    pub enabled: bool,
    pub channel: u8,
    pub frames: Vec<[i32; 115]>,
}
struct Reader<'a> {
    b: &'a [u8],
    at: usize,
    wide: bool,
}
impl Reader<'_> {
    fn take(&mut self, n: usize) -> Result<&[u8]> {
        let end = self.at.checked_add(n).context("ABMP cursor overflow")?;
        ensure!(end <= self.b.len(), "truncated ABMP animation");
        let b = &self.b[self.at..end];
        self.at = end;
        Ok(b)
    }
    fn byte(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn word(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into()?))
    }
    fn int(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into()?))
    }
    fn text(&mut self) -> Result<String> {
        self.text_with_wide(self.wide)
    }
    fn text_with_wide(&mut self, wide: bool) -> Result<String> {
        let n = self.word()? as usize;
        ensure!(n <= 32768, "ABMP string size");
        if !wide {
            let bytes = self.take(n)?;
            if let Some(text) = encoding_rs::SHIFT_JIS
                .decode_without_bom_handling_and_without_replacement(bytes)
            {
                return Ok(text.into_owned());
            }
            return encoding_rs::GB18030
                .decode_without_bom_handling_and_without_replacement(bytes)
                .map(|s| s.into_owned())
                .context("ABMP string encoding");
        }
        let b = self.take(n * 2)?;
        String::from_utf16(
            &b.chunks_exact(2)
                .map(|b| u16::from_le_bytes([b[0], b[1]]))
                .collect::<Vec<_>>(),
        )
        .context("ABMP string encoding")
    }
    fn tag(&mut self) -> Result<String> {
        Ok(std::str::from_utf8(self.take(16)?)?
            .trim_end_matches('\0')
            .into())
    }
}
/// Native metadata uses Delphi number text. `*value` defaults and `exv` strings
/// may be written as hexadecimal integer literals (`$FFFFFF`); the native value
/// bank clamps to 0xFFFFFF, so keep the literal's numeric value instead of rejecting it.
fn parse_value(text: &str) -> Option<f32> {
    let text = text.trim();
    if let Ok(value) = text.parse::<f32>() {
        return Some(value);
    }
    let (negative, digits) = text
        .strip_prefix('-')
        .map_or((false, text), |rest| (true, rest));
    let Some(digits) = digits.strip_prefix('$') else {
        return crate::expression::parse_integer(text).map(|n| n as f32);
    };
    let value = i64::from_str_radix(digits, 16).ok()?;
    Some(if negative { -(value as f32) } else { value as f32 })
}

fn strip_ascii_prefix<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let head = text.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &text[prefix.len()..])
}

/// Parses `*rep[0..31]=alias,replacement` declarations from the ABMP header memo
/// in slot order, matching the native 32-slot TABMP replacement table.
fn parse_external_aliases(metadata: &str) -> Vec<(String, String)> {
    let mut slots: [Option<(String, String)>; 32] = std::array::from_fn(|_| None);
    for line in metadata.lines().map(str::trim) {
        let Some(rest) = strip_ascii_prefix(line, "*rep[") else {
            continue;
        };
        let Some((index, rest)) = rest.split_once(']') else {
            continue;
        };
        let Some(rest) = rest.strip_prefix('=') else {
            continue;
        };
        let Ok(index) = index.trim().parse::<usize>() else {
            continue;
        };
        if index >= slots.len() {
            continue;
        }
        let Some((alias, replacement)) = rest.split_once(',') else {
            continue;
        };
        let alias = alias.trim();
        if alias.is_empty() {
            continue;
        }
        slots[index] = Some((alias.to_owned(), replacement.trim().to_owned()));
    }
    slots.into_iter().flatten().collect()
}

/// Resolves a TABMP external value string against `*rep` aliases (checking the
/// current bundle first, then the owning root bundle for nested ABMPs) and
/// parses decimal or `$` hex literals with Delphi `StrToFloatDef`/`StrToIntDef`
/// fallback to `default` for empty, non-numeric, or non-finite inputs.
pub(super) fn resolve_external(
    text: &str,
    aliases: &[(String, String)],
    fallback_aliases: &[(String, String)],
    default: f32,
) -> f32 {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return default;
    }
    let mapped = aliases
        .iter()
        .chain(fallback_aliases.iter())
        .find(|(alias, _)| alias.eq_ignore_ascii_case(trimmed))
        .map(|(_, replacement)| replacement.as_str())
        .filter(|replacement| !replacement.is_empty())
        .unwrap_or(trimmed);
    parse_value(mapped)
        .filter(|value| value.is_finite())
        .unwrap_or(default)
}

impl Animation {
    pub fn parse(bytes: &[u8], wide: bool, section: &str) -> Result<Self> {
        let mut r = Reader {
            b: bytes,
            at: 0,
            wide,
        };
        r.text()?;
        // Native TABMPData.LoadFromStream header layouts:
        //   abdata10: name, width, height, count
        //   abdata11: name, width, height, total_time, memo, count
        //   abdata12: name, width, height, total_time, loop_begin, memo, count
        //   abdata13: name, version, width, height, total_time, loop_begin,
        //             [if version >= 1: cycle_time], memo, count
        //   abdata14: name, version, width, height, loop_begin, total_time,
        //             cycle_time, memo, count
        //   abdata15: name, version (<= 2), width, height,
        //             [if version >= 2: depth], memo, count
        // Only abdata15 version >= 2 serializes viewport depth (`sizedepth`);
        // earlier formats serialize motion timing fields in that slot instead.
        let positive_ms = |raw: u32| {
            let signed = raw as i32;
            (signed > 0).then_some(u64::from(raw))
        };
        let (size, depth, header_duration, metadata) = match section {
            "abdata10" => {
                let size = [r.int()?, r.int()?];
                (size, 0, None, String::new())
            }
            "abdata11" => {
                let size = [r.int()?, r.int()?];
                let total_time = r.int()?;
                (size, 0, positive_ms(total_time), r.text()?)
            }
            "abdata12" => {
                let size = [r.int()?, r.int()?];
                let total_time = r.int()?;
                let _loop_begin = r.int()?;
                (size, 0, positive_ms(total_time), r.text()?)
            }
            "abdata13" => {
                let version = r.int()? as i32;
                let size = [r.int()?, r.int()?];
                let total_time = r.int()?;
                let _loop_begin = r.int()?;
                if version >= 1 {
                    let _cycle_time = r.int()?;
                }
                (size, 0, positive_ms(total_time), r.text()?)
            }
            "abdata14" => {
                let _version = r.int()?;
                let size = [r.int()?, r.int()?];
                let _loop_begin = r.int()?;
                let total_time = r.int()?;
                let _cycle_time = r.int()?;
                (size, 0, positive_ms(total_time), r.text()?)
            }
            "abdata15" => {
                let version = r.int()? as i32;
                ensure!(
                    (0..=2).contains(&version),
                    "unsupported ABMP data version {version}"
                );
                let size = [r.int()?, r.int()?];
                let depth = if version >= 2 { r.int()? } else { 0 };
                (size, depth, None, r.text()?)
            }
            _ => bail!("unsupported ABMP data section {section}"),
        };
        ensure!(size.iter().all(|n| *n <= 8192), "ABMP viewport size");
        // Native TABMPData stores depth as an uncapped 3D Z-axis reference
        // length (only used as a float divisor for nested scale_z, never for
        // surface allocation). Shipped nested ABMPs author values like 10000;
        // keep a generous finite sanity bound well within exact f32 integers.
        ensure!(depth <= 1_000_000, "ABMP viewport depth");
        let capture_both = metadata
            .lines()
            .any(|line| line.trim().eq_ignore_ascii_case("*CaptureFadein=1"));
        let external_aliases = parse_external_aliases(&metadata);
        // `*value[n]=default[,unused][,scale]` declares the initial raw value
        // written through `exv` and the scale the animation applies to it.
        let mut external = [0.; 32];
        let mut external_scale = [1.; 32];
        for line in metadata.lines().map(str::trim) {
            let Some(rest) = strip_ascii_prefix(line, "*value[") else {
                continue;
            };
            let Some((index, rest)) = rest.split_once(']') else {
                continue;
            };
            let Some(rest) = rest.strip_prefix('=') else {
                continue;
            };
            let Ok(index) = index.trim().parse::<usize>() else {
                continue;
            };
            if index >= external.len() {
                continue;
            }
            let fields = rest.split(',').map(str::trim).collect::<Vec<_>>();
            let default = resolve_external(fields[0], &external_aliases, &[], 0.);
            let scale = fields
                .get(2)
                .filter(|value| !value.is_empty())
                .map_or(1., |value| resolve_external(value, &external_aliases, &[], 1.));
            external[index] = default;
            external_scale[index] = scale;
        }
        let count = r.byte()?;
        let mut motions = Vec::new();
        let mut total = 0;
        for _ in 0..count {
            let tag = r.tag()?;
            ensure!(
                tag == "abmotion10" || tag == "abmotion11" || tag == "abmotion12",
                "unsupported ABMP motion {tag}"
            );
            if tag != "abmotion10" {
                ensure!(r.int()? == 1, "ABMP motion revision");
            }
            let name = r.text_with_wide(tag != "abmotion10")?;
            let mut duration_ms = None;
            if tag != "abmotion10" {
                r.int()?;
                duration_ms = Some(u64::from(r.int()?));
            }
            if tag == "abmotion12" {
                r.int()?;
            }
            let n = r.byte()?;
            let mut layers = Vec::new();
            for _ in 0..n {
                let tag = r.tag()?;
                let layer_wide = matches!(
                    tag.as_str(),
                    "ablayer22" | "ablayer23" | "ablayer24" | "ablayer25"
                );
                let name = r.text_with_wide(layer_wide)?;
                // The oldest layer records have no enabled flag: the two
                // bytes after the name are the key count and channel. Their
                // key records are shorter prefixes of the 162-byte compact
                // record (56/57/92 bytes).
                let (enabled, count, channel, stride) = if matches!(
                    tag.as_str(),
                    "ablayer10" | "ablayer12" | "ablayer13" | "ablayer14"
                ) {
                    let count = r.byte()? as usize;
                    let channel = r.byte()?;
                    let stride = match tag.as_str() {
                        "ablayer10" => 56,
                        "ablayer12" | "ablayer13" => 57,
                        "ablayer14" => 92,
                        _ => unreachable!(),
                    };
                    (true, count, channel, stride)
                } else {
                    let enabled = r.byte()? != 0;
                    let count = if matches!(
                        tag.as_str(),
                        "ablayer15"
                            | "ablayer16"
                            | "ablayer17"
                            | "ablayer18"
                            | "ablayer20"
                            | "ablayer21"
                            | "ablayer22"
                            | "ablayer23"
                            | "ablayer24"
                    ) {
                        r.byte()? as usize
                    } else {
                        r.int()? as usize
                    };
                    let channel = r.byte()?;
                    let stride = match tag.as_str() {
                        "ablayer15" => 92,
                        "ablayer16" => 145,
                        "ablayer17" | "ablayer18" => 162,
                        "ablayer20" | "ablayer21" | "ablayer22" | "ablayer23" | "ablayer24" => 440,
                        "ablayer25" => r.int()? as usize,
                        _ => bail!("unsupported ABMP layer layout {tag}"),
                    };
                    (enabled, count, channel, stride)
                };
                ensure!(
                    matches!(stride, 56 | 57 | 92 | 162 | 440 | 460)
                        || matches!(
                            (tag.as_str(), stride),
                            ("ablayer15", 92) | ("ablayer16", 145)
                        ),
                    "ABMP key stride {stride}"
                );
                ensure!(count <= 65536 && channel <= 3, "ABMP key/channel bounds");
                total += count;
                ensure!(total <= 65536, "ABMP animation key budget");
                let mut frames = Vec::with_capacity(count);
                for _ in 0..count {
                    let raw = r.take(stride)?;
                    let mut values = match tag.as_str() {
                        // Oldest records are the leading bytes of the compact
                        // 162-byte record; the untouched tail keeps its zero
                        // defaults so compact_key can promote them.
                        "ablayer10" | "ablayer12" | "ablayer13" => {
                            let mut packed = [0_u8; 162];
                            packed[..stride].copy_from_slice(raw);
                            compact_key(&packed)?
                        }
                        "ablayer14" | "ablayer15" | "ablayer16" | "ablayer17" => {
                            let legacy_tag = if tag == "ablayer14" {
                                "ablayer15"
                            } else {
                                tag.as_str()
                            };
                            legacy::upgrade(legacy_tag, raw)?
                        }
                        _ if stride == 162 => compact_key(raw)?,
                        _ => {
                            let mut values = [0; 115];
                            for (i, word) in raw.chunks_exact(4).enumerate() {
                                values[i] = i32::from_le_bytes(word.try_into()?);
                            }
                            values
                        }
                    };
                    if stride < 460
                        && !matches!(
                            tag.as_str(),
                            "ablayer15" | "ablayer16" | "ablayer17" | "ablayer24"
                        )
                    {
                        // Native 5B43E0 / 5B441C upgrades. V20 predates the
                        // flags field; V23 has already remapped it.
                        if tag == "ablayer20" {
                            values[94] = 6;
                            values[95] = 62;
                            values[96] = 3;
                        }
                        if tag != "ablayer23" && matches!(values[1] as u8, 3 | 4 | 7 | 13 | 18 | 19)
                        {
                            values[97] = values[10];
                            values[10] = 0;
                        }
                        if tag != "ablayer23" {
                            let old = values[94];
                            values[94] = if old & 1 != 0 { 3 } else { 0 }
                                | if old & 2 != 0 { 4 } else { 0 }
                                | if old & 4 != 0 { 8 } else { 0 };
                        }
                        if matches!(values[1] as u8, 20 | 21) {
                            values[103] = 50;
                        }
                    }
                    ensure!(values[0] >= 0, "ABMP negative key time");
                    ensure!(
                        frames.last().is_none_or(|p: &[i32; 115]| p[0] <= values[0]),
                        "ABMP unsorted key times"
                    );
                    frames.push(values);
                }
                if stride < 460 {
                    let finish_tag = if tag == "ablayer14" {
                        "ablayer15"
                    } else {
                        tag.as_str()
                    };
                    legacy::finish(finish_tag, channel, &mut frames);
                }
                layers.push(Track {
                    name,
                    enabled,
                    channel,
                    frames,
                });
            }
            let duration_ms = duration_ms.or(header_duration).unwrap_or_else(|| {
                layers
                    .iter()
                    .filter_map(|t| t.frames.last())
                    .map(|k| k[0] as u64)
                    .max()
                    .unwrap_or(0)
            });
            ensure!(duration_ms <= 86_400_000, "QLIE motion duration limit");
            motions.push(Motion {
                name,
                layers,
                duration_ms,
            });
        }
        ensure!(r.at == bytes.len(), "ABMP animation trailing data");
        Ok(Self {
            size,
            depth,
            motions,
            capture_both,
            external,
            external_scale,
            external_aliases,
            memo: metadata,
        })
    }
}
pub(super) fn easing(mode: i32) -> Result<crysirror_scene::layer::Easing> {
    easing_with_strength(mode, 100)
}
/// Native 5CFB7C dispatch; strength is scaled by 0.01 before the curve.
/// Names in old script constant tables differ between player versions, so
/// dispatch follows the serialized numeric mode rather than those names.
pub(super) fn easing_with_strength(
    mode: i32,
    strength: i32,
) -> Result<crysirror_scene::layer::Easing> {
    use crysirror_image::progress_curve::{ProgressDirection as D, ProgressShape as S};
    use crysirror_scene::layer::Easing as E;
    let strength = f64::from(strength) * 0.01;
    let exponent = 1. + 1.4 * strength;
    let odd = ((strength * 100. + 0.5).trunc() as i64 | 1).max(2);
    let shape = match mode {
        0 => S::Steps { segments: 1 },
        1 => return Ok(E::Linear),
        2 => S::BSpline { strength },
        6 => bail!("QLIE noisy interpolation requires a retained procedural motion producer"),
        3 => S::Power {
            exponent,
            direction: D::Out,
        },
        4 => S::Power {
            exponent,
            direction: D::In,
        },
        7 => S::Power {
            exponent,
            direction: D::OutIn,
        },
        8 => S::Power {
            exponent,
            direction: D::InOut,
        },
        12 => S::Square {
            segments: ((strength * 100. + 0.5).trunc() as i64 & 0x0ffffffe)
                .max(2)
                .try_into()?,
        },
        13 => S::Triangle {
            segments: odd.try_into()?,
        },
        14 => S::Cosine {
            radians: 3.14159265 * odd as f64,
        },
        15..=20 => S::DampedCosine {
            exponent,
            radians: 3.14159265 * if matches!(mode, 17 | 18) { 1. } else { 4. },
            absolute: matches!(mode, 19 | 20),
            reverse: matches!(mode, 16 | 18 | 20),
        },
        21 => S::Steps {
            segments: ((strength * 100.).floor() as i64)
                .max(1)
                .checked_add(1)
                .context("QLIE step curve count")?
                .try_into()?,
        },
        // Script5CFB7C has no handlers for2-neighbour-free5/9/10/11;
        //its explicit native fallback immediately selects the destination.
        _ => S::End,
    };
    shape.validate()?;
    Ok(E::Progress { shape })
}
/// Native loop values below -1 preserve the previous loop policy. All other
/// negatives mean an unbounded restart, positives count additional passes.
pub(super) fn repeat(object: &Object, lane: &str, requested: i32) -> i32 {
    if requested >= -1 {
        requested
    } else {
        object
            .properties
            .get(lane)
            .and_then(|v| v.first())
            .and_then(|v| v.integer().ok())
            .unwrap_or(0)
    }
}
#[derive(Clone)]
pub(super) struct Sample {
    pub kind: u8,
    pub image: i32,
    pub nested_motion: usize,
    pub model_object: i32,
    pub model_morph_object: i32,
    pub model_morph_weight: f32,
    pub native_blend: u8,
    pub native_sampling: u8,
    pub absolute_dimensions: bool,
    pub snap_anchor: bool,
    pub native_depth: u8,
    pub mask: i32,
    pub mask_progress: f32,
    pub mask_power: f32,
    pub primary_rect: [f32; 4],
    pub secondary_rect: [f32; 4],
    pub particle_legacy: [f32; 8],
    pub particle_extra: [f32; 8],
    pub seek_end: u64,
    pub z: f32,
    pub scale_z: f32,
    pub anchor_z: f32,
    pub rotation_xy: [f32; 2],
    pub add: [f32; 3],
    pub seek: u64,
    pub position: [f32; 2],
    pub scale: [f32; 2],
    pub anchor: [f32; 2],
    pub tint: [f32; 4],
    pub rotation: f32,
    pub order: f32,
    pub blend: crysirror_scene::layer::Blend,
}
/// Native value banks (59D50C). Decode references before interpolation;
/// treating their tag as a coordinate produces a 268-million-pixel rectangle.
pub(super) struct Values {
    pub external: [f32; 32],
    pub elapsed: u64,
    pub size: [u32; 2],
    pub canvas: [u32; 2],
}
impl Values {
    pub(super) fn number(&self, n: i32, time: u64, key: u64, next: u64) -> Result<f32> {
        if !(0x1000_0000..=0x1000_021f).contains(&n) {
            return Ok((n as f32).clamp(-16777215., 16777215.));
        }
        Ok(match n {
            0x1000_0000..=0x1000_001f => self.external[(n - 0x1000_0000) as usize],
            // Native reset (59DDBC) uses unit scale AND unit offset in
            // this internal bank. The external bank starts at scale1/offset0.
            0x1000_0100..=0x1000_011f => {
                let value = match (n - 0x1000_0100) as usize {
                    0 | 1 => self.elapsed.min(0xffffff) as f32,
                    2 => time.min(0xffffff) as f32,
                    3 => time.saturating_sub(key).min(0xffffff) as f32,
                    4 => {
                        if next > key {
                            (time.saturating_sub(key) as f32 / (next - key) as f32).clamp(0., 1.)
                                * 255.
                        } else {
                            0.
                        }
                    }
                    7 => self.size[0] as f32,
                    8 => self.size[1] as f32,
                    9 => self.canvas[0] as f32,
                    10 => self.canvas[1] as f32,
                    11 => self.size[0] as f32 * 0.5,
                    12 => self.size[1] as f32 * 0.5,
                    13 => self.canvas[0] as f32 * 0.5,
                    14 => self.canvas[1] as f32 * 0.5,
                    _ => 0.,
                };
                value + 1.
            }
            0x1000_0200..=0x1000_021f => {
                bail!("QLIE animation generator value bank is not installed: {n:#x}")
            }
            // Native 59D50C / 59EC34 initialize the result to `n` and only
            // substitute the three bank ranges above; any other integer
            // `>= 0x10000000` falls through directly to the +-0xFFFFFF clamp
            // without erroring.
            n => n as f32,
        }
        .clamp(-16777215., 16777215.))
    }
}
pub(super) fn sample(
    track: &Track,
    time: u64,
    values: &Values,
    random: &mut animation_clock::RandomTable,
) -> Result<Option<Sample>> {
    use crysirror_scene::animation::ScalarTween;
    let index = track.frames.partition_point(|f| f[0] as u64 <= time);
    if index == 0 {
        return Ok(None);
    }
    let a = &track.frames[index - 1];
    let b = track.frames.get(index).unwrap_or(a);
    let number = |n: i32| values.number(n, time, a[0] as u64, b[0] as u64);
    let random = std::cell::RefCell::new(random);
    let interpolate = |points: [f32; 4], mode: i32, strength: i32| -> Result<f32> {
        use crysirror_image::progress_curve::{
            sample_four_point, sample_scalar_jitter, FourPointCurve as F, ProgressDirection,
            ProgressShape,
        };
        if mode == 0
            || mode == 11
            || !(0..=21).contains(&mode)
            || a[0] == b[0]
            || points.windows(2).all(|pair| pair[0] == pair[1])
        {
            //5AA568 suppresses interpolation (including RNG consumption)
            //when all four scalar controls are identical.
            return Ok(points[1]);
        }
        let raw = (time.saturating_sub(a[0] as u64) as f64 / (b[0] - a[0]) as f64).clamp(0., 1.);
        let strength = f64::from(strength) * 0.01;
        if let Some(curve) = match mode {
            2 => Some(F::BSpline),
            5 => Some(F::Hermite),
            9 => Some(F::TangentBezier),
            10 => Some(F::AlternatingBezier {
                odd: (index - 1) & 1 != 0,
            }),
            _ => None,
        } {
            return Ok(sample_four_point(curve, points.map(f64::from), raw, strength)? as f32);
        }
        if mode == 6 {
            let noise = random.borrow_mut().sample(0xffffff) as f64 / 16777215.;
            return Ok(sample_scalar_jitter(
                ProgressShape::Power {
                    exponent: 1. + 1.4 * strength,
                    direction: ProgressDirection::Out,
                },
                f64::from(points[1]),
                f64::from(points[2]),
                raw,
                20. * strength,
                noise,
            )? as f32);
        }
        Ok(ScalarTween::new(
            points[1],
            points[2],
            a[0] as u64,
            (b[0] - a[0]) as u64,
            easing_with_strength(mode, (strength * 100.).round() as i32)?,
        )?
        .sample(time))
    };
    let scalar = |field: usize, mode: usize| -> Result<f32> {
        let m = a[mode];
        if m == 0 || m == 11 || !(0..=21).contains(&m) || a[0] == b[0] {
            return number(a[field]);
        }
        let previous = track.frames.get(index.saturating_sub(2)).unwrap_or(a);
        let following = track.frames.get(index + 1).unwrap_or(b);
        let p1 = number(a[field])?;
        let p2 = number(b[field])?;
        let p0 = number(previous[field])?;
        let p3 = number(following[field])?;
        if p0 == p1 && p1 == p2 && p2 == p3 {
            return Ok(p1);
        }
        interpolate([p0, p1, p2, p3], m, number(a[mode + 1])?.round() as i32)
    };
    let rgb = |color: i32| {
        [
            ((color >> 16) & 255) as f32,
            ((color >> 8) & 255) as f32,
            (color & 255) as f32,
        ]
    };
    let sample_rgb = |field: usize| -> Result<[f32; 3]> {
        let mut color = rgb(number(a[field])?.round() as i32);
        if a[45] != 0 && a[0] != b[0] {
            let previous = track.frames.get(index.saturating_sub(2)).unwrap_or(a);
            let following = track.frames.get(index + 1).unwrap_or(b);
            let prev_rgb = rgb(number(previous[field])?.round() as i32);
            let next_rgb = rgb(number(b[field])?.round() as i32);
            let foll_rgb = rgb(number(following[field])?.round() as i32);
            let strength = number(a[46])?.round() as i32;
            for (i, v) in color.iter_mut().enumerate() {
                *v = interpolate([prev_rgb[i], *v, next_rgb[i], foll_rgb[i]], a[45], strength)?;
            }
        }
        Ok(color)
    };
    let color = sample_rgb(48)?;
    let alpha = scalar(49, 45)?;
    let blend = blend(a[2]as u8);
    let tint = [color[0], color[1], color[2], alpha];
    let source_rect = [
        scalar(20, 18)?,
        scalar(21, 18)?,
        scalar(22, 18)?,
        scalar(23, 18)?,
        scalar(24, 18)?,
        scalar(25, 18)?,
        scalar(26, 18)?,
        scalar(27, 18)?,
    ];
    let selected_value=scalar(97,7)?;
    //5AC9B4 uses TRUNC then subtracts1 for every negative value.
    let selected=f64::from(selected_value.trunc())-if selected_value<0.{1.}else{0.};
    ensure!(selected.is_finite()&&selected>=i32::MIN as f64&&selected<=i32::MAX as f64,"QLIE object selector overflow");
    let selected_object=selected as i32;
    let sample_selector = |field: usize| -> Result<i32> {
        // Native 0x4ef70c / 0x4f090c clamps resolved bank lookups and
        // interpolated selector values to 0..=199 while preserving sentinel 255.
        let clamp_selector = |v: i32| {
            let v = v.max(0);
            if v > 199 && v != 255 { 199 } else { v }
        };
        let resolve_point = |raw: i32| -> Result<f32> {
            let v = number(raw)?;
            if raw >= 0x1000_0000 {
                Ok(clamp_selector(v.round() as i32) as f32)
            } else {
                Ok(v)
            }
        };
        let m = a[7];
        if m == 0 || m == 11 || !(0..=21).contains(&m) || a[0] == b[0] {
            return Ok(resolve_point(a[field])?.round() as i32);
        }
        let previous = track.frames.get(index.saturating_sub(2)).unwrap_or(a);
        let following = track.frames.get(index + 1).unwrap_or(b);
        let p0 = resolve_point(previous[field])?;
        let p1 = resolve_point(a[field])?;
        let p2 = resolve_point(b[field])?;
        let p3 = resolve_point(following[field])?;
        // Preserve uninterpolated constant selectors (e.g. V25 mask == -1 while
        // `image` animates under mode a[7]). Only active interpolation applies
        // 0x4f090c's _TRUNC + overshoot clamp.
        let constant =
            (p0 == p1 && p1 == p2 && p2 == p3) || (!matches!(m, 2 | 5 | 6 | 9 | 10) && p1 == p2);
        if constant {
            return Ok(p1.round() as i32);
        }
        // Native 0x4f1e20 -> 0x4f090c interpolates image (+0x06) and mask
        // (+0x07) indices with mode a[7] / strength a[8], truncates via
        // _TRUNC, clamps < 0 to 0, and clamps > 199 (except sentinel 255)
        // to 199.
        let value = interpolate([p0, p1, p2, p3], m, number(a[8])?.round() as i32)?;
        ensure!(value.is_finite(), "QLIE image selector non-finite");
        Ok(clamp_selector(value.trunc() as i32))
    };
    let mut sample = Sample {
        kind: a[1] as u8,
        image: sample_selector(9)?,
        nested_motion: usize::try_from(selected_object).unwrap_or(usize::MAX),
        model_object: selected_object,
        model_morph_object: number(b[97])?.floor().clamp(0.,255.)as i32,
        model_morph_weight: if b[0]>a[0] {((time.saturating_sub(a[0]as u64)as f32)/(b[0]-a[0])as f32).clamp(0.,1.)}else{0.},
        native_blend: a[2] as u8,
        native_sampling: a[3] as u8,
        absolute_dimensions: a[102]as u8==1,
        snap_anchor: a[30]as u8==1,
        native_depth: a[4]as u8,
        mask: sample_selector(10)?,
        mask_progress: scalar(50, 45)?,
        mask_power: number(a[51])?,
        particle_legacy: source_rect,
        particle_extra: [
            scalar(107, 104)?,
            scalar(108, 104)?,
            scalar(109, 104)?,
            scalar(110, 104)?,
            scalar(111, 104)?,
            scalar(112, 104)?,
            scalar(113, 104)?,
            scalar(114, 104)?,
        ],
        seek_end: scalar(14, 11)?.max(0.) as u64,
        z: scalar(35, 31)?,
        scale_z: scalar(38, 31)?,
        anchor_z: number(a[103])?,
        rotation_xy: [scalar(39, 31)?, scalar(40, 31)?],
        primary_rect: source_rect[..4].try_into().unwrap(),
        secondary_rect: source_rect[4..].try_into().unwrap(),
        add: sample_rgb(47)?.map(|v| v / 255.),
        seek: scalar(13, 11)?.max(0.) as u64,
        position: [scalar(33, 31)?, scalar(34, 31)?],
        scale: [scalar(36, 31)?, scalar(37, 31)?],
        anchor: [number(a[28])?, number(a[29])?],
        tint,
        rotation: scalar(41, 31)?,
        order: number(a[42])?,
        blend,
    };
    // Native 0x4f3ab0 -> 0x4f2e50 evaluates up to four per-key modifier slots
    // (v[57..89]) after sampling base fields and applies each delta to the
    // selected output property.
    let key_elapsed = time.saturating_sub(a[0] as u64);
    for slot in 0..4 {
        let base = 57 + 8 * slot;
        let fn_kind = a[base];
        let target = a[base + 1];
        if fn_kind == 0 || target == 0 {
            continue;
        }
        let p = [
            scalar(base + 4, base + 2)?,
            scalar(base + 5, base + 2)?,
            scalar(base + 6, base + 2)?,
            scalar(base + 7, base + 2)?,
        ];
        let symmetric = a[base + 7] == 1;
        let range = || -> (f32, f32) {
            if symmetric {
                let bound = p[0].abs().max(p[1].abs());
                (-bound, bound)
            } else {
                (p[0], p[1])
            }
        };
        // Native 0x4f2870 / 0x4f2a20 / 0x4f2b30 embed literal 3.14159265.
        #[allow(clippy::approx_constant)]
        const NATIVE_PI: f64 = 3.14159265;
        let delta = match fn_kind {
            // 0x4f2710: per-frame uniform random in [p0, p1]
            1 => {
                let noise = random.borrow_mut().sample(0xffffff) as f64 / 16_777_215.0;
                (f64::from(p[0]) + f64::from(p[1] - p[0]) * noise) as f32
            }
            // 0x4f2830: sin(p0 deg) * p1
            2 => ((f64::from(p[0]) * (NATIVE_PI / 180.0)).sin() * f64::from(p[1])) as f32,
            // 0x4f287c: cos(p0 deg) * p1
            3 => ((f64::from(p[0]) * (NATIVE_PI / 180.0)).cos() * f64::from(p[1])) as f32,
            // 0x4f28c8: direct value p0
            4 => p[0],
            // 0x4f2738: stepped deterministic random held for period p2 ms
            5 => {
                let (lo, hi) = range();
                let period = (p[2].round() as i64).max(1);
                let step_idx = (key_elapsed as i64) / period;
                let idx = (step_idx.wrapping_add((slot as i64) * 7) & 0x3ff) as usize;
                let noise = (random.borrow().words()[idx] & 0xffffff) as f64 / 16_777_215.0;
                (f64::from(lo) + f64::from(hi - lo) * noise) as f32
            }
            // 0x4f28d8: quantize p0 to integer multiples of trunc(p1)
            6 => {
                let step = p[1].trunc() as i64;
                if step == 0 {
                    0.0
                } else {
                    let q = (f64::from(p[0]) / step as f64).trunc() as i64;
                    q.saturating_mul(step) as f32
                }
            }
            // 0x4f291c / 0x4f2a2c / 0x4f2b3c / 0x4f2c38: periodic waveforms over p2 ms
            7..=10 => {
                let (lo, hi) = range();
                let period = p[2].round() as i64;
                let phase = if period > 1 {
                    ((key_elapsed as i64) % period) as f64 / period as f64
                } else if period == 1 {
                    1.0
                } else {
                    0.0
                };
                match fn_kind {
                    7 => {
                        let mid = (f64::from(hi) + f64::from(lo)) * 0.5;
                        let half = (f64::from(hi) - f64::from(lo)) * 0.5;
                        (mid + (phase * 2.0 * NATIVE_PI).sin() * half) as f32
                    }
                    8 => {
                        let mid = (f64::from(hi) + f64::from(lo)) * 0.5;
                        let half = (f64::from(hi) - f64::from(lo)) * 0.5;
                        (mid + (phase * 2.0 * NATIVE_PI).cos() * half) as f32
                    }
                    9 => {
                        let mut u = phase * 2.0;
                        if u > 1.0 {
                            u = 2.0 - u;
                        }
                        (f64::from(lo) * (1.0 - u) + f64::from(hi) * u) as f32
                    }
                    _ => {
                        if phase < 0.5 {
                            lo
                        } else {
                            hi
                        }
                    }
                }
            }
            // 0x4f2d0c: external value bank lookup (native bounds index to 0..=15)
            11 => {
                let ext_idx = p[0].round() as i32;
                if (0..=15).contains(&ext_idx) {
                    values.external[ext_idx as usize]
                } else {
                    0.0
                }
            }
            _ => 0.0,
        };
        if delta.is_finite() {
            apply_key_modifier(&mut sample, target, delta);
        }
    }
    Ok(Some(sample))
}

/// Native 0x4f3081 target dispatch (jump table 0x4f3095, targets 1..=34).
fn apply_key_modifier(sample: &mut Sample, target: i32, delta: f32) {
    match target {
        1 => sample.image = sample.image.saturating_add(delta.round() as i32).clamp(0, 255),
        2 => {
            if matches!(sample.kind, 3 | 4 | 7 | 13 | 18 | 19) {
                let next = sample
                    .model_object
                    .saturating_add(delta.round() as i32)
                    .clamp(0, 255);
                sample.model_object = next;
                sample.nested_motion = next as usize;
            } else {
                sample.mask = sample.mask.saturating_add(delta.round() as i32).clamp(0, 255);
            }
        }
        3 => sample.seek = (sample.seek as i64).saturating_add(delta.round() as i64).max(0) as u64,
        4 => {
            sample.seek_end = (sample.seek_end as i64)
                .saturating_add(delta.round() as i64)
                .max(0) as u64
        }
        5..=8 => {
            let idx = (target - 5) as usize;
            sample.primary_rect[idx] += delta;
            sample.particle_legacy[idx] += delta;
        }
        9..=12 => {
            let idx = (target - 9) as usize;
            sample.secondary_rect[idx] += delta;
            sample.particle_legacy[idx + 4] += delta;
        }
        13 => sample.position[0] += delta,
        14 => sample.position[1] += delta,
        15 => sample.scale[0] += delta,
        16 => sample.scale[1] += delta,
        17 => sample.rotation += delta,
        18 => sample.rotation_xy[0] += delta,
        19 => sample.rotation_xy[1] += delta,
        20 | 26 => sample.z += delta,
        21 => sample.order += delta,
        22 => {
            let add = delta.round() as i32;
            for c in &mut sample.tint[..3] {
                *c = (c.trunc() as i32).saturating_add(add).clamp(0, 255) as f32;
            }
        }
        23 => {
            let add = delta.round() as i32;
            for c in &mut sample.add {
                let byte = ((*c * 255.).round() as i32).saturating_add(add).clamp(0, 255);
                *c = byte as f32 / 255.;
            }
        }
        24 => {
            sample.tint[3] = (sample.tint[3].trunc() as i32)
                .saturating_add(delta.round() as i32)
                .clamp(0, 255) as f32;
        }
        25 => {
            sample.mask_progress = (sample.mask_progress.trunc() as i32)
                .saturating_add(delta.round() as i32)
                .clamp(0, 255) as f32;
        }
        27 => sample.scale_z += delta,
        28 => sample.scale[0] *= delta * 0.01,
        29 => sample.scale[1] *= delta * 0.01,
        30 => sample.scale_z *= delta * 0.01,
        33 => sample.anchor[0] += delta,
        34 => sample.anchor[1] += delta,
        _ => {}
    }
}
///59D470 ->55E8EC ->538138. All ordinary native blend selectors
///produce odd raster IDs>=3: source alpha is retained and output alpha is
///overwritten with255 (5430A0's two packed OR masks). Unknown byte selectors
///take the original explicit Normal fallback after masking their high bit.
pub(super) fn blend(native:u8)->crysirror_scene::layer::Blend {
    use crysirror_image::rgb_lut::ConstantByteBlend as B;
    let mode=match native&0x7f {
        2=>B::Screen,3=>B::Multiply,4=>B::Difference,5=>B::Lighten,6=>B::Darken,
        7=>B::Add,8=>B::Subtract,9=>B::LinearBurn,10=>B::Exclusion,
        11=>B::Overlay,12=>B::HardLight,13=>B::LinearLight,14=>B::PinLight,
        _=>B::Normal,
    };
    crysirror_scene::layer::Blend::StoredByte{mode,force_source_opaque:false,force_output_opaque:true}
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(out: &mut Vec<u8>, value: &str) {
        let units = value.encode_utf16().collect::<Vec<_>>();
        out.extend((units.len() as u16).to_le_bytes());
        for unit in units {
            out.extend(unit.to_le_bytes());
        }
    }

    #[test]
    fn external_value_metadata_defaults_and_scales() {
        let mut bytes = Vec::new();
        text(&mut bytes, "dump");
        bytes.extend(1280u32.to_le_bytes());
        bytes.extend(720u32.to_le_bytes());
        bytes.extend(0u32.to_le_bytes());
        bytes.extend(2u32.to_le_bytes());
        text(
            &mut bytes,
            "*value[0]=6400,0,0.1\r\n*value[1]=3100,0,0.1\r\n*value[2]=1\r\n\
             *value[3]=$FFFFFF\r\n*value[8]=$FFFFFF\r\n*value[9]=-1.5,0,$10\r\n",
        );
        bytes.push(0);
        let animation = Animation::parse(&bytes, true, "abdata12").expect("metadata");
        assert_eq!(animation.external[0], 6400.);
        assert_eq!(animation.external_scale[0], 0.1);
        assert_eq!(animation.external[1], 3100.);
        assert_eq!(animation.external[2], 1.);
        assert_eq!(animation.external_scale[2], 1.);
        // Native metadata accepts Delphi hexadecimal integer literals.
        assert_eq!(animation.external[3], 16_777_215.);
        assert_eq!(animation.external_scale[3], 1.);
        assert_eq!(animation.external[8], 16_777_215.);
        assert_eq!(animation.external_scale[8], 1.);
        assert_eq!(animation.external[9], -1.5);
        assert_eq!(animation.external_scale[9], 16.);
        assert!(animation.motions.is_empty());
    }

    #[test]
    fn metadata_rep_aliases_and_fallback_resolve_external_values() {
        let mut bytes = Vec::new();
        text(&mut bytes, "dump");
        bytes.extend(640u32.to_le_bytes());
        bytes.extend(480u32.to_le_bytes());
        bytes.extend(0u32.to_le_bytes());
        bytes.extend(2u32.to_le_bytes());
        text(
            &mut bytes,
            "*rep[0]=def,0\r\n*rep[1]=alpha,2\r\n*rep[2]=hexval,$10\r\n*value[0]=alpha,0,0.5\r\n*value[1]=unknown\r\n",
        );
        bytes.push(0);
        let anim = Animation::parse(&bytes, true, "abdata12").expect("rep metadata");
        assert_eq!(anim.external[0], 2.);
        assert_eq!(anim.external_scale[0], 0.5);
        assert_eq!(anim.external[1], 0.);
        assert_eq!(resolve_external("DEF", &anim.external_aliases, &[], 9.), 0.);
        assert_eq!(resolve_external("alpha", &anim.external_aliases, &[], 0.), 2.);
        assert_eq!(resolve_external("hexval", &[], &anim.external_aliases, 0.), 16.);
        assert_eq!(resolve_external("", &anim.external_aliases, &[], 0.), 0.);
        assert_eq!(resolve_external("unmapped", &anim.external_aliases, &[], 0.), 0.);
        assert_eq!(resolve_external("NaN", &anim.external_aliases, &[], 0.), 0.);
        assert_eq!(resolve_external("inf", &anim.external_aliases, &[], 0.), 0.);
        assert_eq!(resolve_external("-$20", &anim.external_aliases, &[], 0.), -32.);
    }

    /// `abdata12` stores width, height, total_time and loop_begin directly
    /// before the memo string, regardless of whether loop_begin equals 1.
    #[test]
    fn abdata12_header_starts_with_viewport_size() {
        for (width, loop_begin) in [(0u32, 0u32), (30, 0), (34, 1), (250, 0), (800, 1)] {
            let mut bytes = Vec::new();
            text(&mut bytes, "dump");
            bytes.extend(width.to_le_bytes());
            bytes.extend(600u32.to_le_bytes());
            bytes.extend(0u32.to_le_bytes());
            bytes.extend(loop_begin.to_le_bytes());
            text(&mut bytes, "");
            bytes.push(0);
            let animation = Animation::parse(&bytes, true, "abdata12")
                .unwrap_or_else(|error| panic!("width {width}: {error:#}"));
            assert_eq!(animation.size, [width, 600]);
            assert_eq!(animation.depth, 0);
            assert!(animation.motions.is_empty());
        }
    }

    /// `abdata10` has only viewport width/height before the motion count;
    /// `abdata11` adds total_time and a memo string before the motion count.
    #[test]
    fn older_abdata_headers_match_native_layout() {
        let mut bytes = Vec::new();
        text(&mut bytes, "dump");
        bytes.extend(800u32.to_le_bytes());
        bytes.extend(600u32.to_le_bytes());
        bytes.push(0);
        let animation = Animation::parse(&bytes, true, "abdata10").expect("abdata10");
        assert_eq!(animation.size, [800, 600]);
        assert_eq!(animation.depth, 0);
        assert!(animation.motions.is_empty());

        let mut bytes = Vec::new();
        text(&mut bytes, "dump");
        bytes.extend(800u32.to_le_bytes());
        bytes.extend(600u32.to_le_bytes());
        bytes.extend(500u32.to_le_bytes());
        text(&mut bytes, "*value[0]=3\r\n");
        bytes.push(0);
        let animation = Animation::parse(&bytes, true, "abdata11").expect("abdata11");
        assert_eq!(animation.size, [800, 600]);
        assert_eq!(animation.depth, 0);
        assert_eq!(animation.external[0], 3.);
        assert!(animation.motions.is_empty());
    }

    /// `abdata13`/`abdata14`/`abdata15` all start with a version word before
    /// width/height, but their trailing header fields differ:
    /// - `abdata13`: total_time, loop_begin, [if version >= 1: cycle_time], memo
    /// - `abdata14`: loop_begin, total_time, cycle_time (always 3), memo
    /// - `abdata15`: [if version >= 2: depth], memo (no depth or extra ints for v1)
    #[test]
    fn versioned_abdata_headers_match_native_layout() {
        let mut bytes = Vec::new();
        text(&mut bytes, "dump");
        bytes.extend(0u32.to_le_bytes());
        bytes.extend(800u32.to_le_bytes());
        bytes.extend(600u32.to_le_bytes());
        bytes.extend(2000u32.to_le_bytes());
        bytes.extend(0u32.to_le_bytes());
        text(&mut bytes, "");
        bytes.push(0);
        let animation = Animation::parse(&bytes, true, "abdata13").expect("abdata13 v0");
        assert_eq!(animation.size, [800, 600]);
        assert_eq!(animation.depth, 0);
        assert!(animation.motions.is_empty());

        let mut bytes = Vec::new();
        text(&mut bytes, "dump");
        bytes.extend(1u32.to_le_bytes());
        bytes.extend(1280u32.to_le_bytes());
        bytes.extend(720u32.to_le_bytes());
        bytes.extend(3000u32.to_le_bytes());
        bytes.extend(0u32.to_le_bytes());
        bytes.extend(1u32.to_le_bytes());
        text(&mut bytes, "");
        bytes.push(0);
        let animation = Animation::parse(&bytes, true, "abdata13").expect("abdata13 v1");
        assert_eq!(animation.size, [1280, 720]);
        assert_eq!(animation.depth, 0);
        assert!(animation.motions.is_empty());

        let mut bytes = Vec::new();
        text(&mut bytes, "dump");
        bytes.extend(0u32.to_le_bytes());
        bytes.extend(800u32.to_le_bytes());
        bytes.extend(600u32.to_le_bytes());
        bytes.extend(0u32.to_le_bytes());
        bytes.extend(1500u32.to_le_bytes());
        bytes.extend(1u32.to_le_bytes());
        text(&mut bytes, "");
        bytes.push(0);
        let animation = Animation::parse(&bytes, true, "abdata14").expect("abdata14 v0");
        assert_eq!(animation.size, [800, 600]);
        assert_eq!(animation.depth, 0);
        assert!(animation.motions.is_empty());

        // abdata15 v1 has no depth field before the memo string and motion list.
        let mut bytes = Vec::new();
        text(&mut bytes, "NoName");
        bytes.extend(1u32.to_le_bytes());
        bytes.extend(1280u32.to_le_bytes());
        bytes.extend(720u32.to_le_bytes());
        text(&mut bytes, "*value[0]=1\r\n");
        bytes.push(1);
        let mut mtag = [0u8; 16];
        mtag[..10].copy_from_slice(b"abmotion12");
        bytes.extend(mtag);
        bytes.extend(1u32.to_le_bytes());
        text(&mut bytes, "NoName");
        bytes.extend(0u32.to_le_bytes());
        bytes.extend(5000u32.to_le_bytes());
        bytes.extend(1u32.to_le_bytes());
        bytes.push(0);
        let animation = Animation::parse(&bytes, true, "abdata15").expect("abdata15 v1");
        assert_eq!(animation.size, [1280, 720]);
        assert_eq!(animation.depth, 0);
        assert_eq!(animation.external[0], 1.);
        assert_eq!(animation.motions.len(), 1);
        assert_eq!(animation.motions[0].name, "NoName");
        assert_eq!(animation.motions[0].duration_ms, 5000);

        // abdata15 v2 adds the viewport depth word between height and memo.
        let mut bytes = Vec::new();
        text(&mut bytes, "NoName");
        bytes.extend(2u32.to_le_bytes());
        bytes.extend(1280u32.to_le_bytes());
        bytes.extend(720u32.to_le_bytes());
        bytes.extend(500u32.to_le_bytes());
        text(&mut bytes, "");
        bytes.push(0);
        let animation = Animation::parse(&bytes, true, "abdata15").expect("abdata15 v2");
        assert_eq!(animation.size, [1280, 720]);
        assert_eq!(animation.depth, 500);
        assert!(animation.motions.is_empty());
    }

    #[test]
    fn abmp_viewport_depth_accepts_large_reference_z_and_rejects_corrupt_values() {
        let build = |depth: u32| {
            let mut bytes = Vec::new();
            text(&mut bytes, "NoName");
            bytes.extend(2u32.to_le_bytes());
            bytes.extend(1000u32.to_le_bytes());
            bytes.extend(500u32.to_le_bytes());
            bytes.extend(depth.to_le_bytes());
            text(&mut bytes, "");
            bytes.push(0);
            bytes
        };
        let animation =
            Animation::parse(&build(10_000), true, "abdata15").expect("depth 10000");
        assert_eq!(animation.size, [1000, 500]);
        assert_eq!(animation.depth, 10_000);

        let err = Animation::parse(&build(u32::MAX), true, "abdata15")
            .err()
            .expect("corrupt depth rejected");
        assert!(err.to_string().contains("ABMP viewport depth"), "{err:#}");
    }

    #[test]
    fn abdata_header_duration_and_per_tag_string_encoding_match_native() {
        let ansi = |out: &mut Vec<u8>, value: &str| {
            out.extend((value.len() as u16).to_le_bytes());
            out.extend_from_slice(value.as_bytes());
        };
        let tag = |out: &mut Vec<u8>, value: &str| {
            let mut raw = [0u8; 16];
            raw[..value.len()].copy_from_slice(value.as_bytes());
            out.extend(raw);
        };

        // abdata13 supplies header total_time for abmotion10 even when keys
        // extend past it, and abmotion10/ablayer21 use ANSI strings.
        let mut bytes = Vec::new();
        ansi(&mut bytes, "NoName");
        bytes.extend(1u32.to_le_bytes());
        bytes.extend(1280u32.to_le_bytes());
        bytes.extend(720u32.to_le_bytes());
        bytes.extend(3000u32.to_le_bytes());
        bytes.extend(0u32.to_le_bytes());
        bytes.extend(1u32.to_le_bytes());
        ansi(&mut bytes, "");
        bytes.push(1);
        tag(&mut bytes, "abmotion10");
        ansi(&mut bytes, "NoName");
        bytes.push(1);
        tag(&mut bytes, "ablayer21");
        ansi(&mut bytes, "Capture");
        bytes.push(1); // enabled
        bytes.push(1); // count
        bytes.push(0); // channel
        let mut key = [0i32; 110];
        key[0] = 3500;
        for word in key {
            bytes.extend(word.to_le_bytes());
        }
        let anim = Animation::parse(&bytes, false, "abdata13").expect("abdata13 motion");
        assert_eq!(anim.motions.len(), 1);
        assert_eq!(anim.motions[0].name, "NoName");
        assert_eq!(anim.motions[0].duration_ms, 3000);
        assert_eq!(anim.motions[0].layers[0].name, "Capture");

        // abdata15 v1 with abmotion12 (UTF-16) hosting an ANSI ablayer21 alongside
        // a UTF-16 ablayer23 decodes each tag with its own native string encoding.
        let mut bytes = Vec::new();
        text(&mut bytes, "NoName");
        bytes.extend(1u32.to_le_bytes());
        bytes.extend(1280u32.to_le_bytes());
        bytes.extend(720u32.to_le_bytes());
        text(&mut bytes, "");
        bytes.push(1);
        tag(&mut bytes, "abmotion12");
        bytes.extend(1u32.to_le_bytes());
        text(&mut bytes, "*Main");
        bytes.extend(0u32.to_le_bytes());
        bytes.extend(0u32.to_le_bytes());
        bytes.extend(1u32.to_le_bytes());
        bytes.push(2);
        tag(&mut bytes, "ablayer21");
        ansi(&mut bytes, "LegacyTrack");
        bytes.extend([1u8, 0, 0]);
        tag(&mut bytes, "ablayer23");
        text(&mut bytes, "WideTrack");
        bytes.extend([1u8, 0, 0]);
        let anim = Animation::parse(&bytes, true, "abdata15").expect("abdata15 mixed layers");
        assert_eq!(anim.motions[0].name, "*Main");
        assert_eq!(anim.motions[0].layers[0].name, "LegacyTrack");
        assert_eq!(anim.motions[0].layers[1].name, "WideTrack");
    }

    #[test]
    fn unrecognized_high_value_selectors_fall_through_to_native_clamp() {
        let mut external = [0.; 32];
        external[3] = 42.5;
        let values = Values {
            external,
            elapsed: 100,
            size: [1920, 1080],
            canvas: [1920, 1080],
        };
        assert_eq!(values.number(0x10000003, 0, 0, 0).unwrap(), 42.5);
        assert_eq!(values.number(0x10000107, 0, 0, 0).unwrap(), 1921.0);
        assert_eq!(values.number(0x10000108, 0, 0, 0).unwrap(), 1081.0);
        assert!(values.number(0x10000200, 0, 0, 0).is_err());
        // Native 59D50C / 59EC34 leave unrecognized selectors >= 0x10000000 as
        // their numeric value and clamp them to +-0xFFFFFF without erroring.
        assert_eq!(values.number(0x15000107, 0, 0, 0).unwrap(), 16_777_215.0);
        assert_eq!(values.number(0x15000108, 0, 0, 0).unwrap(), 16_777_215.0);
        assert_eq!(values.number(i32::MAX, 0, 0, 0).unwrap(), 16_777_215.0);
        assert_eq!(values.number(-20_000_000, 0, 0, 0).unwrap(), -16_777_215.0);
    }

    #[test]
    fn image_and_mask_selectors_interpolate_with_mode_and_strength() {
        // Mirrors Button_Save.b / Button_Load.b *OnMouse Layer[0] (image 0 -> 1
        // with _mmSquare mode=12 strength=8 over 0..250ms, matching Layer[2]
        // alpha 0 -> 255 mode=12 strength=8) plus linear truncation on mask.
        let mut k0 = [0i32; 115];
        k0[0] = 0;
        k0[1] = 4;
        k0[7] = 12; // _mmSquare
        k0[8] = 8; // 8 half-cycles (31.25ms each)
        k0[9] = 0;
        k0[45] = 12;
        k0[46] = 8;
        k0[49] = 0;

        let mut k1 = [0i32; 115];
        k1[0] = 250;
        k1[1] = 4;
        k1[9] = 1;
        k1[49] = 255;

        let track = Track {
            name: "Base".into(),
            enabled: true,
            channel: 0,
            frames: vec![k0, k1],
        };
        let values = Values {
            external: [0.; 32],
            elapsed: 0,
            size: [1280, 720],
            canvas: [1280, 720],
        };
        let mut rng = animation_clock::RandomTable::new(1);

        // Even segments (0, 64, 128, 192ms) select dst (image=1, alpha=255);
        // odd segments (32, 96, 160, 224ms) select src (image=0, alpha=0);
        // t >= 250ms stays solid dst (image=1, alpha=255).
        for (t, expected_img, expected_alpha) in [
            (0u64, 1, 255.0),
            (32, 0, 0.0),
            (64, 1, 255.0),
            (96, 0, 0.0),
            (128, 1, 255.0),
            (160, 0, 0.0),
            (192, 1, 255.0),
            (224, 0, 0.0),
            (250, 1, 255.0),
            (500, 1, 255.0),
        ] {
            let s = sample(&track, t, &values, &mut rng).unwrap().unwrap();
            assert_eq!(s.image, expected_img, "image mismatch at t={t}");
            assert_eq!(s.tint[3], expected_alpha, "alpha mismatch at t={t}");
        }

        // Linear mode (1) truncates toward zero (0x4f090c _TRUNC), and mode 0
        // preserves raw selectors including sentinels (-1, 255).
        let mut m0 = [0i32; 115];
        m0[0] = 0;
        m0[1] = 10;
        m0[7] = 1;
        m0[8] = 100;
        m0[9] = 0;
        m0[10] = 0;
        let mut m1 = [0i32; 115];
        m1[0] = 100;
        m1[1] = 10;
        m1[7] = 0;
        m1[9] = 5;
        m1[10] = 5;
        let linear_track = Track {
            name: "Linear".into(),
            enabled: true,
            channel: 0,
            frames: vec![m0, m1],
        };
        let mid = sample(&linear_track, 50, &values, &mut rng).unwrap().unwrap();
        assert_eq!(mid.image, 2); // trunc(2.5) == 2
        assert_eq!(mid.mask, 2);

        let mut static_key = [0i32; 115];
        static_key[1] = 4;
        static_key[7] = 0;
        static_key[9] = 255;
        static_key[10] = -1;
        let static_track = Track {
            name: "Static".into(),
            enabled: true,
            channel: 0,
            frames: vec![static_key],
        };
        let st = sample(&static_track, 0, &values, &mut rng).unwrap().unwrap();
        assert_eq!(st.image, 255);
        assert_eq!(st.mask, -1);

        // Native 0x4f090c clamps interpolated overshoot > 199 (except 255) to 199.
        let mut o0 = [0i32; 115];
        o0[0] = 0;
        o0[1] = 4;
        o0[7] = 1;
        o0[8] = 100;
        o0[9] = 190;
        o0[10] = 255;
        let mut o1 = [0i32; 115];
        o1[0] = 100;
        o1[1] = 4;
        o1[9] = 230;
        o1[10] = 255;
        let over_track = Track {
            name: "Overshoot".into(),
            enabled: true,
            channel: 0,
            frames: vec![o0, o1],
        };
        let ov = sample(&over_track, 50, &values, &mut rng).unwrap().unwrap();
        assert_eq!(ov.image, 199); // trunc(210) -> clamped to 199
        assert_eq!(ov.mask, 255); // sentinel 255 preserved

        // A constant V25 mask == -1 must stay -1 even while `image` animates
        // under a[7] != 0 (including after an earlier span with a real mask).
        let mut v25_prev = [0i32; 115];
        v25_prev[0] = 0;
        v25_prev[1] = 10;
        v25_prev[7] = 1;
        v25_prev[8] = 100;
        v25_prev[9] = 0;
        v25_prev[10] = 2;
        let mut v25_a = [0i32; 115];
        v25_a[0] = 100;
        v25_a[1] = 10;
        v25_a[7] = 1;
        v25_a[8] = 100;
        v25_a[9] = 0;
        v25_a[10] = -1;
        let mut v25_b = [0i32; 115];
        v25_b[0] = 200;
        v25_b[1] = 10;
        v25_b[9] = 4;
        v25_b[10] = -1;
        let v25_track = Track {
            name: "V25MaskSentinel".into(),
            enabled: true,
            channel: 0,
            frames: vec![v25_prev, v25_a, v25_b],
        };
        let v25 = sample(&v25_track, 150, &values, &mut rng).unwrap().unwrap();
        assert_eq!(v25.image, 2);
        assert_eq!(v25.mask, -1);

        // Native 0x4ef70c clamps bank-resolved selector lookups (< 0 -> 0,
        // > 199 && != 255 -> 199, preserving 255) even when a[7] == 0.
        let mut bank_ext = [0.; 32];
        bank_ext[0] = 230.0;
        bank_ext[1] = -5.0;
        bank_ext[2] = 255.0;
        let bank_values = Values {
            external: bank_ext,
            elapsed: 0,
            size: [82, 82],
            canvas: [1280, 720],
        };
        let mut bank_key = [0i32; 115];
        bank_key[1] = 4;
        bank_key[7] = 0;
        bank_key[9] = 0x1000_0000; // ext[0] = 230 -> 199
        bank_key[10] = 0x1000_0001; // ext[1] = -5 -> 0
        let bank_track = Track {
            name: "BankClamp".into(),
            enabled: true,
            channel: 0,
            frames: vec![bank_key],
        };
        let bk = sample(&bank_track, 0, &bank_values, &mut rng)
            .unwrap()
            .unwrap();
        assert_eq!(bk.image, 199);
        assert_eq!(bk.mask, 0);
        let mut bank_sentinel = bank_key;
        bank_sentinel[9] = 0x1000_0002; // ext[2] = 255 -> preserved
        let bank_sentinel_track = Track {
            name: "BankSentinel".into(),
            enabled: true,
            channel: 0,
            frames: vec![bank_sentinel],
        };
        let bs = sample(&bank_sentinel_track, 0, &bank_values, &mut rng)
            .unwrap()
            .unwrap();
        assert_eq!(bs.image, 255);
    }

    #[test]
    fn key_modifier_slots_step_comb_sheet_and_waveforms() {
        // Mirrors c_Save / c_Load vertical comb sprite sheet:
        // primary_rect = [0, 0, 82, 82], slot 0 fn=6 (step/quantize),
        // target=6 (primary_rect.y), interp=1 (linear), p0: 0 -> 4100, p1: 82.
        let mut k0 = [0i32; 115];
        k0[0] = 0;
        k0[1] = 4;
        k0[22] = 82;
        k0[23] = 82;
        k0[36] = 100;
        k0[37] = 100;
        k0[49] = 255;
        k0[57] = 6; // step quantize
        k0[58] = 6; // target primary_rect[1] (Y)
        k0[59] = 1; // linear param interpolation
        k0[60] = 100;
        k0[61] = 0;
        k0[62] = 82;

        let mut k1 = [0i32; 115];
        k1[0] = 1000;
        k1[1] = 4;
        k1[22] = 82;
        k1[23] = 82;
        k1[36] = 100;
        k1[37] = 100;
        k1[49] = 255;
        k1[57] = 6;
        k1[58] = 0; // target 0 at end key -> clean wrap to frame 0
        k1[60] = 100;
        k1[61] = 4100;
        k1[62] = 82;

        let comb_track = Track {
            name: "Comb".into(),
            enabled: true,
            channel: 0,
            frames: vec![k0, k1],
        };
        let mut external = [0.; 32];
        external[2] = 150.0;
        let values = Values {
            external,
            elapsed: 0,
            size: [82, 82],
            canvas: [1280, 720],
        };
        let mut rng = animation_clock::RandomTable::new(7);

        for (t, expected_y) in [
            (0u64, 0.0),
            (19, 0.0),
            (20, 82.0),
            (500, 2050.0),
            (999, 4018.0),
            (1000, 0.0),
        ] {
            let s = sample(&comb_track, t, &values, &mut rng).unwrap().unwrap();
            assert_eq!(s.primary_rect, [0.0, expected_y, 82.0, 82.0], "t={t}");
        }

        // Verify periodic waveforms (fn=7 sine, fn=10 square with symmetric=1),
        // external lookup (fn=11 -> target 28 scale_x%), and zero-step safety (fn=6 p1=0).
        let mut w0 = [0i32; 115];
        w0[0] = 100;
        w0[1] = 4;
        w0[33] = 10; // pos x
        w0[34] = 20; // pos y
        w0[36] = 100; // scale x
        w0[49] = 255;
        // slot 0: fn=10 square wave symmetric [-50, +50] period 200ms -> pos x (target 13)
        w0[57] = 10;
        w0[58] = 13;
        w0[61] = 10;
        w0[62] = 50;
        w0[63] = 200;
        w0[64] = 1; // symmetric -> [-50, +50]
        // slot 1: fn=11 external[2]=150 -> scale_x mul (target 28 -> 100 * 1.5 = 150)
        w0[65] = 11;
        w0[66] = 28;
        w0[69] = 2;
        // slot 2: fn=6 with zero step -> safe 0 delta on pos y (target 14)
        w0[73] = 6;
        w0[74] = 14;
        w0[77] = 500;
        w0[78] = 0;

        let wave_track = Track {
            name: "Wave".into(),
            enabled: true,
            channel: 0,
            frames: vec![w0],
        };
        // key_elapsed = 50ms < half period (100ms) -> lo = -50 -> pos.x = 10 - 50 = -40
        let s1 = sample(&wave_track, 150, &values, &mut rng).unwrap().unwrap();
        assert_eq!(s1.position, [-40.0, 20.0]);
        assert_eq!(s1.scale[0], 150.0);
        // key_elapsed = 150ms >= half period (100ms) -> hi = +50 -> pos.x = 10 + 50 = 60
        let s2 = sample(&wave_track, 250, &values, &mut rng).unwrap().unwrap();
        assert_eq!(s2.position, [60.0, 20.0]);
        assert_eq!(s2.scale[0], 150.0);

        // Native 0x4f2d0c bounds fn=11 external lookup strictly to 0..=15.
        let mut external_hi = [0.; 32];
        external_hi[16] = 99.0;
        let values_hi = Values {
            external: external_hi,
            elapsed: 0,
            size: [82, 82],
            canvas: [1280, 720],
        };
        let mut ext_key = [0i32; 115];
        ext_key[1] = 4;
        ext_key[33] = 10;
        ext_key[57] = 11;
        ext_key[58] = 13; // pos.x
        ext_key[61] = 16; // out of native 0..=15 range -> delta 0
        let ext_track = Track {
            name: "ExtBounds".into(),
            enabled: true,
            channel: 0,
            frames: vec![ext_key],
        };
        let se = sample(&ext_track, 0, &values_hi, &mut rng)
            .unwrap()
            .unwrap();
        assert_eq!(se.position[0], 10.0);
    }
}

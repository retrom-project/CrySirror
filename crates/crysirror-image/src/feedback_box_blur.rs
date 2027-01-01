//! Stored-byte 3x3 feedback convolution, scanned top-to-bottom, left-to-right.
//! Each write participates in later samples, with one truncated division.
use crate::{ImageSurface, effects::MAX_EFFECT_PIXELS};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FeedbackBoxBlur {
    pub passes: u8,
    /// Include edge pixels with the actual in-bounds neighbour count. False
    /// retains the existing interior scan and native border-repair profile.
    #[serde(default)]
    pub clipped_edges: bool,
    /// Omit the final border-repair copy so a multi-pass filter can be split
    /// across sequential chunks without perturbing interior samples before the
    /// final chunk repairs the borders once.
    #[serde(default)]
    pub skip_border_repair: bool,
}
impl FeedbackBoxBlur {
    pub fn validate(&self) -> Result<()> {
        ensure!((1..=32).contains(&self.passes), "feedback blur pass limit");
        Ok(())
    }
    pub fn apply(
        &self,
        input: &ImageSurface,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<ImageSurface> {
        self.validate()?;
        input.validate()?;
        ensure!(
            input.width >= 2 && input.height >= 2,
            "feedback blur needs two rows and columns"
        );
        ensure!(
            u64::from(input.width) * u64::from(input.height) <= MAX_EFFECT_PIXELS,
            "feedback blur pixel budget"
        );
        check()?;
        let mut output = input.clone();
        let (width, height) = (input.width as usize, input.height as usize);
        if self.clipped_edges {
            for _ in 0..self.passes {
                for y in 0..height {
                    check()?;
                    for x in 0..width {
                        let mut sum=[0u16;4];let mut count=0u16;
                        for row in y.saturating_sub(1)..=(y+1).min(height-1) {
                            for column in x.saturating_sub(1)..=(x+1).min(width-1) {
                                let at=(row*width+column)*4;
                                for c in 0..4 {sum[c]+=u16::from(output.rgba[at+c]);}
                                count+=1;
                            }
                        }
                        let at=(y*width+x)*4;
                        for c in 0..4 {output.rgba[at+c]=(sum[c]/count) as u8;}
                    }
                }
            }
            check()?;return Ok(output);
        }
        let stride = width * 4;
        if width >= 3 && height >= 3 {
            // Sliding 3-column feedback sum using exact reciprocal multiply-shift:
            // ((sum * 7282) >> 16) == sum / 9 for every sum in 0..=2295 (9 * 255).
            for _ in 0..self.passes {
                for y in 1..height - 1 {
                    check()?;
                    let (before_mid, rest) = output.rgba.split_at_mut(y * stride);
                    let top_px = before_mid[(y - 1) * stride..y * stride].as_chunks::<4>().0;
                    let (mid, after_mid) = rest.split_at_mut(stride);
                    let mid_px = mid.as_chunks_mut::<4>().0;
                    let bot_px = after_mid[..stride].as_chunks::<4>().0;

                    let mut c_prev = [
                        u16::from(top_px[0][0]) + u16::from(mid_px[0][0]) + u16::from(bot_px[0][0]),
                        u16::from(top_px[0][1]) + u16::from(mid_px[0][1]) + u16::from(bot_px[0][1]),
                        u16::from(top_px[0][2]) + u16::from(mid_px[0][2]) + u16::from(bot_px[0][2]),
                        u16::from(top_px[0][3]) + u16::from(mid_px[0][3]) + u16::from(bot_px[0][3]),
                    ];
                    let mut tb_curr = [
                        u16::from(top_px[1][0]) + u16::from(bot_px[1][0]),
                        u16::from(top_px[1][1]) + u16::from(bot_px[1][1]),
                        u16::from(top_px[1][2]) + u16::from(bot_px[1][2]),
                        u16::from(top_px[1][3]) + u16::from(bot_px[1][3]),
                    ];
                    let mut c_curr = [
                        tb_curr[0] + u16::from(mid_px[1][0]),
                        tb_curr[1] + u16::from(mid_px[1][1]),
                        tb_curr[2] + u16::from(mid_px[1][2]),
                        tb_curr[3] + u16::from(mid_px[1][3]),
                    ];

                    let mut tail = &mut mid_px[1..width];
                    for (&t_next, &b_next) in top_px[2..width].iter().zip(&bot_px[2..width]) {
                        let Some((curr_px, rest_mid)) = tail.split_first_mut() else {
                            break;
                        };
                        let Some(&next_px) = rest_mid.first() else {
                            break;
                        };
                        let tb_next = [
                            u16::from(t_next[0]) + u16::from(b_next[0]),
                            u16::from(t_next[1]) + u16::from(b_next[1]),
                            u16::from(t_next[2]) + u16::from(b_next[2]),
                            u16::from(t_next[3]) + u16::from(b_next[3]),
                        ];
                        let c_next = [
                            tb_next[0] + u16::from(next_px[0]),
                            tb_next[1] + u16::from(next_px[1]),
                            tb_next[2] + u16::from(next_px[2]),
                            tb_next[3] + u16::from(next_px[3]),
                        ];
                        let out0 =
                            ((u32::from(c_prev[0] + c_curr[0] + c_next[0]) * 7282) >> 16) as u8;
                        let out1 =
                            ((u32::from(c_prev[1] + c_curr[1] + c_next[1]) * 7282) >> 16) as u8;
                        let out2 =
                            ((u32::from(c_prev[2] + c_curr[2] + c_next[2]) * 7282) >> 16) as u8;
                        let out3 =
                            ((u32::from(c_prev[3] + c_curr[3] + c_next[3]) * 7282) >> 16) as u8;
                        *curr_px = [out0, out1, out2, out3];
                        c_prev = [
                            tb_curr[0] + u16::from(out0),
                            tb_curr[1] + u16::from(out1),
                            tb_curr[2] + u16::from(out2),
                            tb_curr[3] + u16::from(out3),
                        ];
                        tb_curr = tb_next;
                        c_curr = c_next;
                        tail = rest_mid;
                    }
                }
            }
        }
        if !self.skip_border_repair {
            // Repair borders once, after all passes. The right edge is retained.
            // Original N2 trial 46FBC0 writes the rightmost pixel to a guard cell
            // *after* each row, rather than to its final visible column. Those
            // guard writes cannot affect subsequent samples and are omitted here.
            output.rgba.copy_within(stride..2 * stride, 0);
            output.rgba.copy_within(
                (height - 2) * stride..(height - 1) * stride,
                (height - 1) * stride,
            );
            for y in 0..height {
                check()?;
                let at = y * stride;
                output.rgba.copy_within(at + 4..at + 8, at);
            }
        }
        check()?;
        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reference_apply(input: &ImageSurface, passes: u8) -> ImageSurface {
        let mut output = input.clone();
        let (width, height) = (input.width as usize, input.height as usize);
        for _ in 0..passes {
            for y in 1..height - 1 {
                for x in 1..width - 1 {
                    let mut sum = [0u16; 4];
                    for row in y - 1..=y + 1 {
                        for column in x - 1..=x + 1 {
                            let at = (row * width + column) * 4;
                            for c in 0..4 {
                                sum[c] += u16::from(output.rgba[at + c]);
                            }
                        }
                    }
                    let at = (y * width + x) * 4;
                    for c in 0..4 {
                        output.rgba[at + c] = (sum[c] / 9) as u8;
                    }
                }
            }
        }
        let stride = width * 4;
        output.rgba.copy_within(stride..2 * stride, 0);
        output.rgba.copy_within(
            (height - 2) * stride..(height - 1) * stride,
            (height - 1) * stride,
        );
        for y in 0..height {
            let at = y * stride;
            output.rgba.copy_within(at + 4..at + 8, at);
        }
        output
    }

    #[test]
    fn reciprocal_div_9_is_bit_exact() {
        for sum in 0u32..=9 * 255 {
            assert_eq!((sum * 7282) >> 16, sum / 9, "mismatch at sum={sum}");
        }
    }

    #[test]
    fn sliding_kernel_and_chunked_passes_are_bit_exact() -> Result<()> {
        for &(w, h) in &[(2u32, 2u32), (3, 3), (7, 5), (64, 48)] {
            let mut rgba = Vec::with_capacity((w * h * 4) as usize);
            let mut seed = 0x1234_5678u32 ^ (w << 16) ^ h;
            for _ in 0..(w * h * 4) {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                rgba.push((seed >> 24) as u8);
            }
            let input = ImageSurface {
                width: w,
                height: h,
                rgba,
            };
            for &passes in &[1u8, 2, 8, 16, 24] {
                let expected = reference_apply(&input, passes);
                let fast = FeedbackBoxBlur {
                    passes,
                    clipped_edges: false,
                    skip_border_repair: false,
                }
                .apply(&input, &|| Ok(()))?;
                assert_eq!(fast, expected, "monolithic mismatch at {w}x{h} passes={passes}");

                // Split passes into chunks with skip_border_repair=true until the last chunk.
                let mut cur = input.clone();
                let mut rem = passes;
                while rem > 0 {
                    let step = rem.min(3);
                    rem -= step;
                    cur = FeedbackBoxBlur {
                        passes: step,
                        clipped_edges: false,
                        skip_border_repair: rem > 0,
                    }
                    .apply(&cur, &|| Ok(()))?;
                }
                assert_eq!(cur, expected, "chunked mismatch at {w}x{h} passes={passes}");
            }
        }
        Ok(())
    }
}

use super::utils::clip_u8;

// Constants for BIT_DEPTH=8 path.
const W1: i64 = 22725;
const W2: i64 = 21407;
const W3: i64 = 19266;
const W4: i64 = 16383;
const W5: i64 = 12873;
const W6: i64 = 8867;
const W7: i64 = 4520;

const W1_32: i32 = 22725;
const W2_32: i32 = 21407;
const W3_32: i32 = 19266;
const W4_32: i32 = 16383;
const W5_32: i32 = 12873;
const W6_32: i32 = 8867;
const W7_32: i32 = 4520;

const ROW_SHIFT: u32 = 11;
const COL_SHIFT: u32 = 20;
const COL_ADD_32: i32 = ((1i64 << (COL_SHIFT - 1)) / W4) as i32;

/// Returns true when every coefficient lies in `[-16384, 16383]`, guaranteeing
/// that `max(|a0 ± b0|) <= 122424 * 16384 + 16383 * 32 = 2,006,320,096 < i32::MAX`.
#[inline(always)]
fn fits_i32_butterflies(v: [i32; 8]) -> bool {
    let mask = (v[0] + 16384)
        | (v[1] + 16384)
        | (v[2] + 16384)
        | (v[3] + 16384)
        | (v[4] + 16384)
        | (v[5] + 16384)
        | (v[6] + 16384)
        | (v[7] + 16384);
    (mask & !0x7fff) == 0
}

#[inline]
fn idct_row_cond_dc(row: &mut [i16; 8]) {
    let r1 = row[1] as i32;
    let r2 = row[2] as i32;
    let r3 = row[3] as i32;
    let r4 = row[4] as i32;
    let r5 = row[5] as i32;
    let r6 = row[6] as i32;
    let r7 = row[7] as i32;

    // Fast path: DC-only or all-zero row (exact match to generic path).
    if (r1 | r2 | r3 | r4 | r5 | r6 | r7) == 0 {
        let r0 = row[0] as i32;
        if r0 == 0 {
            return;
        }
        let v = ((W4_32 * r0 + (1 << (ROW_SHIFT - 1))) >> ROW_SHIFT) as i16;
        *row = [v; 8];
        return;
    }

    let r0 = row[0] as i32;
    if fits_i32_butterflies([r0, r1, r2, r3, r4, r5, r6, r7]) {
        let mut a0 = W4_32 * r0 + (1 << (ROW_SHIFT - 1));
        let mut a1 = a0;
        let mut a2 = a0;
        let mut a3 = a0;

        a0 += W2_32 * r2;
        a1 += W6_32 * r2;
        a2 -= W6_32 * r2;
        a3 -= W2_32 * r2;

        let mut b0 = W1_32 * r1 + W3_32 * r3;
        let mut b1 = W3_32 * r1 - W7_32 * r3;
        let mut b2 = W5_32 * r1 - W1_32 * r3;
        let mut b3 = W7_32 * r1 - W5_32 * r3;

        if (r4 | r5 | r6 | r7) != 0 {
            a0 += W4_32 * r4 + W6_32 * r6;
            a1 += -W4_32 * r4 - W2_32 * r6;
            a2 += -W4_32 * r4 + W2_32 * r6;
            a3 += W4_32 * r4 - W6_32 * r6;

            b0 += W5_32 * r5 + W7_32 * r7;
            b1 += -W1_32 * r5 - W5_32 * r7;
            b2 += W7_32 * r5 + W3_32 * r7;
            b3 += W3_32 * r5 - W1_32 * r7;
        }

        row[0] = ((a0 + b0) >> ROW_SHIFT) as i16;
        row[7] = ((a0 - b0) >> ROW_SHIFT) as i16;
        row[1] = ((a1 + b1) >> ROW_SHIFT) as i16;
        row[6] = ((a1 - b1) >> ROW_SHIFT) as i16;
        row[2] = ((a2 + b2) >> ROW_SHIFT) as i16;
        row[5] = ((a2 - b2) >> ROW_SHIFT) as i16;
        row[3] = ((a3 + b3) >> ROW_SHIFT) as i16;
        row[4] = ((a3 - b3) >> ROW_SHIFT) as i16;
        return;
    }

    // Overflow-proof i64 fallback for extreme synthetic inputs.
    let (r0, r1, r2, r3, r4, r5, r6, r7) = (
        r0 as i64, r1 as i64, r2 as i64, r3 as i64, r4 as i64, r5 as i64, r6 as i64, r7 as i64,
    );
    let mut a0 = W4 * r0 + (1 << (ROW_SHIFT - 1));
    let mut a1 = a0;
    let mut a2 = a0;
    let mut a3 = a0;

    a0 += W2 * r2;
    a1 += W6 * r2;
    a2 -= W6 * r2;
    a3 -= W2 * r2;

    let mut b0 = W1 * r1 + W3 * r3;
    let mut b1 = W3 * r1 - W7 * r3;
    let mut b2 = W5 * r1 - W1 * r3;
    let mut b3 = W7 * r1 - W5 * r3;

    if (r4 | r5 | r6 | r7) != 0 {
        a0 += W4 * r4 + W6 * r6;
        a1 += -W4 * r4 - W2 * r6;
        a2 += -W4 * r4 + W2 * r6;
        a3 += W4 * r4 - W6 * r6;

        b0 += W5 * r5 + W7 * r7;
        b1 += -W1 * r5 - W5 * r7;
        b2 += W7 * r5 + W3 * r7;
        b3 += W3 * r5 - W1 * r7;
    }

    row[0] = ((a0 + b0) >> ROW_SHIFT) as i16;
    row[7] = ((a0 - b0) >> ROW_SHIFT) as i16;
    row[1] = ((a1 + b1) >> ROW_SHIFT) as i16;
    row[6] = ((a1 - b1) >> ROW_SHIFT) as i16;
    row[2] = ((a2 + b2) >> ROW_SHIFT) as i16;
    row[5] = ((a2 - b2) >> ROW_SHIFT) as i16;
    row[3] = ((a3 + b3) >> ROW_SHIFT) as i16;
    row[4] = ((a3 - b3) >> ROW_SHIFT) as i16;
}

#[inline]
fn idct_cols_shifted(col: [i16; 8]) -> [i32; 8] {
    let c0 = col[0] as i32;
    let c1 = col[1] as i32;
    let c2 = col[2] as i32;
    let c3 = col[3] as i32;
    let c4 = col[4] as i32;
    let c5 = col[5] as i32;
    let c6 = col[6] as i32;
    let c7 = col[7] as i32;

    if (c1 | c2 | c3 | c4 | c5 | c6 | c7) == 0 {
        let v = (W4_32 * (c0 + COL_ADD_32)) >> COL_SHIFT;
        return [v; 8];
    }

    if fits_i32_butterflies([c0, c1, c2, c3, c4, c5, c6, c7]) {
        let mut a0 = W4_32 * (c0 + COL_ADD_32);
        let mut a1 = a0;
        let mut a2 = a0;
        let mut a3 = a0;

        a0 += W2_32 * c2;
        a1 += W6_32 * c2;
        a2 -= W6_32 * c2;
        a3 -= W2_32 * c2;

        let mut b0 = W1_32 * c1 + W3_32 * c3;
        let mut b1 = W3_32 * c1 - W7_32 * c3;
        let mut b2 = W5_32 * c1 - W1_32 * c3;
        let mut b3 = W7_32 * c1 - W5_32 * c3;

        if (c4 | c5 | c6 | c7) != 0 {
            a0 += W4_32 * c4 + W6_32 * c6;
            a1 += -W4_32 * c4 - W2_32 * c6;
            a2 += -W4_32 * c4 + W2_32 * c6;
            a3 += W4_32 * c4 - W6_32 * c6;

            b0 += W5_32 * c5 + W7_32 * c7;
            b1 += -W1_32 * c5 - W5_32 * c7;
            b2 += W7_32 * c5 + W3_32 * c7;
            b3 += W3_32 * c5 - W1_32 * c7;
        }

        return [
            (a0 + b0) >> COL_SHIFT,
            (a1 + b1) >> COL_SHIFT,
            (a2 + b2) >> COL_SHIFT,
            (a3 + b3) >> COL_SHIFT,
            (a3 - b3) >> COL_SHIFT,
            (a2 - b2) >> COL_SHIFT,
            (a1 - b1) >> COL_SHIFT,
            (a0 - b0) >> COL_SHIFT,
        ];
    }

    let (c0, c1, c2, c3, c4, c5, c6, c7) = (
        c0 as i64, c1 as i64, c2 as i64, c3 as i64, c4 as i64, c5 as i64, c6 as i64, c7 as i64,
    );
    let add = (1i64 << (COL_SHIFT - 1)) / W4;
    let mut a0 = W4 * (c0 + add);
    let mut a1 = a0;
    let mut a2 = a0;
    let mut a3 = a0;

    a0 += W2 * c2;
    a1 += W6 * c2;
    a2 -= W6 * c2;
    a3 -= W2 * c2;

    let mut b0 = W1 * c1 + W3 * c3;
    let mut b1 = W3 * c1 - W7 * c3;
    let mut b2 = W5 * c1 - W1 * c3;
    let mut b3 = W7 * c1 - W5 * c3;

    if (c4 | c5 | c6 | c7) != 0 {
        a0 += W4 * c4 + W6 * c6;
        a1 += -W4 * c4 - W2 * c6;
        a2 += -W4 * c4 + W2 * c6;
        a3 += W4 * c4 - W6 * c6;

        b0 += W5 * c5 + W7 * c7;
        b1 += -W1 * c5 - W5 * c7;
        b2 += W7 * c5 + W3 * c7;
        b3 += W3 * c5 - W1 * c7;
    }

    [
        ((a0 + b0) >> COL_SHIFT) as i32,
        ((a1 + b1) >> COL_SHIFT) as i32,
        ((a2 + b2) >> COL_SHIFT) as i32,
        ((a3 + b3) >> COL_SHIFT) as i32,
        ((a3 - b3) >> COL_SHIFT) as i32,
        ((a2 - b2) >> COL_SHIFT) as i32,
        ((a1 - b1) >> COL_SHIFT) as i32,
        ((a0 - b0) >> COL_SHIFT) as i32,
    ]
}

pub fn simple_idct_put(dest: &mut [u8], stride: usize, block: &mut [i16; 64]) {
    for row in block.chunks_exact_mut(8) {
        let row: &mut [i16; 8] = row.try_into().unwrap();
        idct_row_cond_dc(row);
    }

    for x in 0..8 {
        let col = [
            block[x],
            block[8 + x],
            block[16 + x],
            block[24 + x],
            block[32 + x],
            block[40 + x],
            block[48 + x],
            block[56 + x],
        ];
        let out = idct_cols_shifted(col);
        for y in 0..8 {
            dest[y * stride + x] = clip_u8(out[y]);
        }
    }
}

pub fn simple_idct_add(dest: &mut [u8], stride: usize, block: &mut [i16; 64]) {
    for row in block.chunks_exact_mut(8) {
        let row: &mut [i16; 8] = row.try_into().unwrap();
        idct_row_cond_dc(row);
    }

    for x in 0..8 {
        let col = [
            block[x],
            block[8 + x],
            block[16 + x],
            block[24 + x],
            block[32 + x],
            block[40 + x],
            block[48 + x],
            block[56 + x],
        ];
        let out = idct_cols_shifted(col);
        for y in 0..8 {
            let cur = dest[y * stride + x] as i32;
            dest[y * stride + x] = clip_u8(cur + out[y]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ref_row(row: &mut [i16; 8]) {
        let [r0, r1, r2, r3, r4, r5, r6, r7] = row.map(i64::from);
        let mut a0 = W4 * r0 + (1 << (ROW_SHIFT - 1));
        let (mut a1, mut a2, mut a3) = (a0, a0, a0);
        a0 += W2 * r2;
        a1 += W6 * r2;
        a2 -= W6 * r2;
        a3 -= W2 * r2;
        let mut b0 = W1 * r1 + W3 * r3;
        let mut b1 = W3 * r1 - W7 * r3;
        let mut b2 = W5 * r1 - W1 * r3;
        let mut b3 = W7 * r1 - W5 * r3;
        a0 += W4 * r4 + W6 * r6;
        a1 += -W4 * r4 - W2 * r6;
        a2 += -W4 * r4 + W2 * r6;
        a3 += W4 * r4 - W6 * r6;
        b0 += W5 * r5 + W7 * r7;
        b1 += -W1 * r5 - W5 * r7;
        b2 += W7 * r5 + W3 * r7;
        b3 += W3 * r5 - W1 * r7;
        row[0] = ((a0 + b0) >> ROW_SHIFT) as i16;
        row[7] = ((a0 - b0) >> ROW_SHIFT) as i16;
        row[1] = ((a1 + b1) >> ROW_SHIFT) as i16;
        row[6] = ((a1 - b1) >> ROW_SHIFT) as i16;
        row[2] = ((a2 + b2) >> ROW_SHIFT) as i16;
        row[5] = ((a2 - b2) >> ROW_SHIFT) as i16;
        row[3] = ((a3 + b3) >> ROW_SHIFT) as i16;
        row[4] = ((a3 - b3) >> ROW_SHIFT) as i16;
    }

    fn ref_put(dest: &mut [u8], stride: usize, block: &mut [i16; 64]) {
        for y in 0..8 {
            let row: &mut [i16; 8] = (&mut block[y * 8..y * 8 + 8]).try_into().unwrap();
            ref_row(row);
        }
        let add = (1i64 << (COL_SHIFT - 1)) / W4;
        for x in 0..8 {
            let [c0, c1, c2, c3, c4, c5, c6, c7] = std::array::from_fn(|y| block[y * 8 + x] as i64);
            let mut a0 = W4 * (c0 + add);
            let (mut a1, mut a2, mut a3) = (a0, a0, a0);
            a0 += W2 * c2 + W4 * c4 + W6 * c6;
            a1 += W6 * c2 - W4 * c4 - W2 * c6;
            a2 += -W6 * c2 - W4 * c4 + W2 * c6;
            a3 += -W2 * c2 + W4 * c4 - W6 * c6;
            let b0 = W1 * c1 + W3 * c3 + W5 * c5 + W7 * c7;
            let b1 = W3 * c1 - W7 * c3 - W1 * c5 - W5 * c7;
            let b2 = W5 * c1 - W1 * c3 + W7 * c5 + W3 * c7;
            let b3 = W7 * c1 - W5 * c3 + W3 * c5 - W1 * c7;
            let out = [a0 + b0, a1 + b1, a2 + b2, a3 + b3, a3 - b3, a2 - b2, a1 - b1, a0 - b0];
            for y in 0..8 {
                dest[y * stride + x] = clip_u8((out[y] >> COL_SHIFT) as i32);
            }
        }
    }

    #[test]
    fn fast_idct_matches_i64_reference_bit_for_bit() {
        let mut seed = 0x1234_5678_9abc_def0u64;
        let mut next_i16 = |range: i32| -> i16 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            ((seed as i64).rem_euclid(i64::from(range * 2 + 1)) - i64::from(range)) as i16
        };
        let cases: Vec<[i16; 64]> = vec![
            [0; 64],
            { let mut b = [0; 64]; b[0] = 1024; b },
            { let mut b = [0; 64]; b[0] = -2048; b },
            { let mut b = [0; 64]; b[0] = i16::MAX; b[7] = i16::MIN; b[63] = i16::MAX; b },
            std::array::from_fn(|_| next_i16(2047)),
            std::array::from_fn(|_| next_i16(16383)),
            std::array::from_fn(|_| next_i16(32767)),
            std::array::from_fn(|i| if i % 8 == 0 { next_i16(2047) } else { 0 }),
        ];
        for (idx, src) in cases.into_iter().enumerate() {
            let mut b1 = src;
            let mut b2 = src;
            let mut d1 = [0u8; 64];
            let mut d2 = [0u8; 64];
            simple_idct_put(&mut d1, 8, &mut b1);
            ref_put(&mut d2, 8, &mut b2);
            assert_eq!(d1, d2, "put mismatch on case {idx}");
            assert_eq!(b1, b2, "row buffer mismatch on case {idx}");
        }
    }
}

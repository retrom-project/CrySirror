// SPDX-License-Identifier: MPL-2.0
//! Generic zero-whitelist two-tier N2System archive key extractor and mixed-encoding
//! `system.ini` parser.
//!
//! - **Tier 1 (`extract_from_pe_reader` / `extract_from_pe_bytes`)**: Generic Win32 i386
//!   PE code-pattern extractor (including appended overlay PEs) recovering the 256-byte
//!   forward table `F`, inverse table `D`, round count (`1` vs `3 + NOT`), effective
//!   decryption table `E`, and 32-bit `data_key`.
//! - **Tier 2 (`solve_from_npa_readers`)**: Generic known-header algebraic bijection
//!   solver over 80-byte heads of uncompressed encrypted `.ogg`/`.png` NPA entries.
//!   Recovers the complete 256-byte effective table `E` and `dk_byte = data_key & 0xff`
//!   even when the executable is DRM-packed or omitted.
//!
//! No per-game whitelists, title branches, hashes, or embedded game keys are stored here.
use anyhow::{Context, Result, ensure};
use crysirror_core::service::AssetReader;
use std::sync::Arc;
use crysirror_resource::{read_all, read_exact_at};
use std::collections::{BTreeMap, BTreeSet};

const MAX_PE_BYTES: u64 = 32 * 1024 * 1024;
const MAX_INDEX_BYTES: u64 = 32 * 1024 * 1024;
const TEXT_SCAN_LIMIT: usize = 0x10000;

/// Archive key material generically recovered from a game PE binary or NPA archive headers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExtractedArchiveKeys {
    /// Effective 256-byte NPA payload permutation table `E` used directly by
    /// `nitroplus/npa` (`plain[p] = (E[cipher[p]] - k - p) & 0xff`).
    pub npa_permutation: Option<[u8; 256]>,
    /// 32-bit NPA payload `data_key` (or low byte `dk_byte` when recovered by Tier 2).
    pub npa_data_key: Option<u32>,
    /// Optional explicit NPA filename key (standard NPA uses header `k1 * k2`).
    pub npa_name_key: Option<u32>,
    /// Single-round inverse permutation `D` used by `NPSF` (`val.npf`) packets.
    pub npf_permutation: Option<[u8; 256]>,
    /// Optional 32-byte AES-256 key for `nitroplus/npk2` containers.
    pub npk2_aes_key: Option<[u8; 32]>,
    /// Optional XOR key for `nitroplus/npa-sg` containers.
    pub npa_sg_key: Option<Vec<u8>>,
    /// Number of `D` lookups per byte recovered from Tier 1 PE analysis (`1` or `3`).
    pub rounds: Option<u8>,
    /// Whether Tier 1 detected a bitwise `NOT` (`f6 d2`) after `D` lookups.
    pub inverted_not: bool,
}

impl ExtractedArchiveKeys {
    pub fn has_npa_keys(&self) -> bool {
        self.npa_permutation.is_some() && self.npa_data_key.is_some()
    }
}

struct PeSection {
    name: [u8; 8],
    va: u32,
    raw: u32,
    raw_size: u32,
}

fn le16(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(bytes.get(at..at + 2)?.try_into().ok()?))
}

fn le32(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}

fn parse_pe_sections(pe: &[u8]) -> Option<Vec<PeSection>> {
    if pe.len() < 0x40 || &pe[..2] != b"MZ" {
        return None;
    }
    let e_lfanew = le32(pe, 0x3c)? as usize;
    if e_lfanew.checked_add(24)? > pe.len() || pe.get(e_lfanew..e_lfanew + 4)? != b"PE\0\0" {
        return None;
    }
    let machine = le16(pe, e_lfanew + 4)?;
    if machine != 0x14c {
        return None;
    }
    let nsec = le16(pe, e_lfanew + 6)? as usize;
    let opt_sz = le16(pe, e_lfanew + 20)? as usize;
    let opt_off = e_lfanew + 24;
    if nsec == 0 || nsec > 128 || opt_off.checked_add(opt_sz)? > pe.len() || opt_sz < 32 {
        return None;
    }
    let image_base = le32(pe, opt_off + 28)?;
    let sec_off = opt_off + opt_sz;
    let mut secs = Vec::with_capacity(nsec);
    for i in 0..nsec {
        let s = sec_off.checked_add(i * 40)?;
        if s.checked_add(40)? > pe.len() {
            return None;
        }
        let mut name = [0u8; 8];
        name.copy_from_slice(&pe[s..s + 8]);
        let va = image_base.checked_add(le32(pe, s + 12)?)?;
        let raw_size = le32(pe, s + 16)?;
        let raw = le32(pe, s + 20)?;
        secs.push(PeSection {
            name,
            va,
            raw,
            raw_size,
        });
    }
    Some(secs)
}

fn va_to_raw(secs: &[PeSection], va: u32) -> Option<usize> {
    for sec in secs {
        let end = sec.va.checked_add(sec.raw_size)?;
        if va >= sec.va && va < end {
            return usize::try_from(sec.raw.checked_add(va - sec.va)?).ok();
        }
    }
    None
}

fn is_bijection(table: &[u8]) -> bool {
    if table.len() != 256 {
        return false;
    }
    let mut seen = [false; 256];
    for &b in table {
        if seen[b as usize] {
            return false;
        }
        seen[b as usize] = true;
    }
    true
}

fn extract_from_pe_single(pe: &[u8]) -> Option<ExtractedArchiveKeys> {
    let secs = parse_pe_sections(pe)?;
    let text_sec = secs
        .iter()
        .find(|s| s.name.starts_with(b".text\0") || &s.name == b".text\0\0\0")?;
    let text_start = text_sec.raw as usize;
    let text_end = text_start.checked_add(text_sec.raw_size as usize)?;
    let text = pe.get(text_start..text_end)?;
    let scan_end = text.len().min(TEXT_SCAN_LIMIT);
    let scan = &text[..scan_end];

    // Pattern 1: startup table-inversion loop
    //   0f b6 91 <F_va:4>  movzx edx, byte ptr [ecx + F_va]
    //   ... within 64 bytes ...
    //   3d 00 01 00 00     cmp eax, 0x100
    //   ... within 24 bytes ...
    //   88 88 <D_va:4>     mov byte ptr [eax + D_va], cl
    let mut found_tables: Option<(usize, u32)> = None;
    for pos in 0..scan.len().saturating_sub(7) {
        if &scan[pos..pos + 3] != b"\x0f\xb6\x91" {
            continue;
        }
        let cand_f = le32(scan, pos + 3)?;
        let Some(raw_f) = va_to_raw(&secs, cand_f) else {
            continue;
        };
        let Some(tbl) = pe.get(raw_f..raw_f + 256) else {
            continue;
        };
        if !is_bijection(tbl) {
            continue;
        }
        let win_start = pos + 7;
        let win_end = (win_start + 64).min(scan.len());
        let win = &scan[win_start..win_end];
        if let Some(cmp_pos) = win.windows(5).position(|w| w == b"\x3d\x00\x01\x00\x00") {
            let after_cmp = &win[cmp_pos + 5..(cmp_pos + 5 + 24 + 6).min(win.len())];
            if let Some(mov_pos) = after_cmp.windows(2).position(|w| w == b"\x88\x88")
                && let Some(d_va) = le32(after_cmp, mov_pos + 2)
            {
                found_tables = Some((raw_f, d_va));
                break;
            }
        }
    }
    let (raw_f, d_va) = found_tables?;
    let f_table = &pe[raw_f..raw_f + 256];
    let mut d_table = [0u8; 256];
    for (i, &v) in f_table.iter().enumerate() {
        d_table[v as usize] = i as u8;
    }

    // Pattern 2: count chained `D` lookups and detect `not dl` (`f6 d2`) before `sub dl, reg` (`2a`)
    let d_le = d_va.to_le_bytes();
    let mut rounds: Option<u8> = None;
    let mut do_not = false;
    for pos in 0..scan.len().saturating_sub(4) {
        if &scan[pos..pos + 3] != b"\x0f\xb6\x14" || !matches!(scan[pos + 3], 0x38 | 0x39) {
            continue;
        }
        let win = &scan[pos + 4..(pos + 4 + 40).min(scan.len())];
        let mut idx = 0usize;
        let mut count = 0u8;
        let mut last_end = 0usize;
        while idx < win.len() {
            if idx + 7 <= win.len()
                && &win[idx..idx + 3] == b"\x0f\xb6\x92"
                && win[idx + 3..idx + 7] == d_le
            {
                count = count.saturating_add(1);
                idx += 7;
                last_end = idx;
            } else if idx + 6 <= win.len()
                && &win[idx..idx + 2] == b"\x8a\x92"
                && win[idx + 2..idx + 6] == d_le
            {
                count = count.saturating_add(1);
                idx += 6;
                last_end = idx;
            } else {
                idx += 1;
            }
        }
        if count > 0 {
            let after = &win[last_end..(last_end + 10).min(win.len())];
            if after.starts_with(b"\xf6\xd2\x2a") {
                rounds = Some(count);
                do_not = true;
                break;
            } else if after.starts_with(b"\x2a") {
                rounds = Some(count);
                do_not = false;
                break;
            }
        }
    }
    let rounds = rounds?;

    let mut e_table = [0u8; 256];
    for x in 0..256usize {
        let mut v = x as u8;
        for _ in 0..rounds {
            v = d_table[v as usize];
        }
        if do_not {
            v = !v;
        }
        e_table[x] = v;
    }

    // Pattern 3: `add edx, 0x1000` (`81 c2 00 10 00 00`) preceded by `call rel32` (`e8`)
    // to entry-key helper containing `mov edx, <dk:4>` (`ba`), `sub edx, eax` (`2b d0`),
    // and `imul eax, edx` (`0f af c2`).
    let mut data_key: Option<u32> = None;
    for pos in 0..scan.len().saturating_sub(6) {
        if &scan[pos..pos + 6] != b"\x81\xc2\x00\x10\x00\x00" {
            continue;
        }
        let pre_start = pos.saturating_sub(64);
        for cpos in pre_start..pos.saturating_sub(4) {
            if scan[cpos] != 0xe8 {
                continue;
            }
            let rel = le32(scan, cpos + 1)? as i32;
            let target = (cpos as isize) + 5 + (rel as isize);
            if target < 0 {
                continue;
            }
            let target = target as usize;
            let Some(fn_bytes) = text.get(target..target + 64) else {
                continue;
            };
            if fn_bytes.windows(2).any(|w| w == b"\x2b\xd0")
                && fn_bytes.windows(3).any(|w| w == b"\x0f\xaf\xc2")
                && let Some(ba_pos) = fn_bytes.iter().position(|&b| b == 0xba)
                && let Some(dk) = le32(fn_bytes, ba_pos + 1)
            {
                data_key = Some(dk);
                break;
            }
        }
        if data_key.is_some() {
            break;
        }
    }
    let data_key = data_key?;

    Some(ExtractedArchiveKeys {
        npa_permutation: Some(e_table),
        npa_data_key: Some(data_key),
        npa_name_key: None,
        npf_permutation: Some(d_table),
        npk2_aes_key: None,
        npa_sg_key: None,
        rounds: Some(rounds),
        inverted_not: do_not,
    })
}

/// Tier 1 generic PE extractor from raw executable bytes (scans both primary PE and
/// any appended overlay PE starting with `MZ\x90\x00`).
pub fn extract_from_pe_bytes(pe_bytes: &[u8]) -> Result<ExtractedArchiveKeys> {
    if let Some(keys) = extract_from_pe_single(pe_bytes) {
        return Ok(keys);
    }
    let mut pos = 0x1000usize;
    while pos + 4 <= pe_bytes.len() {
        let Some(rel) = pe_bytes[pos..].windows(4).position(|w| w == b"MZ\x90\x00") else {
            break;
        };
        let idx = pos + rel;
        if let Some(keys) = extract_from_pe_single(&pe_bytes[idx..]) {
            return Ok(keys);
        }
        pos = idx + 4;
    }
    Ok(ExtractedArchiveKeys::default())
}

/// Tier 1 generic PE extractor reading bounded executable bytes from an `AssetReader`.
pub fn extract_from_pe_reader(reader: &dyn AssetReader) -> Result<ExtractedArchiveKeys> {
    let len = reader.len().map_err(|e| anyhow::anyhow!("{e}"))?;
    if len < 0x100 || len > MAX_PE_BYTES {
        return Ok(ExtractedArchiveKeys::default());
    }
    let bytes = read_all(reader, MAX_PE_BYTES)?;
    extract_from_pe_bytes(&bytes)
}

const OGG_KNOWN: &[(usize, u8)] = &[
    (0, 0x4f),
    (1, 0x67),
    (2, 0x67),
    (3, 0x53),
    (4, 0x00),
    (5, 0x02),
    (6, 0x00),
    (7, 0x00),
    (8, 0x00),
    (9, 0x00),
    (10, 0x00),
    (11, 0x00),
    (12, 0x00),
    (13, 0x00),
    (18, 0x00),
    (19, 0x00),
    (20, 0x00),
    (21, 0x00),
    (26, 0x01),
    (27, 0x1e),
    (28, 0x01),
    (29, 0x76),
    (30, 0x6f),
    (31, 0x72),
    (32, 0x62),
    (33, 0x69),
    (34, 0x73),
    (35, 0x00),
    (36, 0x00),
    (37, 0x00),
    (38, 0x00),
    (57, 0x01),
    (58, 0x4f),
    (59, 0x67),
    (60, 0x67),
    (61, 0x53),
    (62, 0x00),
    (63, 0x00),
    (64, 0x00),
    (65, 0x00),
    (66, 0x00),
    (67, 0x00),
    (68, 0x00),
    (69, 0x00),
    (70, 0x00),
    (71, 0x00),
    (76, 0x01),
    (77, 0x00),
    (78, 0x00),
    (79, 0x00),
];

const PNG_KNOWN: &[(usize, u8)] = &[
    (0, 0x89),
    (1, 0x50),
    (2, 0x4e),
    (3, 0x47),
    (4, 0x0d),
    (5, 0x0a),
    (6, 0x1a),
    (7, 0x0a),
    (8, 0x00),
    (9, 0x00),
    (10, 0x00),
    (11, 0x0d),
    (12, 0x49),
    (13, 0x48),
    (14, 0x44),
    (15, 0x52),
    (16, 0x00),
    (17, 0x00),
    (20, 0x00),
    (21, 0x00),
    (26, 0x00),
    (27, 0x00),
    (28, 0x00),
];

struct NpaIndexEntry {
    kind: u8,
    raw_name: Vec<u8>,
    offset: u64,
    stored: u64,
    orig: u64,
}

struct ParsedNpa {
    k1: u32,
    k2: u32,
    compressed: bool,
    encrypted: bool,
    entries: Vec<NpaIndexEntry>,
}

fn parse_npa_index_reader(reader: &dyn AssetReader) -> Result<Option<ParsedNpa>> {
    let total = reader.len().map_err(|e| anyhow::anyhow!("{e}"))?;
    if total < 41 {
        return Ok(None);
    }
    let mut hdr = [0u8; 41];
    read_exact_at(reader, 0, &mut hdr)?;
    if &hdr[..7] != b"NPA\x01\0\0\0" {
        return Ok(None);
    }
    let k1 = u32::from_le_bytes(hdr[7..11].try_into().unwrap());
    let k2 = u32::from_le_bytes(hdr[11..15].try_into().unwrap());
    let compressed = hdr[15] != 0;
    let encrypted = hdr[16] != 0;
    let count = u32::from_le_bytes(hdr[17..21].try_into().unwrap()) as usize;
    let table_size = u64::from(u32::from_le_bytes(hdr[37..41].try_into().unwrap()));
    ensure!(
        count <= 500_000 && table_size <= MAX_INDEX_BYTES && 41 + table_size <= total,
        "NPA index bounds"
    );
    let mut table = vec![0u8; table_size as usize];
    read_exact_at(reader, 41, &mut table)?;
    let base = 41 + table_size;
    let nk = k1.wrapping_mul(k2);
    let mut off = 0usize;
    let mut entries = Vec::with_capacity(count);
    for i in 0..count {
        let len = le32(&table, off).context("NPA entry name length")? as usize;
        off += 4;
        let mut raw_name = table
            .get(off..off + len)
            .context("NPA entry name")?
            .to_vec();
        off += len;
        for (j, b) in raw_name.iter_mut().enumerate() {
            let key = (j as u32)
                .wrapping_mul(0xfc)
                .wrapping_sub(nk >> 24)
                .wrapping_sub(nk >> 16)
                .wrapping_sub(nk >> 8)
                .wrapping_sub(nk & 255)
                .wrapping_sub((i >> 24) as u32)
                .wrapping_sub((i >> 16) as u32)
                .wrapping_sub((i >> 8) as u32)
                .wrapping_sub(i as u32);
            *b = b.wrapping_add(key as u8);
        }
        let kind = *table.get(off).context("NPA entry kind")?;
        off += 1;
        let at = u64::from(le32(&table, off + 4).context("NPA entry offset")?);
        let stored = u64::from(le32(&table, off + 8).context("NPA entry stored")?);
        let orig = u64::from(le32(&table, off + 12).context("NPA entry orig")?);
        off += 16;
        entries.push(NpaIndexEntry {
            kind,
            raw_name,
            offset: base + at,
            stored,
            orig,
        });
    }
    Ok(Some(ParsedNpa {
        k1,
        k2,
        compressed,
        encrypted,
        entries,
    }))
}

fn raw_name_ends_with_ascii_ci(raw: &[u8], suffix: &[u8]) -> bool {
    raw.len() >= suffix.len()
        && raw[raw.len() - suffix.len()..].eq_ignore_ascii_case(suffix)
}

/// Computes the unique complement cube root `D` of an effective 3-round+NOT permutation
/// `E(x) = ~D(D(D(x)))`, if every cycle of `~E` has length coprime to 3.
pub fn unique_complement_cube_root(effective: &[u8; 256]) -> Option<[u8; 256]> {
    let cube: [u8; 256] = std::array::from_fn(|i| !effective[i]);
    let mut seen = [false; 256];
    let mut root = [0u8; 256];
    for start in 0..256usize {
        if seen[start] {
            continue;
        }
        let mut cycle = Vec::new();
        let mut at = start;
        while !seen[at] {
            seen[at] = true;
            cycle.push(at);
            at = cube[at] as usize;
        }
        let n = cycle.len();
        if n % 3 == 0 {
            return None;
        }
        let step = if n == 1 {
            0
        } else {
            (1..n).find(|&v| (v * 3) % n == 1)?
        };
        for (i, &node) in cycle.iter().enumerate() {
            root[node] = cycle[(i + step) % n] as u8;
        }
    }
    Some(root)
}

/// Tier 2 generic known-header algebraic bijection solver over uncompressed encrypted
/// `.ogg`/`.png` entries in mounted `NPA\x01` archives. Reads small contiguous 80-byte
/// prefixes in incremental batches sorted by archive offset and stops immediately once
/// `(dk_byte, E)` is uniquely solved, keeping on-demand Range I/O strictly bounded.
pub fn solve_from_npa_readers(archives: &[&dyn AssetReader]) -> Result<ExtractedArchiveKeys> {
    struct Candidate {
        dk: u8,
        e_map: [Option<u8>; 256],
        inv_map: [Option<u8>; 256],
        filled: usize,
    }
    struct Sample {
        k1: u32,
        k2: u32,
        name_sum: u32,
        name_len: u32,
        orig: u32,
        head: [u8; 80],
        known: &'static [(usize, u8)],
    }

    fn apply_sample(candidates: &mut Vec<Candidate>, sample: &Sample) {
        candidates.retain_mut(|cand| {
            let k = (u32::from(cand.dk)
                .wrapping_sub(sample.name_sum)
                .wrapping_mul(sample.name_len)
                .wrapping_add(sample.k1.wrapping_mul(sample.k2))
                .wrapping_mul(sample.orig)
                & 0xff) as u8;
            for &(pos, plain) in sample.known {
                let c = sample.head[pos] as usize;
                let target = plain.wrapping_add(k).wrapping_add(pos as u8);
                match cand.e_map[c] {
                    None => {
                        if cand.inv_map[target as usize].is_some() {
                            return false;
                        }
                        cand.e_map[c] = Some(target);
                        cand.inv_map[target as usize] = Some(c as u8);
                        cand.filled += 1;
                    }
                    Some(prev) if prev != target => return false,
                    Some(_) => {}
                }
            }
            true
        });
    }

    let mut candidates: Vec<Candidate> = (0..=255u8)
        .map(|dk| Candidate {
            dk,
            e_map: [None; 256],
            inv_map: [None; 256],
            filled: 0,
        })
        .collect();

    const BATCH_SIZE: usize = 12;
    const MAX_PER_ARCHIVE: usize = 96;
    let mut system_ini_loc: Option<(&dyn AssetReader, u32, u32, Vec<u8>, u64, u64, u64, bool)> =
        None;
    let mut sampled_any = false;

    for &reader in archives {
        let Some(parsed) = parse_npa_index_reader(reader)? else {
            continue;
        };
        if system_ini_loc.is_none() && parsed.encrypted {
            for e in &parsed.entries {
                if e.kind == 2
                    && e.stored > 0
                    && e.stored <= 256 * 1024
                    && e.raw_name.eq_ignore_ascii_case(b"system.ini")
                {
                    system_ini_loc = Some((
                        reader,
                        parsed.k1,
                        parsed.k2,
                        e.raw_name.clone(),
                        e.offset,
                        e.stored,
                        e.orig,
                        parsed.compressed,
                    ));
                    break;
                }
            }
        }
        if parsed.compressed || !parsed.encrypted {
            continue;
        }
        // Prefer `.ogg` entries (55 known bytes each -> full 256-byte table in
        // ~20-36 entries) over `.png` (16 known bytes), sorted by file offset so
        // on-demand HTTP Range requests stay clustered in a tiny contiguous prefix.
        let mut ogg_entries: Vec<&NpaIndexEntry> = Vec::new();
        let mut png_entries: Vec<&NpaIndexEntry> = Vec::new();
        for e in &parsed.entries {
            if e.kind != 2 || e.stored < 80 {
                continue;
            }
            if raw_name_ends_with_ascii_ci(&e.raw_name, b".ogg") {
                ogg_entries.push(e);
            } else if raw_name_ends_with_ascii_ci(&e.raw_name, b".png") {
                png_entries.push(e);
            }
        }
        ogg_entries.sort_by_key(|e| e.offset);
        png_entries.sort_by_key(|e| e.offset);

        // Build contiguous reading order: prefer OGG first (or PNG if no OGG).
        // Promote up to 2 odd-length entries first so mod-2 `dk` vs `dk^0x80`
        // degeneracies resolve immediately without needing `system.ini`.
        let mut ordered: Vec<(&NpaIndexEntry, &'static [(usize, u8)])> = Vec::new();
        for (list, known) in [(ogg_entries, OGG_KNOWN), (png_entries, PNG_KNOWN)] {
            let mut odd_promoted = 0usize;
            let mut rest = Vec::with_capacity(list.len());
            for e in list {
                if odd_promoted < 2 && (e.raw_name.len() & 1) == 1 && (e.orig & 1) == 1 {
                    ordered.push((e, known));
                    odd_promoted += 1;
                } else {
                    rest.push(e);
                }
            }
            for e in rest {
                ordered.push((e, known));
            }
        }

        let mut taken = 0usize;
        for chunk in ordered.chunks(BATCH_SIZE) {
            if taken >= MAX_PER_ARCHIVE || candidates.is_empty() {
                break;
            }
            for &(e, known) in chunk {
                if taken >= MAX_PER_ARCHIVE || candidates.is_empty() {
                    break;
                }
                let mut head = [0u8; 80];
                if read_exact_at(reader, e.offset, &mut head).is_err() {
                    continue;
                }
                taken += 1;
                sampled_any = true;
                let name_sum = e.raw_name.iter().map(|&b| u32::from(b)).sum();
                let sample = Sample {
                    k1: parsed.k1,
                    k2: parsed.k2,
                    name_sum,
                    name_len: e.raw_name.len() as u32,
                    orig: e.orig as u32,
                    head,
                    known,
                };
                apply_sample(&mut candidates, &sample);
                if candidates.len() == 1 && candidates[0].filled == 256 {
                    break;
                }
            }
            if candidates.len() == 1 && candidates[0].filled == 256 {
                break;
            }
        }
        if candidates.len() == 1 && candidates[0].filled == 256 {
            break;
        }
    }

    if !sampled_any {
        return Ok(ExtractedArchiveKeys::default());
    }

    let mut winners: Vec<(u8, [u8; 256])> = candidates
        .into_iter()
        .filter(|c| c.filled == 256)
        .map(|c| (c.dk, std::array::from_fn(|i| c.e_map[i].unwrap())))
        .collect();

    if winners.is_empty() {
        return Ok(ExtractedArchiveKeys::default());
    }

    // Lazily read & check `system.ini` only if >1 candidate survived (e.g. every
    // sampled media filename had even length -> mod-2 `dk` vs `dk ^ 0x80` tie).
    if winners.len() > 1 {
        if system_ini_loc.is_none() {
            for &reader in archives {
                let Some(parsed) = parse_npa_index_reader(reader)? else {
                    continue;
                };
                if !parsed.encrypted {
                    continue;
                }
                for e in &parsed.entries {
                    if e.kind == 2
                        && e.stored > 0
                        && e.stored <= 256 * 1024
                        && e.raw_name.eq_ignore_ascii_case(b"system.ini")
                    {
                        system_ini_loc = Some((
                            reader,
                            parsed.k1,
                            parsed.k2,
                            e.raw_name.clone(),
                            e.offset,
                            e.stored,
                            e.orig,
                            parsed.compressed,
                        ));
                        break;
                    }
                }
                if system_ini_loc.is_some() {
                    break;
                }
            }
        }
        if let Some((reader, k1, k2, raw_name, offset, stored, orig, compressed)) = system_ini_loc {
            let mut raw_buf = vec![0u8; stored as usize];
            if read_exact_at(reader, offset, &mut raw_buf).is_ok() {
                let name_sum: u32 = raw_name.iter().map(|&b| u32::from(b)).sum();
                winners.retain(|&(dk_byte, e_table)| {
                    let mut buf = raw_buf.clone();
                    let k = (u32::from(dk_byte)
                        .wrapping_sub(name_sum)
                        .wrapping_mul(raw_name.len() as u32)
                        .wrapping_add(k1.wrapping_mul(k2))
                        .wrapping_mul(orig as u32)
                        & 0xff) as u8;
                    for (p, b) in buf.iter_mut().take(0x1000 + raw_name.len()).enumerate() {
                        *b = e_table[*b as usize].wrapping_sub(k).wrapping_sub(p as u8);
                    }
                    let plain = if compressed {
                        let input: Arc<dyn AssetReader> =
                            Arc::new(crysirror_core::service::MemoryAssetReader(Arc::from(buf)));
                        let mut spec = crysirror_resource::TransformSpec::new("zlib");
                        spec.expected_size = Some(orig);
                        let ctx =
                            crysirror_resource::DecodeContext::new(crysirror_core::state::ClientId(0));
                        let Ok(decoded) = crysirror_resource::TransformRegistry::default().apply(
                            &spec,
                            input,
                            &serde_json::Value::Null,
                            &ctx,
                        ) else {
                            return false;
                        };
                        match crysirror_resource::read_all(decoded.as_ref(), orig) {
                            Ok(p) => p,
                            Err(_) => return false,
                        }
                    } else {
                        buf
                    };
                    plain.contains(&b'[') && plain.contains(&b'=')
                });
            }
        }
    }

    if winners.len() != 1 {
        return Ok(ExtractedArchiveKeys::default());
    }
    let (dk_byte, e_table) = winners.pop().unwrap();

    // Prefer direct 1-round table for NPF unless only complement cube root exists;
    // `native_file.rs` also tries `unique_complement_cube_root` automatically.
    Ok(ExtractedArchiveKeys {
        npa_permutation: Some(e_table),
        npa_data_key: Some(u32::from(dk_byte)),
        npa_name_key: None,
        npf_permutation: Some(e_table),
        npk2_aes_key: None,
        npa_sg_key: None,
        rounds: None,
        inverted_not: false,
    })
}

/// Combined two-tier generic key extraction: tries Tier 1 across candidate PE readers
/// first, then falls back to Tier 2 known-header solver across candidate NPA archives.
pub fn extract_npa_keys(
    pe_readers: &[&dyn AssetReader],
    npa_readers: &[&dyn AssetReader],
) -> Result<ExtractedArchiveKeys> {
    for &pe in pe_readers {
        let keys = extract_from_pe_reader(pe)?;
        if keys.has_npa_keys() {
            return Ok(keys);
        }
    }
    solve_from_npa_readers(npa_readers)
}

/// Parsed fields from N2System `system.ini` (supports mixed-encoding SJIS headers + GBK values).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SystemIniInfo {
    pub start_script: Option<String>,
    pub voice_path: Option<String>,
    pub canvas: Option<[u32; 2]>,
    pub font_face: Option<String>,
    pub title: Option<String>,
    pub entries: BTreeMap<(String, String), String>,
}

fn decode_ini_fragment(raw: &[u8], prefer_gbk: bool) -> String {
    if let Ok(s) = std::str::from_utf8(raw) {
        return s.to_owned();
    }
    if prefer_gbk {
        if let Some(s) = encoding_rs::GB18030.decode_without_bom_handling_and_without_replacement(raw)
        {
            return s.into_owned();
        }
    }
    if let Some(s) = encoding_rs::SHIFT_JIS.decode_without_bom_handling_and_without_replacement(raw)
    {
        return s.into_owned();
    }
    encoding_rs::GB18030.decode_without_bom_handling(raw).0.into_owned()
}

/// Parses raw N2System `system.ini` bytes tolerating mixed encodings (Shift-JIS section
/// headers paired with GBK or UTF-8 values).
pub fn parse_system_ini(bytes: &[u8]) -> SystemIniInfo {
    let mut info = SystemIniInfo::default();
    let mut section = String::new();
    let mut width: Option<u32> = None;
    let mut height: Option<u32> = None;
    let mut seen_sections: BTreeSet<String> = BTreeSet::new();

    for raw_line in bytes.split(|&b| b == b'\n') {
        let raw_line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        let trimmed = trim_ascii_bytes(raw_line);
        if trimmed.is_empty() || trimmed.starts_with(b";") || trimmed.starts_with(b"//") {
            continue;
        }
        if trimmed.starts_with(b"[") && trimmed.ends_with(b"]") && trimmed.len() >= 2 {
            let inner = &trimmed[1..trimmed.len() - 1];
            // Section headers in N2System system.ini are standard Japanese Shift-JIS
            // (`[スクリプト]`, `[ボイス]`, `[ウィンドウ]`, `[フォント]`) even in CN fan patches.
            section = decode_ini_fragment(inner, false);
            seen_sections.insert(section.clone());
            continue;
        }
        let Some(eq) = trimmed.iter().position(|&b| b == b'=') else {
            continue;
        };
        let key = decode_ini_fragment(trim_ascii_bytes(&trimmed[..eq]), false)
            .to_ascii_lowercase();
        let val_bytes = trim_ascii_bytes(&trimmed[eq + 1..]);
        let val_gbk = decode_ini_fragment(val_bytes, true);
        let val_sjis = decode_ini_fragment(val_bytes, false);
        info.entries
            .insert((section.clone(), key.clone()), val_gbk.clone());

        let is_script_sec = section == "スクリプト" || section.eq_ignore_ascii_case("script");
        let is_voice_sec = section == "ボイス" || section.eq_ignore_ascii_case("voice");
        let is_window_sec = section == "ウィンドウ" || section.eq_ignore_ascii_case("window");
        let is_font_sec = section == "フォント" || section.eq_ignore_ascii_case("font");

        if is_script_sec && key == "start" && !val_sjis.is_empty() {
            info.start_script = Some(val_sjis.replace('\\', "/"));
        } else if is_voice_sec && key == "path" && !val_sjis.is_empty() {
            let mut vp = val_sjis.replace('\\', "/");
            if !vp.ends_with('/') {
                vp.push('/');
            }
            info.voice_path = Some(vp);
        } else if is_window_sec {
            match key.as_str() {
                "width" => width = val_sjis.parse().ok(),
                "height" => height = val_sjis.parse().ok(),
                "title" | "caption" if !val_gbk.is_empty() => info.title = Some(val_gbk),
                _ => {}
            }
        } else if is_font_sec && key == "face" && !val_gbk.is_empty() {
            info.font_face = Some(val_gbk);
        }
    }
    if let (Some(w), Some(h)) = (width, height)
        && (1..=16384).contains(&w)
        && (1..=16384).contains(&h)
    {
        info.canvas = Some([w, h]);
    }
    let _ = seen_sections;
    info
}

/// Infer the authored canvas resolution from a parsed startup `.nss` script
/// when `system.ini` omits `[ウィンドウ] width/height` (standard for newer
/// 16:9 N2System titles such as `0_boot.nss`).
///
/// Votes on full-screen `CreateColor` / `CreateWindow` dimensions (`>= 640x360`,
/// `<= 8192x8192`), preferring `(0, 0)` origin calls.
pub fn infer_canvas_from_source(source: &crate::source::Source) -> Option<[u32; 2]> {
    use crate::{
        source::{Expr, Statement},
        value::Value,
    };
    fn visit(body: &[Statement], votes: &mut BTreeMap<[u32; 2], usize>) {
        for stmt in body {
            match stmt {
                Statement::Eval(Expr::Call(name, args))
                    if name.eq_ignore_ascii_case("CreateColor")
                        || name.eq_ignore_ascii_case("CreateWindow") =>
                {
                    if let (
                        Some(Expr::Literal(Value::Number(w))),
                        Some(Expr::Literal(Value::Number(h))),
                    ) = (args.get(4), args.get(5))
                        && *w >= 640.0
                        && *w <= 8192.0
                        && *h >= 360.0
                        && *h <= 8192.0
                    {
                        let origin_zero = matches!(
                            (args.get(2), args.get(3)),
                            (
                                Some(Expr::Literal(Value::Number(x))),
                                Some(Expr::Literal(Value::Number(y))),
                            ) if *x == 0.0 && *y == 0.0
                        );
                        let weight = if name.eq_ignore_ascii_case("CreateColor") {
                            if origin_zero { 2 } else { 1 }
                        } else if origin_zero {
                            1
                        } else {
                            0
                        };
                        if weight > 0 {
                            *votes.entry([*w as u32, *h as u32]).or_default() += weight;
                        }
                    }
                }
                Statement::Block(b) | Statement::Case(_, b) => visit(b, votes),
                Statement::If(_, yes, no) => {
                    visit(std::slice::from_ref(yes.as_ref()), votes);
                    if let Some(no) = no {
                        visit(std::slice::from_ref(no.as_ref()), votes);
                    }
                }
                Statement::While(_, b) => visit(std::slice::from_ref(b.as_ref()), votes),
                Statement::Select(cases) => {
                    for (_, b) in cases {
                        visit(b, votes);
                    }
                }
                _ => {}
            }
        }
    }
    let mut votes = BTreeMap::new();
    for routine in &source.routines {
        visit(&routine.body, &mut votes);
    }
    votes
        .into_iter()
        .max_by_key(|(_, count)| *count)
        .map(|(size, _)| size)
}

fn trim_ascii_bytes(mut s: &[u8]) -> &[u8] {
    while let Some(&first) = s.first() {
        if first.is_ascii_whitespace() {
            s = &s[1..];
        } else {
            break;
        }
    }
    while let Some(&last) = s.last() {
        if last.is_ascii_whitespace() {
            s = &s[..s.len() - 1];
        } else {
            break;
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crysirror_core::service::MemoryAssetReader;

    fn build_synthetic_pe(rounds: u8, do_not: bool, data_key: u32, overlay: bool) -> (Vec<u8>, [u8; 256], [u8; 256]) {
        let mut f_table = [0u8; 256];
        for (i, slot) in f_table.iter_mut().enumerate() {
            *slot = (i as u8).wrapping_mul(5).wrapping_add(11);
        }
        let mut d_table = [0u8; 256];
        for (i, &v) in f_table.iter().enumerate() {
            d_table[v as usize] = i as u8;
        }
        let mut e_table = [0u8; 256];
        for x in 0..256usize {
            let mut v = x as u8;
            for _ in 0..rounds {
                v = d_table[v as usize];
            }
            if do_not {
                v = !v;
            }
            e_table[x] = v;
        }

        let image_base = 0x0040_0000u32;
        let text_va = image_base + 0x1000;
        let data_va = image_base + 0x2000;
        let bss_va = image_base + 0x3000;
        let f_va = data_va;
        let d_va = bss_va;

        let mut pe = vec![0u8; 0x1400];
        pe[0..4].copy_from_slice(b"MZ\x90\x00");
        pe[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes());
        pe[0x80..0x84].copy_from_slice(b"PE\0\0");
        pe[0x84..0x86].copy_from_slice(&0x14cu16.to_le_bytes()); // i386
        pe[0x86..0x88].copy_from_slice(&2u16.to_le_bytes()); // 2 sections
        pe[0x94..0x96].copy_from_slice(&0xe0u16.to_le_bytes()); // opt header size
        let opt = 0x80 + 24;
        pe[opt + 28..opt + 32].copy_from_slice(&image_base.to_le_bytes());
        let sec = opt + 0xe0;
        // .text at raw 0x400, size 0x800, rva 0x1000
        pe[sec..sec + 5].copy_from_slice(b".text");
        pe[sec + 8..sec + 12].copy_from_slice(&0x800u32.to_le_bytes());
        pe[sec + 12..sec + 16].copy_from_slice(&0x1000u32.to_le_bytes());
        pe[sec + 16..sec + 20].copy_from_slice(&0x800u32.to_le_bytes());
        pe[sec + 20..sec + 24].copy_from_slice(&0x400u32.to_le_bytes());
        // .data at raw 0xc00, size 0x400, rva 0x2000
        let sec2 = sec + 40;
        pe[sec2..sec2 + 5].copy_from_slice(b".data");
        pe[sec2 + 8..sec2 + 12].copy_from_slice(&0x400u32.to_le_bytes());
        pe[sec2 + 12..sec2 + 16].copy_from_slice(&0x2000u32.to_le_bytes());
        pe[sec2 + 16..sec2 + 20].copy_from_slice(&0x400u32.to_le_bytes());
        pe[sec2 + 20..sec2 + 24].copy_from_slice(&0xc00u32.to_le_bytes());

        // Write F table in .data
        pe[0xc00..0xd00].copy_from_slice(&f_table);

        // Emit synthetic .text patterns at 0x400
        let mut t = Vec::new();
        // Pattern 1
        t.extend_from_slice(b"\x0f\xb6\x91");
        t.extend_from_slice(&f_va.to_le_bytes());
        t.extend_from_slice(&[0x90; 8]);
        t.extend_from_slice(b"\x3d\x00\x01\x00\x00");
        t.extend_from_slice(&[0x90; 4]);
        t.extend_from_slice(b"\x88\x88");
        t.extend_from_slice(&d_va.to_le_bytes());
        // Pattern 2
        t.extend_from_slice(b"\x0f\xb6\x14\x38");
        for _ in 0..rounds {
            t.extend_from_slice(b"\x0f\xb6\x92");
            t.extend_from_slice(&d_va.to_le_bytes());
        }
        if do_not {
            t.extend_from_slice(b"\xf6\xd2");
        }
        t.extend_from_slice(b"\x2a\xd3\x2a\xd0");
        // Pattern 3: call helper at offset 0x200
        let call_pos = t.len();
        let target_pos = 0x200usize;
        let rel = (target_pos as i32) - (call_pos as i32 + 5);
        t.push(0xe8);
        t.extend_from_slice(&rel.to_le_bytes());
        t.extend_from_slice(b"\x81\xc2\x00\x10\x00\x00");
        t.resize(target_pos, 0x90);
        t.push(0xba);
        t.extend_from_slice(&data_key.to_le_bytes());
        t.extend_from_slice(b"\x2b\xd0\x0f\xaf\xc2\xc3");
        let _ = text_va;
        pe[0x400..0x400 + t.len()].copy_from_slice(&t);

        if overlay {
            let mut stub = vec![0u8; 0x1800];
            stub[0..4].copy_from_slice(b"MZ\x90\x00");
            stub.extend_from_slice(&pe);
            (stub, e_table, d_table)
        } else {
            (pe, e_table, d_table)
        }
    }

    #[test]
    fn tier1_extracts_1round_3round_not_and_overlay_pe() {
        for (rounds, do_not, dk, overlay) in [
            (1, false, 0x8765_4321, false),
            (3, true, 0x1234_5678, false),
            (1, false, 0x2010_1118, true),
        ] {
            let (pe, expected_e, expected_d) = build_synthetic_pe(rounds, do_not, dk, overlay);
            let reader = MemoryAssetReader(Arc::from(pe));
            let keys = extract_from_pe_reader(&reader).expect("tier 1 extract");
            assert_eq!(keys.npa_permutation, Some(expected_e));
            assert_eq!(keys.npf_permutation, Some(expected_d));
            assert_eq!(keys.npa_data_key, Some(dk));
            assert_eq!(keys.rounds, Some(rounds));
            assert_eq!(keys.inverted_not, do_not);
        }
    }

    #[test]
    fn tier2_solves_full_permutation_and_dk_byte_from_ogg_headers() {
        let mut e_table = [0u8; 256];
        for (i, slot) in e_table.iter_mut().enumerate() {
            *slot = (i as u8).wrapping_mul(17).wrapping_add(53);
        }
        let mut inv_e = [0u8; 256];
        for (i, &v) in e_table.iter().enumerate() {
            inv_e[v as usize] = i as u8;
        }
        let k1 = 0x1122_3344u32;
        let k2 = 0x0000_0007u32;
        let dk_byte = 0x5au8;
        let nk = k1.wrapping_mul(k2);

        let mut table = Vec::new();
        let mut payloads = Vec::new();
        let count = 160usize;
        for i in 0..count {
            let name = if i % 2 == 0 {
                format!("se_{i:03}.ogg").into_bytes()
            } else {
                format!("s_{i:03}.ogg").into_bytes()
            };
            let orig = 80 + i as u32;
            let mut plain = vec![0u8; orig as usize];
            for &(pos, val) in OGG_KNOWN {
                plain[pos] = val;
            }
            let name_sum: u32 = name.iter().map(|&b| u32::from(b)).sum();
            let k = (u32::from(dk_byte)
                .wrapping_sub(name_sum)
                .wrapping_mul(name.len() as u32)
                .wrapping_add(nk)
                .wrapping_mul(orig)
                & 0xff) as u8;
            let mut enc = plain.clone();
            for (p, b) in enc.iter_mut().enumerate() {
                *b = inv_e[b.wrapping_add(k).wrapping_add(p as u8) as usize];
            }
            let enc_name: Vec<u8> = name
                .iter()
                .enumerate()
                .map(|(j, &b)| {
                    let key = (j as u32)
                        .wrapping_mul(0xfc)
                        .wrapping_sub(nk >> 24)
                        .wrapping_sub(nk >> 16)
                        .wrapping_sub(nk >> 8)
                        .wrapping_sub(nk & 255)
                        .wrapping_sub((i >> 24) as u32)
                        .wrapping_sub((i >> 16) as u32)
                        .wrapping_sub((i >> 8) as u32)
                        .wrapping_sub(i as u32);
                    b.wrapping_sub(key as u8)
                })
                .collect();
            table.extend_from_slice(&(enc_name.len() as u32).to_le_bytes());
            table.extend_from_slice(&enc_name);
            table.push(2);
            table.extend_from_slice(&(i as u32).to_le_bytes());
            table.extend_from_slice(&(payloads.len() as u32).to_le_bytes());
            table.extend_from_slice(&(enc.len() as u32).to_le_bytes());
            table.extend_from_slice(&orig.to_le_bytes());
            payloads.extend_from_slice(&enc);
        }

        let mut npa = Vec::new();
        npa.extend_from_slice(b"NPA\x01\0\0\0");
        npa.extend_from_slice(&k1.to_le_bytes());
        npa.extend_from_slice(&k2.to_le_bytes());
        npa.push(0); // uncompressed
        npa.push(1); // encrypted
        npa.extend_from_slice(&(count as u32).to_le_bytes());
        npa.extend_from_slice(&0u32.to_le_bytes());
        npa.extend_from_slice(&(count as u32).to_le_bytes());
        npa.extend_from_slice(&0u32.to_le_bytes());
        npa.extend_from_slice(&0u32.to_le_bytes());
        npa.extend_from_slice(&(table.len() as u32).to_le_bytes());
        npa.extend_from_slice(&table);
        npa.extend_from_slice(&payloads);

        let reader = MemoryAssetReader(Arc::from(npa));
        let solved = solve_from_npa_readers(&[&reader]).expect("tier 2 solve");
        assert_eq!(solved.npa_data_key, Some(u32::from(dk_byte)));
        assert_eq!(solved.npa_permutation, Some(e_table));
    }

    #[test]
    fn parses_mixed_sjis_header_and_gbk_value_system_ini() {
        let mut raw = Vec::new();
        let (h1, _, _) = encoding_rs::SHIFT_JIS.encode("[スクリプト]\r\nstart=nss/0_boot.nss\r\n");
        let (h2, _, _) = encoding_rs::SHIFT_JIS.encode("[ボイス]\r\npath=voice\r\n[フォント]\r\nface=");
        let (v2, _, _) = encoding_rs::GB18030.encode("黑体\r\n");
        let (h3, _, _) = encoding_rs::SHIFT_JIS.encode("[ウィンドウ]\r\nwidth=1024\r\nheight=576\r\ntitle=");
        let (v3, _, _) = encoding_rs::GB18030.encode("测试标题\r\n");
        raw.extend_from_slice(&h1);
        raw.extend_from_slice(&h2);
        raw.extend_from_slice(&v2);
        raw.extend_from_slice(&h3);
        raw.extend_from_slice(&v3);

        let parsed = parse_system_ini(&raw);
        assert_eq!(parsed.start_script.as_deref(), Some("nss/0_boot.nss"));
        assert_eq!(parsed.voice_path.as_deref(), Some("voice/"));
        assert_eq!(parsed.canvas, Some([1024, 576]));
        assert_eq!(parsed.font_face.as_deref(), Some("黑体"));
        assert_eq!(parsed.title.as_deref(), Some("测试标题"));
    }
}

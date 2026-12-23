//! Zero-dependency pure-Rust ISO/IEC 18004 QR Code encoder (Byte mode, ECC Level L,
//! Versions 1..=25) for rendering `sbpair2:` pairing codes in Settings (`WO-130`).

/// Standard 4-module white quiet zone required by ISO/IEC 18004 around every QR symbol.
pub const QR_QUIET_ZONE_MODULES: usize = 4;

/// Encoded QR Code square matrix (`true` = dark module, `false` = light module).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QrCode {
    version: u8,
    size: usize,
    modules: Vec<bool>,
}

impl QrCode {
    /// Encodes arbitrary UTF-8 / binary bytes into the smallest ISO/IEC 18004 QR Code
    /// (Version 1..=25, ECC Level L, Byte mode) that fits `data`.
    pub fn encode(data: &[u8]) -> Result<Self, String> {
        let spec = select_version_l(data.len())?;
        let codewords = build_final_codewords(spec, data);
        let size = 21 + 4 * (spec.version as usize - 1);

        let mut base = vec![false; size * size];
        let mut is_function = vec![false; size * size];

        draw_function_patterns(spec.version, size, &mut base, &mut is_function);
        draw_codewords(&codewords, size, &mut base, &is_function);

        let mut best_mask = 0u8;
        let mut best_penalty = u32::MAX;
        let mut best_modules = Vec::new();

        for mask in 0u8..8u8 {
            let mut candidate = base.clone();
            apply_mask(mask, size, &mut candidate, &is_function);
            draw_format_bits(mask, size, &mut candidate);
            let penalty = compute_penalty_score(size, &candidate);
            if penalty < best_penalty {
                best_penalty = penalty;
                best_mask = mask;
                best_modules = candidate;
            }
        }
        let _ = best_mask;

        Ok(Self {
            version: spec.version,
            size,
            modules: best_modules,
        })
    }

    /// QR Code version (`1..=25`).
    pub const fn version(&self) -> u8 {
        self.version
    }

    /// Matrix width and height in modules (`21 + 4 * (version - 1)`).
    pub const fn size(&self) -> usize {
        self.size
    }

    /// Returns `true` if the module at `(x, y)` is dark (`0 <= x, y < size`).
    #[inline]
    pub fn get(&self, x: usize, y: usize) -> bool {
        self.modules[y * self.size + x]
    }
}

#[derive(Clone, Copy)]
struct VersionSpecL {
    version: u8,
    total_data_cw: usize,
    ec_per_block: usize,
    g1_blocks: usize,
    g1_data_cw: usize,
    g2_blocks: usize,
    g2_data_cw: usize,
}

/// ISO/IEC 18004 Table 9 parameters for ECC Level L, Versions 1..=25 (up to 1,273 raw bytes).
const VERSION_SPECS_L: [VersionSpecL; 25] = [
    VersionSpecL { version: 1, total_data_cw: 19, ec_per_block: 7, g1_blocks: 1, g1_data_cw: 19, g2_blocks: 0, g2_data_cw: 0 },
    VersionSpecL { version: 2, total_data_cw: 34, ec_per_block: 10, g1_blocks: 1, g1_data_cw: 34, g2_blocks: 0, g2_data_cw: 0 },
    VersionSpecL { version: 3, total_data_cw: 55, ec_per_block: 15, g1_blocks: 1, g1_data_cw: 55, g2_blocks: 0, g2_data_cw: 0 },
    VersionSpecL { version: 4, total_data_cw: 80, ec_per_block: 20, g1_blocks: 1, g1_data_cw: 80, g2_blocks: 0, g2_data_cw: 0 },
    VersionSpecL { version: 5, total_data_cw: 108, ec_per_block: 26, g1_blocks: 1, g1_data_cw: 108, g2_blocks: 0, g2_data_cw: 0 },
    VersionSpecL { version: 6, total_data_cw: 136, ec_per_block: 18, g1_blocks: 2, g1_data_cw: 68, g2_blocks: 0, g2_data_cw: 0 },
    VersionSpecL { version: 7, total_data_cw: 156, ec_per_block: 20, g1_blocks: 2, g1_data_cw: 78, g2_blocks: 0, g2_data_cw: 0 },
    VersionSpecL { version: 8, total_data_cw: 194, ec_per_block: 24, g1_blocks: 2, g1_data_cw: 97, g2_blocks: 0, g2_data_cw: 0 },
    VersionSpecL { version: 9, total_data_cw: 232, ec_per_block: 30, g1_blocks: 2, g1_data_cw: 116, g2_blocks: 0, g2_data_cw: 0 },
    VersionSpecL { version: 10, total_data_cw: 274, ec_per_block: 18, g1_blocks: 2, g1_data_cw: 68, g2_blocks: 2, g2_data_cw: 69 },
    VersionSpecL { version: 11, total_data_cw: 324, ec_per_block: 20, g1_blocks: 4, g1_data_cw: 81, g2_blocks: 0, g2_data_cw: 0 },
    VersionSpecL { version: 12, total_data_cw: 370, ec_per_block: 24, g1_blocks: 2, g1_data_cw: 92, g2_blocks: 2, g2_data_cw: 93 },
    VersionSpecL { version: 13, total_data_cw: 428, ec_per_block: 26, g1_blocks: 4, g1_data_cw: 107, g2_blocks: 0, g2_data_cw: 0 },
    VersionSpecL { version: 14, total_data_cw: 461, ec_per_block: 30, g1_blocks: 3, g1_data_cw: 115, g2_blocks: 1, g2_data_cw: 116 },
    VersionSpecL { version: 15, total_data_cw: 523, ec_per_block: 22, g1_blocks: 5, g1_data_cw: 87, g2_blocks: 1, g2_data_cw: 88 },
    VersionSpecL { version: 16, total_data_cw: 589, ec_per_block: 24, g1_blocks: 5, g1_data_cw: 98, g2_blocks: 1, g2_data_cw: 99 },
    VersionSpecL { version: 17, total_data_cw: 647, ec_per_block: 28, g1_blocks: 1, g1_data_cw: 107, g2_blocks: 5, g2_data_cw: 108 },
    VersionSpecL { version: 18, total_data_cw: 721, ec_per_block: 30, g1_blocks: 5, g1_data_cw: 120, g2_blocks: 1, g2_data_cw: 121 },
    VersionSpecL { version: 19, total_data_cw: 795, ec_per_block: 28, g1_blocks: 3, g1_data_cw: 113, g2_blocks: 4, g2_data_cw: 114 },
    VersionSpecL { version: 20, total_data_cw: 861, ec_per_block: 28, g1_blocks: 3, g1_data_cw: 107, g2_blocks: 5, g2_data_cw: 108 },
    VersionSpecL { version: 21, total_data_cw: 932, ec_per_block: 28, g1_blocks: 4, g1_data_cw: 116, g2_blocks: 4, g2_data_cw: 117 },
    VersionSpecL { version: 22, total_data_cw: 1006, ec_per_block: 28, g1_blocks: 2, g1_data_cw: 111, g2_blocks: 7, g2_data_cw: 112 },
    VersionSpecL { version: 23, total_data_cw: 1094, ec_per_block: 30, g1_blocks: 4, g1_data_cw: 121, g2_blocks: 5, g2_data_cw: 122 },
    VersionSpecL { version: 24, total_data_cw: 1174, ec_per_block: 30, g1_blocks: 6, g1_data_cw: 117, g2_blocks: 4, g2_data_cw: 118 },
    VersionSpecL { version: 25, total_data_cw: 1276, ec_per_block: 26, g1_blocks: 8, g1_data_cw: 106, g2_blocks: 4, g2_data_cw: 107 },
];

fn alignment_pattern_positions(version: u8) -> &'static [usize] {
    match version {
        1 => &[],
        2 => &[6, 18],
        3 => &[6, 22],
        4 => &[6, 26],
        5 => &[6, 30],
        6 => &[6, 34],
        7 => &[6, 22, 38],
        8 => &[6, 24, 42],
        9 => &[6, 26, 46],
        10 => &[6, 28, 50],
        11 => &[6, 30, 54],
        12 => &[6, 32, 58],
        13 => &[6, 34, 62],
        14 => &[6, 26, 46, 66],
        15 => &[6, 26, 48, 70],
        16 => &[6, 26, 50, 74],
        17 => &[6, 30, 54, 78],
        18 => &[6, 30, 56, 82],
        19 => &[6, 30, 58, 86],
        20 => &[6, 34, 62, 90],
        21 => &[6, 28, 50, 72, 94],
        22 => &[6, 26, 50, 74, 98],
        23 => &[6, 30, 54, 78, 102],
        24 => &[6, 28, 54, 80, 106],
        25 => &[6, 32, 58, 84, 110],
        _ => &[],
    }
}

fn select_version_l(data_len: usize) -> Result<VersionSpecL, String> {
    for spec in VERSION_SPECS_L {
        let count_bits = if spec.version <= 9 { 8 } else { 16 };
        let needed_bits = 4 + count_bits + data_len * 8;
        if needed_bits <= spec.total_data_cw * 8 {
            return Ok(spec);
        }
    }
    Err(format!(
        "QR payload too large ({data_len} bytes exceeds Version 25 ECC-L capacity)"
    ))
}

struct BitBuffer {
    bits: Vec<bool>,
}

impl BitBuffer {
    fn new() -> Self {
        Self { bits: Vec::new() }
    }

    fn push_bits(&mut self, value: u32, len: usize) {
        for i in (0..len).rev() {
            self.bits.push(((value >> i) & 1) != 0);
        }
    }

    fn into_bytes(self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.bits.len().div_ceil(8));
        for chunk in self.bits.chunks(8) {
            let mut byte = 0u8;
            for (idx, &bit) in chunk.iter().enumerate() {
                if bit {
                    byte |= 1 << (7 - idx);
                }
            }
            out.push(byte);
        }
        out
    }
}

fn build_final_codewords(spec: VersionSpecL, data: &[u8]) -> Vec<u8> {
    let mut buf = BitBuffer::new();
    // Byte mode indicator: 0100
    buf.push_bits(0b0100, 4);
    let count_bits = if spec.version <= 9 { 8 } else { 16 };
    buf.push_bits(data.len() as u32, count_bits);
    for &b in data {
        buf.push_bits(b as u32, 8);
    }

    let capacity_bits = spec.total_data_cw * 8;
    let terminator = (capacity_bits - buf.bits.len()).min(4);
    buf.push_bits(0, terminator);
    let pad_bits = (8 - (buf.bits.len() % 8)) % 8;
    buf.push_bits(0, pad_bits);

    let mut data_cw = buf.into_bytes();
    let pad_bytes = [0xECu8, 0x11u8];
    let mut pad_idx = 0;
    while data_cw.len() < spec.total_data_cw {
        data_cw.push(pad_bytes[pad_idx & 1]);
        pad_idx += 1;
    }

    let generator = rs_generator_poly(spec.ec_per_block);
    let total_blocks = spec.g1_blocks + spec.g2_blocks;
    let mut data_blocks: Vec<&[u8]> = Vec::with_capacity(total_blocks);
    let mut ec_blocks: Vec<Vec<u8>> = Vec::with_capacity(total_blocks);
    let mut offset = 0usize;

    for _ in 0..spec.g1_blocks {
        let slice = &data_cw[offset..offset + spec.g1_data_cw];
        offset += spec.g1_data_cw;
        ec_blocks.push(rs_compute_remainder(slice, &generator));
        data_blocks.push(slice);
    }
    for _ in 0..spec.g2_blocks {
        let slice = &data_cw[offset..offset + spec.g2_data_cw];
        offset += spec.g2_data_cw;
        ec_blocks.push(rs_compute_remainder(slice, &generator));
        data_blocks.push(slice);
    }

    let max_data_cw = spec.g1_data_cw.max(spec.g2_data_cw);
    let mut result = Vec::with_capacity(spec.total_data_cw + total_blocks * spec.ec_per_block);
    for i in 0..max_data_cw {
        for block in &data_blocks {
            if i < block.len() {
                result.push(block[i]);
            }
        }
    }
    for i in 0..spec.ec_per_block {
        for block in &ec_blocks {
            result.push(block[i]);
        }
    }
    result
}

/// GF(256) multiplication with primitive polynomial `x^8 + x^4 + x^3 + x^2 + 1` (`0x11D`).
fn gf_mul(mut x: u8, mut y: u8) -> u8 {
    let mut acc = 0u8;
    for _ in 0..8 {
        if (y & 1) != 0 {
            acc ^= x;
        }
        let hi = (x & 0x80) != 0;
        x <<= 1;
        if hi {
            x ^= 0x1D;
        }
        y >>= 1;
    }
    acc
}

fn rs_generator_poly(degree: usize) -> Vec<u8> {
    let mut coeffs = vec![0u8; degree];
    coeffs[degree - 1] = 1;
    let mut root = 1u8;
    for _ in 0..degree {
        for j in 0..degree {
            coeffs[j] = gf_mul(coeffs[j], root);
            if j + 1 < degree {
                coeffs[j] ^= coeffs[j + 1];
            }
        }
        root = gf_mul(root, 0x02);
    }
    coeffs
}

fn rs_compute_remainder(data: &[u8], generator: &[u8]) -> Vec<u8> {
    let degree = generator.len();
    let mut rem = vec![0u8; degree];
    for &byte in data {
        let factor = byte ^ rem[0];
        rem.copy_within(1..degree, 0);
        rem[degree - 1] = 0;
        for j in 0..degree {
            rem[j] ^= gf_mul(generator[j], factor);
        }
    }
    rem
}

fn set_function(
    x: usize,
    y: usize,
    dark: bool,
    size: usize,
    modules: &mut [bool],
    is_function: &mut [bool],
) {
    let idx = y * size + x;
    modules[idx] = dark;
    is_function[idx] = true;
}

fn draw_finder_pattern(
    cx: isize,
    cy: isize,
    size: usize,
    modules: &mut [bool],
    is_function: &mut [bool],
) {
    for dy in -4..=4 {
        for dx in -4..=4 {
            let x = cx + dx;
            let y = cy + dy;
            if x >= 0 && y >= 0 && (x as usize) < size && (y as usize) < size {
                let dist = dx.abs().max(dy.abs());
                let dark = dist != 2 && dist != 4;
                set_function(x as usize, y as usize, dark, size, modules, is_function);
            }
        }
    }
}

fn draw_alignment_pattern(
    cx: usize,
    cy: usize,
    size: usize,
    modules: &mut [bool],
    is_function: &mut [bool],
) {
    for dy in -2isize..=2 {
        for dx in -2isize..=2 {
            let x = (cx as isize + dx) as usize;
            let y = (cy as isize + dy) as usize;
            let dist = dx.abs().max(dy.abs());
            let dark = dist != 1;
            set_function(x, y, dark, size, modules, is_function);
        }
    }
}

fn draw_function_patterns(
    version: u8,
    size: usize,
    modules: &mut [bool],
    is_function: &mut [bool],
) {
    // Timing patterns (row 6 and col 6).
    for i in 0..size {
        set_function(6, i, i % 2 == 0, size, modules, is_function);
        set_function(i, 6, i % 2 == 0, size, modules, is_function);
    }

    // Three 7x7 finder patterns + 1-module white separators.
    draw_finder_pattern(3, 3, size, modules, is_function);
    draw_finder_pattern(size as isize - 4, 3, size, modules, is_function);
    draw_finder_pattern(3, size as isize - 4, size, modules, is_function);

    // Alignment patterns (skip corners occupied by finder patterns).
    let positions = alignment_pattern_positions(version);
    let n = positions.len();
    for (i, &py) in positions.iter().enumerate() {
        for (j, &px) in positions.iter().enumerate() {
            let is_finder_corner =
                (i == 0 && j == 0) || (i == 0 && j + 1 == n) || (i + 1 == n && j == 0);
            if !is_finder_corner {
                draw_alignment_pattern(px, py, size, modules, is_function);
            }
        }
    }

    // Reserve format information strips + fixed dark module at (8, size - 8).
    for i in 0..=5 {
        set_function(8, i, false, size, modules, is_function);
    }
    set_function(8, 7, false, size, modules, is_function);
    set_function(8, 8, false, size, modules, is_function);
    set_function(7, 8, false, size, modules, is_function);
    for i in 9..15 {
        set_function(14 - i, 8, false, size, modules, is_function);
    }
    for i in 0..8 {
        set_function(size - 1 - i, 8, false, size, modules, is_function);
    }
    for i in 8..15 {
        set_function(8, size - 15 + i, false, size, modules, is_function);
    }
    set_function(8, size - 8, true, size, modules, is_function);

    // Version information blocks (Versions 7..=25).
    if version >= 7 {
        let mut rem = (version as u32) << 12;
        for i in (0..6).rev() {
            if ((rem >> (i + 12)) & 1) != 0 {
                rem ^= 0x1F25 << i;
            }
        }
        let bits = ((version as u32) << 12) | rem;
        for i in 0..18usize {
            let dark = ((bits >> i) & 1) != 0;
            let a = size - 11 + (i % 3);
            let b = i / 3;
            set_function(b, a, dark, size, modules, is_function);
            set_function(a, b, dark, size, modules, is_function);
        }
    }
}

fn draw_format_bits(mask: u8, size: usize, modules: &mut [bool]) {
    // ECC Level L = 0b01
    let data = (0b01u32 << 3) | (mask as u32);
    let mut rem = data << 10;
    for i in (0..5).rev() {
        if ((rem >> (i + 10)) & 1) != 0 {
            rem ^= 0x537 << i;
        }
    }
    let bits = ((data << 10) | rem) ^ 0x5412;

    for i in 0..=5usize {
        modules[i * size + 8] = ((bits >> i) & 1) != 0;
    }
    modules[7 * size + 8] = ((bits >> 6) & 1) != 0;
    modules[8 * size + 8] = ((bits >> 7) & 1) != 0;
    modules[8 * size + 7] = ((bits >> 8) & 1) != 0;
    for i in 9..15usize {
        modules[8 * size + (14 - i)] = ((bits >> i) & 1) != 0;
    }

    for i in 0..8usize {
        modules[8 * size + (size - 1 - i)] = ((bits >> i) & 1) != 0;
    }
    for i in 8..15usize {
        modules[(size - 15 + i) * size + 8] = ((bits >> i) & 1) != 0;
    }
    modules[(size - 8) * size + 8] = true;
}

fn draw_codewords(codewords: &[u8], size: usize, modules: &mut [bool], is_function: &[bool]) {
    let mut bit_idx = 0usize;
    let total_bits = codewords.len() * 8;
    let mut right = size as isize - 1;
    let mut upward = true;

    while right >= 1 {
        if right == 6 {
            right -= 1;
        }
        for vert in 0..size {
            let y = if upward { size - 1 - vert } else { vert };
            for j in 0..2isize {
                let x = (right - j) as usize;
                let idx = y * size + x;
                if !is_function[idx] {
                    let dark = if bit_idx < total_bits {
                        let byte = codewords[bit_idx >> 3];
                        ((byte >> (7 - (bit_idx & 7))) & 1) != 0
                    } else {
                        false
                    };
                    modules[idx] = dark;
                    bit_idx += 1;
                }
            }
        }
        upward = !upward;
        right -= 2;
    }
}

fn apply_mask(mask: u8, size: usize, modules: &mut [bool], is_function: &[bool]) {
    for y in 0..size {
        for x in 0..size {
            let idx = y * size + x;
            if is_function[idx] {
                continue;
            }
            let invert = match mask {
                0 => (x + y) % 2 == 0,
                1 => y % 2 == 0,
                2 => x % 3 == 0,
                3 => (x + y) % 3 == 0,
                4 => (x / 3 + y / 2) % 2 == 0,
                5 => (x * y) % 2 + (x * y) % 3 == 0,
                6 => ((x * y) % 2 + (x * y) % 3) % 2 == 0,
                7 => ((x + y) % 2 + (x * y) % 3) % 2 == 0,
                _ => false,
            };
            if invert {
                modules[idx] = !modules[idx];
            }
        }
    }
}

fn compute_penalty_score(size: usize, modules: &[bool]) -> u32 {
    let mut penalty = 0u32;

    // Rule 1: adjacent modules in row/column with same color.
    for y in 0..size {
        let mut run_color = modules[y * size];
        let mut run_len = 1u32;
        for x in 1..size {
            let c = modules[y * size + x];
            if c == run_color {
                run_len += 1;
                if run_len == 5 {
                    penalty += 3;
                } else if run_len > 5 {
                    penalty += 1;
                }
            } else {
                run_color = c;
                run_len = 1;
            }
        }
    }
    for x in 0..size {
        let mut run_color = modules[x];
        let mut run_len = 1u32;
        for y in 1..size {
            let c = modules[y * size + x];
            if c == run_color {
                run_len += 1;
                if run_len == 5 {
                    penalty += 3;
                } else if run_len > 5 {
                    penalty += 1;
                }
            } else {
                run_color = c;
                run_len = 1;
            }
        }
    }

    // Rule 2: 2x2 blocks of same color.
    for y in 0..size - 1 {
        for x in 0..size - 1 {
            let c = modules[y * size + x];
            if c == modules[y * size + x + 1]
                && c == modules[(y + 1) * size + x]
                && c == modules[(y + 1) * size + x + 1]
            {
                penalty += 3;
            }
        }
    }

    // Rule 3: finder-like 1:1:3:1:1 patterns with 4 light modules on either side.
    const P1: [bool; 11] = [
        true, false, true, true, true, false, true, false, false, false, false,
    ];
    const P2: [bool; 11] = [
        false, false, false, false, true, false, true, true, true, false, true,
    ];
    if size >= 11 {
        for y in 0..size {
            for x in 0..=size - 11 {
                let slice = &modules[y * size + x..y * size + x + 11];
                if slice == P1 || slice == P2 {
                    penalty += 40;
                }
            }
        }
        for x in 0..size {
            for y in 0..=size - 11 {
                let mut m1 = true;
                let mut m2 = true;
                for k in 0..11 {
                    let v = modules[(y + k) * size + x];
                    if v != P1[k] {
                        m1 = false;
                    }
                    if v != P2[k] {
                        m2 = false;
                    }
                    if !m1 && !m2 {
                        break;
                    }
                }
                if m1 || m2 {
                    penalty += 40;
                }
            }
        }
    }

    // Rule 4: balance of dark and light modules.
    let dark_count = modules.iter().filter(|&&m| m).count();
    let total = size * size;
    let k = ((dark_count * 20).abs_diff(total * 10)) / total;
    penalty += (k as u32) * 10;

    penalty
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use workbench_core::model::HarnessKind;
    use workbench_core::peer::{
        HostIdentity, PAIRING_V2_PREFIX, PAIRING_V2_VERSION, PairingV2Payload, PairingV2Summary,
        PeerCapabilities, PeerGrantDraft, encode_pairing_v2_code, generate_pairing_v2_secret_hex,
    };

    fn assert_finder_pattern_intact(qr: &QrCode, top_x: usize, top_y: usize) {
        for dy in 0..7usize {
            for dx in 0..7usize {
                let expected_dark = dx == 0
                    || dx == 6
                    || dy == 0
                    || dy == 6
                    || ((2..=4).contains(&dx) && (2..=4).contains(&dy));
                assert_eq!(
                    qr.get(top_x + dx, top_y + dy),
                    expected_dark,
                    "finder pattern mismatch at ({}, {}) for origin ({top_x}, {top_y})",
                    top_x + dx,
                    top_y + dy
                );
            }
        }
    }

    #[test]
    fn wo_130_qr_encoder_encodes_sbpair2_payload_with_valid_finder_patterns() {
        let host = HostIdentity::generate_ephemeral().expect("host identity");
        let secret = generate_pairing_v2_secret_hex().expect("secret");
        let mut allowed_models = BTreeMap::new();
        allowed_models.insert(HarnessKind::Codex, vec!["gpt-5.4".into()]);
        allowed_models.insert(HarnessKind::Agy, vec!["gemini-2.5-pro".into()]);
        let draft = PeerGrantDraft {
            allowed_workspace_ids: vec!["sws-alpha".into(), "sws-beta".into()],
            allowed_harnesses: vec![HarnessKind::Codex, HarnessKind::Agy],
            allowed_models,
            capabilities: PeerCapabilities::read_only(),
            expires_at_ms: None,
        };
        let payload = PairingV2Payload {
            version: PAIRING_V2_VERSION,
            invite_id: "inv-qr-wo130-1".into(),
            secret,
            issuer_host_id: host.host_id().to_string(),
            issuer_display_name: "SchrodingerBox Desktop Studio".into(),
            issuer_fp: host.cert_sha256().to_string(),
            endpoints: vec!["100.64.10.25:41234".into()],
            relay_url: Some("wss://relay.schrodingerbox.example/ws".into()),
            expires_at_ms: 1_900_000_000_000,
            summary: PairingV2Summary::from_draft(&draft),
            grant_digest: draft.digest_hex(),
        };
        let code = encode_pairing_v2_code(&payload).expect("encode sbpair2");
        assert!(code.starts_with(PAIRING_V2_PREFIX));
        assert!(
            (450..=850).contains(&code.len()),
            "unexpected sbpair2 length: {}",
            code.len()
        );

        let qr = QrCode::encode(code.as_bytes()).expect("encode sbpair2 QR");
        let expected_size = 21 + 4 * (qr.version() as usize - 1);
        assert_eq!(qr.size(), expected_size);
        assert!((1..=25).contains(&qr.version()));

        // Verify all three 7x7 finder patterns (top-left, top-right, bottom-left).
        assert_finder_pattern_intact(&qr, 0, 0);
        assert_finder_pattern_intact(&qr, qr.size() - 7, 0);
        assert_finder_pattern_intact(&qr, 0, qr.size() - 7);

        // Verify fixed dark module at (8, size - 8) and alternating timing patterns.
        assert!(qr.get(8, qr.size() - 8));
        for i in 8..qr.size() - 8 {
            assert_eq!(qr.get(i, 6), i % 2 == 0, "horizontal timing mismatch at x={i}");
            assert_eq!(qr.get(6, i), i % 2 == 0, "vertical timing mismatch at y={i}");
        }
    }
}

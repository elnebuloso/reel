// SPDX-License-Identifier: LGPL-2.1-or-later
//
// Derived from FFmpeg 6.1.1, rewritten in Rust and changed for reel in 2026. From:
//   libavcodec/h264_cabac.c
//
// Copyright (c) 2003 Michael Niedermayer <michaelni@gmx.at>

//! The syntax elements of a macroblock in CABAC (ITU-T H.264 9.3): binarisations and the
//! context index increments of 9.3.3.1.1, from the macroblocks of the same slice only.

use std::sync::OnceLock;

use super::contexts::{INIT_I, INIT_PB, LAST_8X8, SIG_8X8};
use super::mb::{
    B_TYPES, Block, DIRECT, Entropy, I16, MbType, PCM, Parse, SKIP, Shape, Slice, T8X8, broken,
    said,
};
use crate::cabac::{self, Cabac};

/// ctxIdxOffset + ctxBlockCatOffset of coded_block_flag by ctxBlockCat.
const CBF: [usize; 14] = [
    85, 89, 93, 97, 101, 1012, 460, 464, 468, 1016, 472, 476, 480, 1020,
];
/// The same for significant_coeff_flag, frame and field coded.
const SIG: [[usize; 14]; 2] = [
    [
        105, 120, 134, 149, 152, 402, 484, 499, 513, 660, 528, 543, 557, 718,
    ],
    [
        277, 292, 306, 321, 324, 436, 776, 791, 805, 675, 820, 835, 849, 733,
    ],
];
const LAST: [[usize; 14]; 2] = [
    [
        166, 181, 195, 210, 213, 417, 572, 587, 601, 690, 616, 631, 645, 748,
    ],
    [
        338, 353, 367, 382, 385, 451, 864, 879, 893, 699, 908, 923, 937, 757,
    ],
];
const ABS: [usize; 14] = [
    227, 237, 247, 257, 266, 426, 952, 962, 972, 708, 982, 992, 1002, 766,
];

/// The initial contexts of every table (I, then cabac_init_idc 0..=2) and SliceQPY 0..=51.
fn initial_contexts() -> &'static [[u8; 1024]] {
    static TABLES: OnceLock<Vec<[u8; 1024]>> = OnceLock::new();
    TABLES.get_or_init(|| {
        let mut tables = Vec::with_capacity(4 * 52);
        for table in 0..4 {
            let pairs = if table == 0 {
                &INIT_I
            } else {
                &INIT_PB[table - 1]
            };
            for qp in 0..52 {
                let mut contexts = [0u8; 1024];
                for (context, &(m, n)) in contexts.iter_mut().zip(pairs.iter()) {
                    let pre = ((i32::from(m) * qp) >> 4) + i32::from(n);
                    *context = cabac::context(pre.clamp(1, 126));
                }
                tables.push(contexts);
            }
        }
        tables
    })
}

pub struct CabacCoder<'d> {
    pub engine: Cabac<'d>,
    pub ctx: [u8; 1024],
    /// The bytes up to the stop bit, which PCM samples must fit into.
    pub end: usize,
}

impl<'d> CabacCoder<'d> {
    /// The coder at byte `start` of `data`, contexts set for a slice of this table and QP.
    pub fn new(data: &'d [u8], start: usize, end: usize, intra: bool, idc: usize, qp: i64) -> Self {
        let table = if intra { 0 } else { idc + 1 };
        CabacCoder {
            engine: Cabac::new(data, start),
            ctx: initial_contexts()[table * 52 + qp.clamp(0, 51) as usize],
            end,
        }
    }

    #[inline(always)]
    fn bin(&mut self, context: usize) -> u32 {
        self.engine.decision(&mut self.ctx[context])
    }

    pub fn skip_flag(&mut self, s: &Slice) -> bool {
        let term = |n: Option<usize>| u32::from(n.is_some_and(|n| !s.is(n, SKIP)));
        let base = if s.slice_type.is_b() { 24 } else { 11 };
        self.bin(base + (term(s.mb_a()) + term(s.mb_b())) as usize) == 1
    }

    pub fn field_flag(&mut self, s: &Slice) -> bool {
        let term = |n: Option<usize>| usize::from(n.is_some_and(|n| s.is(n, super::mb::FIELD)));
        self.bin(70 + term(s.pair_a) + term(s.pair_b)) == 1
    }

    /// The mb_type of an intra macroblock after its prefix, from ctxIdxOffset `base`.
    fn intra_type(&mut self, s: &Slice, base: usize, intra_slice: bool) -> MbType {
        let mut state = base;
        if intra_slice {
            let term = |n: Option<usize>| usize::from(n.is_some_and(|n| s.is(n, I16 | PCM)));
            if self.bin(base + term(s.mb_a()) + term(s.mb_b())) == 0 {
                return MbType::INxN;
            }
            state += 2;
        } else if self.bin(base) == 0 {
            return MbType::INxN;
        }
        if self.engine.terminate() == 1 {
            return MbType::Pcm;
        }
        let i = usize::from(intra_slice);
        let luma = self.bin(state + 1);
        let mut chroma = 0;
        if self.bin(state + 2) == 1 {
            chroma = 1 + self.bin(state + 2 + i);
        }
        let mode = 2 * self.bin(state + 3 + i) + self.bin(state + 3 + 2 * i);
        MbType::I16 {
            mode: mode as u8,
            cbp: (15 * luma + 16 * chroma) as u8,
        }
    }

    fn coded_block_flag(&mut self, s: &Slice, block: Block, cat: usize) -> bool {
        // condTermFlagN of 9.3.3.1.1.9, for the current macroblock its own coded blocks
        let coded = |(a, b): (u8, u8)| (usize::from(a != 0), usize::from(b != 0));
        let (a, b) = match block {
            Block::LumaDc { plane } => (
                usize::from(s.left_dc >> plane & 1),
                usize::from(s.top_dc >> plane & 1),
            ),
            Block::Luma4x4 { plane, at, .. } => coded(s.block_neighbours(plane, at % 4, at / 4, 4)),
            Block::Luma8x8 { plane, at } => self.coded_8x8_terms(s, plane, at),
            Block::ChromaDc { c } => (
                usize::from(s.left_dc >> (1 + c) & 1),
                usize::from(s.top_dc >> (1 + c) & 1),
            ),
            Block::ChromaAc { c, at } => {
                coded(s.block_neighbours(1 + c, at % s.wc, at / s.wc, s.wc))
            }
        };
        self.bin(CBF[cat] + a + 2 * b) == 1
    }

    /// condTermFlagN of an 8x8 block in 4:4:4, whose neighbours count only where they are
    /// coded with the 8x8 transform themselves.
    fn coded_8x8_terms(&self, s: &Slice, plane: usize, at: usize) -> (usize, usize) {
        let intra = usize::from(s.intra());
        let term = |n: Option<(usize, usize)>| match n {
            None => intra,
            // ffmpeg's reading of x264 before build 151
            Some((n, _)) if s.x264_old && n != s.addr && !s.is(n, T8X8) => intra,
            Some((n, _)) if s.is(n, PCM) => 1,
            Some((n, i)) => usize::from(s.is(n, T8X8) && s.mbs[n].nz[16 * plane + i] != 0),
        };
        let (x, y) = (at % 4, at / 4);
        (term(s.luma_a(x, y)), term(s.luma_b(x, y)))
    }
}

impl Entropy for CabacCoder<'_> {
    const CABAC: bool = true;

    fn mb_type(&mut self, s: &mut Slice) -> Parse<MbType> {
        if s.slice_type.is_intra() {
            return Ok(self.intra_type(s, 3, true));
        }
        if !s.slice_type.is_b() {
            if self.bin(14) == 1 {
                return Ok(self.intra_type(s, 17, false));
            }
            let shape = if self.bin(15) == 0 {
                if self.bin(16) == 1 {
                    return Ok(MbType::P8x8(false));
                }
                Shape::P16x16
            } else if self.bin(17) == 1 {
                Shape::P16x8
            } else {
                Shape::P8x16
            };
            return Ok(MbType::Inter {
                shape,
                preds: [1, 1],
            });
        }
        let term = |n: Option<usize>| usize::from(n.is_some_and(|n| !s.is(n, SKIP | DIRECT)));
        if self.bin(27 + term(s.mb_a()) + term(s.mb_b())) == 0 {
            return Ok(MbType::BDirect);
        }
        let t = if self.bin(30) == 0 {
            1 + self.bin(32) as usize
        } else {
            let bits =
                (self.bin(31) << 3 | self.bin(32) << 2 | self.bin(32) << 1 | self.bin(32)) as usize;
            match bits {
                0..8 => bits + 3,
                13 => return Ok(self.intra_type(s, 32, false)),
                14 => 11,
                15 => return Ok(MbType::B8x8),
                _ => (bits << 1 | self.bin(32) as usize) - 4,
            }
        };
        let (shape, preds) = B_TYPES[t - 1];
        Ok(MbType::Inter { shape, preds })
    }

    fn pcm(&mut self, s: &mut Slice) -> Parse<()> {
        let size = (256 * s.bit_depth_luma as usize
            + 2 * 16 * s.wc * s.hc * s.bit_depth_chroma as usize)
            / 8;
        let at = self.engine.position().div_ceil(8);
        if self.end.saturating_sub(at) < size {
            return broken();
        }
        self.engine = Cabac::new(self.engine.data(), at + size);
        Ok(())
    }

    fn transform_8x8(&mut self, s: &mut Slice) -> Parse<bool> {
        let term = |n: Option<usize>| usize::from(n.is_some_and(|n| s.is(n, T8X8)));
        Ok(self.bin(399 + term(s.mb_a()) + term(s.mb_b())) == 1)
    }

    fn intra_mode(&mut self, _: &mut Slice, predicted: i8) -> Parse<i8> {
        if self.bin(68) == 1 {
            return Ok(predicted);
        }
        let rem = (self.bin(69) | self.bin(69) << 1 | self.bin(69) << 2) as i8;
        Ok(if rem < predicted { rem } else { rem + 1 })
    }

    fn chroma_mode(&mut self, s: &mut Slice) -> Parse<u8> {
        let term = |n: Option<usize>| usize::from(n.is_some_and(|n| s.mbs[n].chroma_mode != 0));
        if self.bin(64 + term(s.mb_a()) + term(s.mb_b())) == 0 {
            return Ok(0);
        }
        if self.bin(67) == 0 {
            return Ok(1);
        }
        Ok(2 + self.bin(67) as u8)
    }

    fn sub_mb_type(&mut self, s: &mut Slice) -> Parse<u8> {
        if !s.slice_type.is_b() {
            return Ok(if self.bin(21) == 1 {
                0
            } else if self.bin(22) == 0 {
                1
            } else if self.bin(23) == 1 {
                2
            } else {
                3
            });
        }
        if self.bin(36) == 0 {
            return Ok(0);
        }
        if self.bin(37) == 0 {
            return Ok(1 + self.bin(39) as u8);
        }
        let mut t = 3;
        if self.bin(38) == 1 {
            if self.bin(39) == 1 {
                return Ok(11 + self.bin(39) as u8);
            }
            t += 4;
        }
        t += 2 * self.bin(39) + self.bin(39);
        Ok(t as u8)
    }

    fn ref_idx(&mut self, s: &mut Slice, list: usize, x: usize, y: usize, count: u32) -> Parse<i8> {
        let term = |n: Option<(usize, usize)>| {
            n.map_or(0, |(n, i)| {
                let r = s.mbs[n].refs[list][(i / 8) * 2 + (i % 4) / 2];
                // a field neighbour of a frame macroblock counts its references twice
                let doubled = s.mbaff && !s.field && s.is(n, super::mb::FIELD);
                usize::from(r > i8::from(doubled))
            })
        };
        let mut ctx = term(s.luma_a(x, y)) + 2 * term(s.luma_b(x, y));
        let mut r = 0u32;
        while self.bin(54 + ctx) == 1 {
            r += 1;
            ctx = (ctx >> 2) + 4;
            if r >= 32 {
                return broken();
            }
        }
        if r >= count {
            return said(format!("Reference {r} >= {count}"));
        }
        Ok(r as i8)
    }

    fn mvd(&mut self, s: &mut Slice, list: usize, x: usize, y: usize) -> Parse<[u8; 2]> {
        let mut out = [0u8; 2];
        for (comp, slot) in out.iter_mut().enumerate() {
            let part = |n: Option<(usize, usize)>| {
                n.map_or(0u32, |(n, i)| {
                    let value = u32::from(s.mbs[n].mvd[list][i][comp]);
                    if comp == 0 || !s.mbaff || n == s.addr {
                        return value;
                    }
                    match (s.field, s.is(n, super::mb::FIELD)) {
                        (false, true) => value * 2,
                        (true, false) => value / 2,
                        _ => value,
                    }
                })
            };
            let sum = part(s.luma_a(x, y)) + part(s.luma_b(x, y));
            let base = if comp == 0 { 40 } else { 47 };
            let inc = if sum < 3 {
                0
            } else if sum <= 32 {
                1
            } else {
                2
            };
            if self.bin(base + inc) == 0 {
                continue;
            }
            let mut value = 1u32;
            let mut ctx = base + 3;
            while value < 9 && self.bin(ctx) == 1 {
                if value < 4 {
                    ctx += 1;
                }
                value += 1;
            }
            if value >= 9 {
                let mut k = 3;
                while self.engine.bypass() == 1 {
                    value += 1 << k;
                    k += 1;
                    if k > 24 {
                        return said("overflow in decode_cabac_mb_mvd".into());
                    }
                }
                while k > 0 {
                    k -= 1;
                    value += self.engine.bypass() << k;
                }
            }
            self.engine.bypass();
            // mvd lies within -8192..8191.75 samples (7.4.5.1)
            if value > 32768 {
                return broken();
            }
            *slot = value.min(255) as u8;
        }
        Ok(out)
    }

    fn cbp(&mut self, s: &mut Slice, _: bool) -> Parse<u8> {
        let mut luma = 0u8;
        for b8 in 0..4 {
            // condTermFlagN is 1 where the neighbour's 8x8 block has no coefficients
            let term = |n: Option<(usize, usize)>| {
                n.map_or(0, |(n, i)| {
                    let cbp = if n == s.addr { luma } else { s.mbs[n].cbp };
                    usize::from(cbp >> i & 1 == 0)
                })
            };
            let ctx = 73 + term(s.luma8_a(b8)) + 2 * term(s.luma8_b(b8));
            luma |= (self.bin(ctx) as u8) << b8;
        }
        if s.chroma != 1 && s.chroma != 2 {
            return Ok(luma);
        }
        let chroma = |n: Option<usize>| n.map(|n| s.mbs[n].cbp >> 4);
        let (a, b) = (chroma(s.mb_a()), chroma(s.mb_b()));
        let term = |c: Option<u8>, test: fn(u8) -> bool| usize::from(c.is_some_and(test));
        if self.bin(77 + term(a, |c| c != 0) + 2 * term(b, |c| c != 0)) == 0 {
            return Ok(luma);
        }
        let two = self.bin(81 + term(a, |c| c == 2) + 2 * term(b, |c| c == 2));
        Ok(luma | ((1 + two as u8) << 4))
    }

    fn qp_delta(&mut self, s: &mut Slice) -> Parse<i64> {
        if self.bin(60 + usize::from(s.last_dqp)) == 0 {
            return Ok(0);
        }
        let offset = 6 * (i64::from(s.bit_depth_luma) - 8);
        let max_qp = 51 + offset;
        let mut value = 1i64;
        let mut ctx = 62;
        while self.bin(ctx) == 1 {
            ctx = 63;
            value += 1;
            if value > 2 * max_qp {
                break;
            }
        }
        let delta = if value & 1 == 1 {
            (value + 1) / 2
        } else {
            -(value / 2)
        };
        if value > 2 * max_qp || !(-(26 + offset / 2)..=25 + offset / 2).contains(&delta) {
            let (x, y) = s.coords();
            return said(format!("cabac decode of qscale diff failed at {x} {y}"));
        }
        Ok(delta)
    }

    fn block(&mut self, s: &mut Slice, block: Block, max: usize) -> Parse<u8> {
        let cat = match block {
            Block::LumaDc { plane } => [0, 6, 10][plane],
            Block::Luma4x4 {
                plane, ac: true, ..
            } => [1, 7, 11][plane],
            Block::Luma4x4 { plane, .. } => [2, 8, 12][plane],
            Block::Luma8x8 { plane, .. } => [5, 9, 13][plane],
            Block::ChromaDc { .. } => 3,
            Block::ChromaAc { .. } => 4,
        };
        // an 8x8 block carries its coded_block_flag in 4:4:4 only
        let eight = max == 64;
        if (!eight || s.chroma == 3) && !self.coded_block_flag(s, block, cat) {
            return Ok(0);
        }

        // the engine on the stack, so its state stays in registers through the block
        let mut engine = self.engine;
        let result = coefficients(&mut engine, &mut self.ctx, s, cat, max);
        self.engine = engine;
        result
    }
}

/// The significance map and levels of a coded block: how many coefficients it holds.
#[inline(always)]
fn coefficients(
    engine: &mut Cabac,
    ctx: &mut [u8; 1024],
    s: &Slice,
    cat: usize,
    max: usize,
) -> Parse<u8> {
    let eight = max == 64;
    let field = usize::from(s.field);
    let (sig, last) = (SIG[field][cat], LAST[field][cat]);
    let mut count = 0usize;
    let mut ended = false;
    for i in 0..max - 1 {
        let inc = if eight {
            (usize::from(SIG_8X8[field][i]), usize::from(LAST_8X8[i]))
        } else if cat == 3 {
            let inc = (i >> (max >> 3)).min(2);
            (inc, inc)
        } else {
            (i, i)
        };
        if engine.decision(&mut ctx[(sig + inc.0) & 1023]) == 1 {
            count += 1;
            if engine.decision(&mut ctx[(last + inc.1) & 1023]) == 1 {
                ended = true;
                break;
            }
        }
    }
    if !ended {
        count += 1;
    }
    let abs = ABS[cat];
    let gt1_cap = if cat == 3 { 3 } else { 4 };
    // coefficients lie within -2^(7 + BitDepth)..2^(7 + BitDepth), and the SPS has one
    // bit depth for luma and chroma
    let limit = 1u64 << (7 + s.bit_depth_luma);
    let (mut eq1, mut gt1) = (0usize, 0usize);
    for _ in 0..count {
        let first = if gt1 != 0 { 0 } else { (1 + eq1).min(4) };
        if engine.decision(&mut ctx[(abs + first) & 1023]) == 0 {
            eq1 += 1;
        } else {
            let at = (abs + 5 + gt1.min(gt1_cap)) & 1023;
            let mut prefix = 1u64;
            while prefix < 14 && engine.decision(&mut ctx[at]) == 1 {
                prefix += 1;
            }
            let mut level = prefix + 1;
            if prefix == 14 {
                let mut k = 0;
                while engine.bypass() == 1 {
                    k += 1;
                    if k > 7 + s.bit_depth_luma {
                        return broken();
                    }
                }
                let mut suffix = (1u64 << k) - 1;
                while k > 0 {
                    k -= 1;
                    suffix += u64::from(engine.bypass()) << k;
                }
                level += suffix;
            }
            if level > limit {
                return broken();
            }
            gt1 += 1;
        }
        engine.bypass();
    }
    Ok(count as u8)
}

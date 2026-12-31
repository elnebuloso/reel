// SPDX-License-Identifier: LGPL-2.1-or-later
//
// Derived from FFmpeg 6.1.1, rewritten in Rust and changed for reel in 2026. From:
//   libavcodec/h264_cavlc.c
//
// Copyright (c) 2003 Michael Niedermayer <michaelni@gmx.at>

//! The syntax elements of a macroblock in CAVLC (ITU-T H.264 9.1, 9.2): Exp-Golomb codes and
//! the residual blocks of 9.2, with the checks and words of ffmpeg 6.1's `h264_cavlc.c`.

use std::sync::OnceLock;

use super::cavlc_tables::*;
use super::mb::{B_TYPES, Block, Entropy, MbType, NONE, Parse, Shape, Slice, broken, said};
use super::slice::SliceType;
use crate::bitstream::Bits;

/// A code table looked up by the next `width` bits: symbol and code length per prefix.
struct Vlc {
    width: u32,
    table: Vec<(u8, u8)>,
}

impl Vlc {
    fn new(lengths: &[u8], codes: &[u8]) -> Vlc {
        let width = u32::from(lengths.iter().copied().max().unwrap_or(1));
        let mut table = vec![(0u8, 0u8); 1 << width];
        for (symbol, (&length, &code)) in lengths.iter().zip(codes).enumerate() {
            if length == 0 {
                continue;
            }
            let free = width - u32::from(length);
            let first = usize::from(code) << free;
            for entry in &mut table[first..first + (1 << free)] {
                *entry = (symbol as u8, length);
            }
        }
        Vlc { width, table }
    }

    /// The next symbol, or `None` for bits that start no code.
    #[inline]
    fn read(&self, bits: &mut Bits) -> Option<usize> {
        let (symbol, length) = self.table[(bits.peek() >> (64 - self.width)) as usize];
        if length == 0 {
            return None;
        }
        bits.skip(usize::from(length));
        Some(usize::from(symbol))
    }
}

struct Tables {
    coeff_token: Vec<Vlc>,
    chroma_dc_coeff_token: Vlc,
    chroma422_dc_coeff_token: Vlc,
    total_zeros: Vec<Vlc>,
    chroma_dc_total_zeros: Vec<Vlc>,
    chroma422_dc_total_zeros: Vec<Vlc>,
    run_before: Vec<Vlc>,
}

fn tables() -> &'static Tables {
    static TABLES: OnceLock<Tables> = OnceLock::new();
    TABLES.get_or_init(|| {
        let many = |lengths: &[&[u8]], codes: &[&[u8]]| {
            lengths
                .iter()
                .zip(codes)
                .map(|(l, c)| Vlc::new(l, c))
                .collect()
        };
        Tables {
            coeff_token: (0..4)
                .map(|n| Vlc::new(&COEFF_TOKEN_LEN[n], &COEFF_TOKEN_CODE[n]))
                .collect(),
            chroma_dc_coeff_token: Vlc::new(
                &CHROMA_DC_COEFF_TOKEN_LEN[0],
                &CHROMA_DC_COEFF_TOKEN_CODE[0],
            ),
            chroma422_dc_coeff_token: Vlc::new(
                &CHROMA422_DC_COEFF_TOKEN_LEN[0],
                &CHROMA422_DC_COEFF_TOKEN_CODE[0],
            ),
            total_zeros: many(
                &TOTAL_ZEROS_LEN.each_ref().map(|r| r.as_slice()),
                &TOTAL_ZEROS_CODE.each_ref().map(|r| r.as_slice()),
            ),
            chroma_dc_total_zeros: many(
                &CHROMA_DC_TOTAL_ZEROS_LEN.each_ref().map(|r| r.as_slice()),
                &CHROMA_DC_TOTAL_ZEROS_CODE.each_ref().map(|r| r.as_slice()),
            ),
            chroma422_dc_total_zeros: many(
                &CHROMA422_DC_TOTAL_ZEROS_LEN
                    .each_ref()
                    .map(|r| r.as_slice()),
                &CHROMA422_DC_TOTAL_ZEROS_CODE
                    .each_ref()
                    .map(|r| r.as_slice()),
            ),
            run_before: many(
                &RUN_LEN.each_ref().map(|r| r.as_slice()),
                &RUN_CODE.each_ref().map(|r| r.as_slice()),
            ),
        }
    })
}

/// me(v) of coded_block_pattern (table 9-4), for Intra_4x4/8x8 and for inter macroblocks.
const INTRA_CBP: [u8; 48] = [
    47, 31, 15, 0, 23, 27, 29, 30, 7, 11, 13, 14, 39, 43, 45, 46, 16, 3, 5, 10, 12, 19, 21, 26, 28,
    35, 37, 42, 44, 1, 2, 4, 8, 17, 18, 20, 24, 6, 9, 22, 25, 32, 33, 34, 36, 40, 38, 41,
];
const INTER_CBP: [u8; 48] = [
    0, 16, 1, 2, 4, 8, 32, 3, 5, 10, 12, 15, 47, 7, 11, 13, 14, 6, 9, 31, 35, 37, 42, 44, 33, 34,
    36, 40, 39, 43, 45, 46, 17, 18, 20, 24, 19, 21, 26, 28, 23, 27, 29, 30, 22, 25, 38, 41,
];
/// The same without chroma (ChromaArrayType 0 or 3).
const INTRA_CBP_GRAY: [u8; 16] = [15, 0, 7, 11, 13, 14, 3, 5, 10, 12, 1, 2, 4, 8, 6, 9];
const INTER_CBP_GRAY: [u8; 16] = [0, 1, 2, 4, 8, 3, 5, 10, 12, 15, 7, 11, 13, 14, 6, 9];

pub struct CavlcCoder<'d> {
    pub bits: Bits<'d>,
}

impl CavlcCoder<'_> {
    /// nC of a block from its neighbours' TotalCoeff (9.2.1).
    fn predicted_total((a, b): (u8, u8)) -> usize {
        match (a, b) {
            (NONE, NONE) => 0,
            (n, NONE) | (NONE, n) => usize::from(n),
            (a, b) => (usize::from(a) + usize::from(b) + 1) >> 1,
        }
    }

    fn corrupted<T>(s: &Slice, total: i32) -> Parse<T> {
        let (x, y) = s.coords();
        said(format!(
            "corrupted macroblock {x} {y} (total_coeff={total})"
        ))
    }

    fn negative_zeros<T>(s: &Slice) -> Parse<T> {
        let (x, y) = s.coords();
        said(format!("negative number of zero coeffs at {x} {y}"))
    }
}

impl Entropy for CavlcCoder<'_> {
    const CABAC: bool = false;

    fn mb_type(&mut self, s: &mut Slice) -> Parse<MbType> {
        let mut t = self.bits.ue();
        match s.slice_type {
            SliceType::B if t < 23 => {
                return Ok(match t {
                    0 => MbType::BDirect,
                    22 => MbType::B8x8,
                    _ => {
                        let (shape, preds) = B_TYPES[t as usize - 1];
                        MbType::Inter { shape, preds }
                    }
                });
            }
            SliceType::B => t -= 23,
            SliceType::P | SliceType::Sp if t < 5 => {
                let shape = match t {
                    0 => Shape::P16x16,
                    1 => Shape::P16x8,
                    2 => Shape::P8x16,
                    _ => return Ok(MbType::P8x8(t == 4)),
                };
                return Ok(MbType::Inter {
                    shape,
                    preds: [1, 1],
                });
            }
            SliceType::P | SliceType::Sp => t -= 5,
            // ffmpeg reads SI as Intra_4x4 and the I types one up
            SliceType::Si if t > 0 => t -= 1,
            SliceType::I | SliceType::Si => {}
        }
        if t > 25 {
            let (x, y) = s.coords();
            let kind = match s.slice_type {
                SliceType::P => 'P',
                SliceType::B => 'B',
                SliceType::I => 'I',
                SliceType::Sp => 'p',
                SliceType::Si => 'i',
            };
            return said(format!(
                "mb_type {} in {kind} slice too large at {x} {y}",
                t as i32
            ));
        }
        Ok(match t {
            0 => MbType::INxN,
            25 => MbType::Pcm,
            _ => {
                let chroma = ((t - 1) / 4 % 3) as u8;
                MbType::I16 {
                    mode: ((t - 1) % 4) as u8,
                    cbp: (if t >= 13 { 15 } else { 0 }) + 16 * chroma,
                }
            }
        })
    }

    fn pcm(&mut self, s: &mut Slice) -> Parse<()> {
        while !self.bits.byte_aligned() {
            if self.bits.bit() {
                return broken();
            }
        }
        let size = 256 * s.bit_depth_luma as isize
            + 2 * 16 * (s.wc * s.hc) as isize * s.bit_depth_chroma as isize;
        if self.bits.left() < size {
            return said("Not enough data for an intra PCM block.".into());
        }
        self.bits.skip(size as usize);
        Ok(())
    }

    fn transform_8x8(&mut self, _: &mut Slice) -> Parse<bool> {
        Ok(self.bits.bit())
    }

    fn intra_mode(&mut self, _: &mut Slice, predicted: i8) -> Parse<i8> {
        if self.bits.bit() {
            return Ok(predicted);
        }
        let rem = self.bits.bits(3) as i8;
        Ok(if rem < predicted { rem } else { rem + 1 })
    }

    fn chroma_mode(&mut self, _: &mut Slice) -> Parse<u8> {
        Ok(self.bits.ue().min(255) as u8)
    }

    fn sub_mb_type(&mut self, s: &mut Slice) -> Parse<u8> {
        let t = self.bits.ue();
        let (limit, kind) = if s.slice_type.is_b() {
            (13, 'B')
        } else {
            (4, 'P')
        };
        if t >= limit {
            let (x, y) = s.coords();
            return said(format!("{kind} sub_mb_type {t} out of range at {x} {y}"));
        }
        Ok(t as u8)
    }

    fn ref_idx(&mut self, _: &mut Slice, _: usize, _: usize, _: usize, count: u32) -> Parse<i8> {
        if count == 2 {
            return Ok(i8::from(!self.bits.bit()));
        }
        let r = self.bits.ue();
        if r >= count {
            return said(format!("ref {r} overflow"));
        }
        Ok(r as i8)
    }

    fn mvd(&mut self, _: &mut Slice, _: usize, _: usize, _: usize) -> Parse<[u8; 2]> {
        let (x, y) = (self.bits.se(), self.bits.se());
        // mvd lies within -8192..8191.75 samples (7.4.5.1)
        if !(-32768..=32767).contains(&x) || !(-32768..=32767).contains(&y) {
            return broken();
        }
        Ok([0, 0])
    }

    fn cbp(&mut self, s: &mut Slice, intra_nxn: bool) -> Parse<u8> {
        let code = self.bits.ue();
        let with_chroma = s.chroma == 1 || s.chroma == 2;
        if code > if with_chroma { 47 } else { 15 } {
            let (x, y) = s.coords();
            return said(format!("cbp too large ({code}) at {x} {y}"));
        }
        let code = code as usize;
        Ok(match (with_chroma, intra_nxn) {
            (true, true) => INTRA_CBP[code],
            (true, false) => INTER_CBP[code],
            (false, true) => INTRA_CBP_GRAY[code],
            (false, false) => INTER_CBP_GRAY[code],
        })
    }

    fn qp_delta(&mut self, s: &mut Slice) -> Parse<i64> {
        let delta = self.bits.se();
        let offset = 6 * (i64::from(s.bit_depth_luma) - 8);
        if !(-(26 + offset / 2)..=25 + offset / 2).contains(&delta) {
            let (x, y) = s.coords();
            return said(format!("dquant out of range ({delta}) at {x} {y}"));
        }
        Ok(delta)
    }

    fn block(&mut self, s: &mut Slice, block: Block, max: usize) -> Parse<u8> {
        let t = tables();
        let token = match block {
            Block::ChromaDc { .. } if s.hc == 2 => &t.chroma_dc_coeff_token,
            Block::ChromaDc { .. } => &t.chroma422_dc_coeff_token,
            _ => {
                let predicted = Self::predicted_total(match block {
                    Block::LumaDc { plane } => s.block_neighbours(plane, 0, 0, 4),
                    Block::Luma4x4 { plane, at, .. } | Block::Luma8x8 { plane, at } => {
                        s.block_neighbours(plane, at % 4, at / 4, 4)
                    }
                    Block::ChromaAc { c, at } => {
                        s.block_neighbours(1 + c, at % s.wc, at / s.wc, s.wc)
                    }
                    Block::ChromaDc { .. } => unreachable!(),
                });
                &t.coeff_token[match predicted {
                    0..2 => 0,
                    2..4 => 1,
                    4..8 => 2,
                    _ => 3,
                }]
            }
        };
        let Some(symbol) = token.read(&mut self.bits) else {
            return Self::corrupted(s, -1);
        };
        let (total, ones) = (symbol / 4, symbol % 4);
        if total == 0 {
            return Ok(0);
        }
        if total > max {
            return Self::corrupted(s, total as i32);
        }
        self.bits.skip(ones);
        let mut suffix_length = u32::from(total > 10 && ones < 3);
        for i in ones..total {
            let prefix = self.bits.peek().leading_zeros();
            if prefix > 28 {
                return said("Invalid level prefix".into());
            }
            self.bits.skip(prefix as usize + 1);
            let mut code = i64::from(prefix.min(15) << suffix_length);
            let suffix_size = if prefix == 14 && suffix_length == 0 {
                4
            } else if prefix >= 15 {
                prefix - 3
            } else {
                suffix_length
            };
            if suffix_size > 0 {
                code += i64::from(self.bits.bits(suffix_size));
            }
            if prefix >= 15 && suffix_length == 0 {
                code += 15;
            }
            if prefix >= 16 {
                code += (1 << (prefix - 3)) - 4096;
            }
            if i == ones && ones < 3 {
                code += 2;
            }
            let magnitude = (code + 2) >> 1;
            if suffix_length == 0 {
                suffix_length = 1;
            }
            if magnitude > 3 << (suffix_length - 1) && suffix_length < 6 {
                suffix_length += 1;
            }
        }
        if total == max {
            return Ok(total as u8);
        }
        let zeros = match max {
            4 => &t.chroma_dc_total_zeros[total - 1],
            8 => &t.chroma422_dc_total_zeros[total - 1],
            _ => &t.total_zeros[total - 1],
        };
        let Some(mut zeros_left) = zeros.read(&mut self.bits) else {
            return Self::negative_zeros(s);
        };
        if zeros_left > max - total {
            return broken();
        }
        for _ in 1..total {
            if zeros_left == 0 {
                break;
            }
            let Some(run) = t.run_before[zeros_left.min(7) - 1].read(&mut self.bits) else {
                return Self::negative_zeros(s);
            };
            if run > zeros_left {
                return Self::negative_zeros(s);
            }
            zeros_left -= run;
        }
        Ok(total as u8)
    }
}

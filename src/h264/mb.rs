// SPDX-License-Identifier: LGPL-2.1-or-later
//
// Derived from FFmpeg 6.1.1, rewritten in Rust and changed for reel in 2026. From:
//   libavcodec/h264_cabac.c
//   libavcodec/h264_cavlc.c
//   libavcodec/h264_parse.c
//
// Copyright (c) 2003 Michael Niedermayer <michaelni@gmx.at>

//! The slice data and macroblock layer (ITU-T H.264 7.3.4, 7.3.5): every syntax element of
//! every macroblock is read, nothing is reconstructed. What the entropy coders need of the
//! macroblocks around the current one is kept per macroblock, and only macroblocks of the same
//! slice count as available, so a slice needs nothing outside itself.

use super::slice::SliceType;

pub const INTRA: u8 = 1;
pub const PCM: u8 = 2;
pub const SKIP: u8 = 4;
/// B_Skip or B_Direct_16x16.
pub const DIRECT: u8 = 8;
/// I_NxN, its prediction modes kept.
pub const INXN: u8 = 16;
pub const I16: u8 = 32;
/// A field macroblock of an MBAFF frame.
pub const FIELD: u8 = 64;
pub const T8X8: u8 = 128;

/// What the neighbours of a macroblock need of it.
#[derive(Clone, Copy)]
pub struct Mb {
    /// The slice that decoded it; a macroblock is available to the slice with this stamp only.
    pub slice: u32,
    pub kind: u8,
    /// CodedBlockPatternLuma in bits 0..4, CodedBlockPatternChroma above.
    pub cbp: u8,
    /// coded_block_flag of the DC blocks: luma (or Y) in bit 0, Cb in bit 1, Cr in bit 2.
    pub dc: u8,
    pub chroma_mode: u8,
    /// Per 4x4 block in raster order, luma then Cb then Cr: TotalCoeff with CAVLC, the
    /// coded_block_flag with CABAC.
    pub nz: [u8; 48],
    /// refIdx per 8x8 block and list; -1 wherever it counts as zero for the contexts.
    pub refs: [[i8; 4]; 2],
    /// Absolute mvd per 4x4 block, list and component, saturated.
    pub mvd: [[[u8; 2]; 16]; 2],
    /// Intra4x4PredMode or Intra8x8PredMode per 4x4 block.
    pub ipred: [i8; 16],
}

impl Default for Mb {
    fn default() -> Self {
        Mb {
            slice: 0,
            kind: 0,
            cbp: 0,
            dc: 0,
            chroma_mode: 0,
            nz: [0; 48],
            refs: [[-1; 4]; 2],
            mvd: [[[0; 2]; 16]; 2],
            ipred: [2; 16],
        }
    }
}

/// A slice that cannot be parsed on: the complaint ffmpeg makes first, if it has its own.
#[derive(Debug)]
pub struct Broken(pub Option<String>);

pub type Parse<T> = Result<T, Broken>;

pub fn broken<T>() -> Parse<T> {
    Err(Broken(None))
}

pub fn said<T>(text: String) -> Parse<T> {
    Err(Broken(Some(text)))
}

/// Raster index of each luma4x4BlkIdx.
pub const RASTER: [usize; 16] = [0, 1, 4, 5, 2, 3, 6, 7, 8, 9, 12, 13, 10, 11, 14, 15];

/// Inter macroblock shapes, and B mb_type 1..=21 as (shape, prediction of each partition), the
/// predictions as bit 0 for list 0 and bit 1 for list 1.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Shape {
    P16x16,
    P16x8,
    P8x16,
}

pub const B_TYPES: [(Shape, [u8; 2]); 21] = [
    (Shape::P16x16, [1, 0]),
    (Shape::P16x16, [2, 0]),
    (Shape::P16x16, [3, 0]),
    (Shape::P16x8, [1, 1]),
    (Shape::P8x16, [1, 1]),
    (Shape::P16x8, [2, 2]),
    (Shape::P8x16, [2, 2]),
    (Shape::P16x8, [1, 2]),
    (Shape::P8x16, [1, 2]),
    (Shape::P16x8, [2, 1]),
    (Shape::P8x16, [2, 1]),
    (Shape::P16x8, [1, 3]),
    (Shape::P8x16, [1, 3]),
    (Shape::P16x8, [2, 3]),
    (Shape::P8x16, [2, 3]),
    (Shape::P16x8, [3, 1]),
    (Shape::P8x16, [3, 1]),
    (Shape::P16x8, [3, 2]),
    (Shape::P8x16, [3, 2]),
    (Shape::P16x8, [3, 3]),
    (Shape::P8x16, [3, 3]),
];

/// Sub-macroblock partitions of B sub_mb_type 1..=12 as (shape, prediction); shape 0 is 8x8,
/// 1 is 8x4, 2 is 4x8, 3 is 4x4. P sub_mb_type n is shape n with list 0.
pub const B_SUB_TYPES: [(usize, u8); 12] = [
    (0, 1),
    (0, 2),
    (0, 3),
    (1, 1),
    (2, 1),
    (1, 2),
    (2, 2),
    (1, 3),
    (2, 3),
    (3, 1),
    (3, 2),
    (3, 3),
];

/// The partitions of a sub-macroblock shape as (x, y, width, height) in 4x4 blocks.
const SUB_PARTS: [&[(usize, usize, usize, usize)]; 4] = [
    &[(0, 0, 2, 2)],
    &[(0, 0, 2, 1), (0, 1, 2, 1)],
    &[(0, 0, 1, 2), (1, 0, 1, 2)],
    &[(0, 0, 1, 1), (1, 0, 1, 1), (0, 1, 1, 1), (1, 1, 1, 1)],
];

#[derive(Debug)]
pub enum MbType {
    INxN,
    /// Intra16x16PredMode and the coded block pattern it carries.
    I16 {
        mode: u8,
        cbp: u8,
    },
    Pcm,
    Inter {
        shape: Shape,
        preds: [u8; 2],
    },
    /// P_8x8 or P_8x8ref0 (`true`).
    P8x8(bool),
    BDirect,
    B8x8,
}

/// A residual block, by what its context depends on. `plane` is 0 for luma and, in 4:4:4,
/// 1 for Cb and 2 for Cr; `at` is the raster index of the (top-left) 4x4 block.
#[derive(Clone, Copy)]
pub enum Block {
    LumaDc {
        plane: usize,
    },
    /// An Intra16x16 AC block (`ac`) or a 4x4 block.
    Luma4x4 {
        plane: usize,
        at: usize,
        ac: bool,
    },
    /// CABAC only: CAVLC reads an 8x8 block as four 4x4 blocks.
    Luma8x8 {
        plane: usize,
        at: usize,
    },
    ChromaDc {
        c: usize,
    },
    ChromaAc {
        c: usize,
        at: usize,
    },
}

/// The syntax elements an entropy coder reads; everything else is the same for both.
pub trait Entropy {
    const CABAC: bool;
    fn mb_type(&mut self, s: &mut Slice) -> Parse<MbType>;
    fn pcm(&mut self, s: &mut Slice) -> Parse<()>;
    fn transform_8x8(&mut self, s: &mut Slice) -> Parse<bool>;
    /// prev_intra_pred_mode_flag and rem_intra_pred_mode, resolved against `predicted`.
    fn intra_mode(&mut self, s: &mut Slice, predicted: i8) -> Parse<i8>;
    fn chroma_mode(&mut self, s: &mut Slice) -> Parse<u8>;
    fn sub_mb_type(&mut self, s: &mut Slice) -> Parse<u8>;
    /// ref_idx of the partition whose top-left 4x4 block is at (x, y), below `count`.
    fn ref_idx(&mut self, s: &mut Slice, list: usize, x: usize, y: usize, count: u32) -> Parse<i8>;
    /// Both components of mvd of the partition at (x, y), as absolute values for the contexts.
    fn mvd(&mut self, s: &mut Slice, list: usize, x: usize, y: usize) -> Parse<[u8; 2]>;
    fn cbp(&mut self, s: &mut Slice, intra_nxn: bool) -> Parse<u8>;
    fn qp_delta(&mut self, s: &mut Slice) -> Parse<i64>;
    /// The block's coefficients; how many there are.
    fn block(&mut self, s: &mut Slice, block: Block, max: usize) -> Parse<u8>;
}

/// The state of one slice while its macroblocks are parsed.
pub struct Slice<'a> {
    pub mbs: &'a mut [Mb],
    pub stamp: u32,
    pub width: usize,
    /// PicSizeInMbs.
    pub size: usize,
    pub mbaff: bool,
    pub field_pic: bool,
    pub bottom_field: bool,
    pub slice_type: SliceType,
    /// ChromaArrayType.
    pub chroma: u32,
    /// The chroma planes in 4x4 blocks across and down; 0 for monochrome.
    pub wc: usize,
    pub hc: usize,
    pub bit_depth_luma: u32,
    pub bit_depth_chroma: u32,
    pub transform_8x8_mode: bool,
    pub constrained_intra: bool,
    pub direct_8x8_inference: bool,
    pub num_ref_idx: [u32; 2],
    /// x264 before build 151 wrote the 8x8 coded_block_flag contexts of 4:4:4 its own way.
    pub x264_old: bool,
    /// The current macroblock and its mb_field_decoding_flag.
    pub addr: usize,
    pub field: bool,
    pub a: Option<usize>,
    pub b: Option<usize>,
    pub pair_a: Option<usize>,
    pub pair_b: Option<usize>,
    /// Whether the previous macroblock in decoding order had a mb_qp_delta other than 0.
    pub last_dqp: bool,
    /// What the residual blocks on the left and top edge of the current macroblock see of
    /// their neighbours, per plane and row or column: the condition of coded_block_flag with
    /// CABAC, TotalCoeff or `NONE` with CAVLC. Set by `edges`.
    pub left_nz: [[u8; 4]; 3],
    pub top_nz: [[u8; 4]; 3],
    /// The same for the DC blocks, one bit per plane.
    pub left_dc: u8,
    pub top_dc: u8,
}

/// No neighbour, in `Slice::left_nz` and `top_nz` with CAVLC.
pub const NONE: u8 = 0xFF;

impl<'a> Slice<'a> {
    pub fn avail(&self, n: usize) -> bool {
        self.mbs[n].slice == self.stamp
    }

    pub fn is(&self, n: usize, kind: u8) -> bool {
        self.mbs[n].kind & kind != 0
    }

    pub fn intra(&self) -> bool {
        self.is(self.addr, INTRA)
    }

    /// Makes `addr` the current macroblock, blank and available to itself.
    pub fn start(&mut self, addr: usize) {
        self.addr = addr;
        if self.mbaff {
            let top = addr & !1;
            let pair_x = (top / 2) % self.width;
            self.pair_a = (pair_x > 0 && self.avail(top - 2)).then(|| top - 2);
            self.pair_b = (top >= 2 * self.width && self.avail(top - 2 * self.width))
                .then(|| top - 2 * self.width);
        } else {
            self.a = (!addr.is_multiple_of(self.width) && self.avail(addr - 1)).then(|| addr - 1);
            self.b =
                (addr >= self.width && self.avail(addr - self.width)).then(|| addr - self.width);
        }
        self.mbs[addr] = Mb {
            slice: self.stamp,
            ..Mb::default()
        };
    }

    /// The inferred mb_field_decoding_flag of the pair starting here (7.4.4).
    pub fn inferred_field(&self) -> bool {
        match (self.pair_a, self.pair_b) {
            (Some(a), _) => self.is(a, FIELD),
            (None, Some(b)) => self.is(b, FIELD),
            (None, None) => false,
        }
    }

    pub fn set_field(&mut self, field: bool) {
        self.field = field;
        if field {
            self.mbs[self.addr].kind |= FIELD;
        } else {
            self.mbs[self.addr].kind &= !FIELD;
        }
    }

    /// The macroblock and row that hold the sample left of row `y` of the current one, in a
    /// plane `height` samples high (6.4.12, table 6-4 for MBAFF frames).
    pub fn left(&self, y: i32, height: i32) -> Option<(usize, i32)> {
        if !self.mbaff {
            return self.a.map(|n| (n, y));
        }
        let a = self.pair_a?;
        let a_field = self.is(a, FIELD);
        let top = self.addr.is_multiple_of(2);
        let odd = (y % 2) as usize;
        Some(match (self.field, top, a_field) {
            (false, true, false) => (a, y),
            (false, true, true) => (a + odd, y >> 1),
            (false, false, false) => (a + 1, y),
            (false, false, true) => (a + odd, (y + height) >> 1),
            (true, true, false) if y < height / 2 => (a, y << 1),
            (true, true, false) => (a + 1, (y << 1) - height),
            (true, true, true) => (a, y),
            (true, false, false) if y < height / 2 => (a, (y << 1) + 1),
            (true, false, false) => (a + 1, (y << 1) + 1 - height),
            (true, false, true) => (a + 1, y),
        })
    }

    /// The macroblock that holds the samples above the current one (its last rows).
    pub fn top(&self) -> Option<usize> {
        if !self.mbaff {
            return self.b;
        }
        let top = self.addr.is_multiple_of(2);
        match (self.field, top) {
            (false, true) => self.pair_b.map(|b| b + 1),
            (false, false) => Some(self.addr - 1),
            (true, true) => self
                .pair_b
                .map(|b| if self.is(b, FIELD) { b } else { b + 1 }),
            (true, false) => self.pair_b.map(|b| b + 1),
        }
    }

    /// Macroblock-level neighbours A and B (6.4.11.1).
    pub fn mb_a(&self) -> Option<usize> {
        self.left(0, 16).map(|(n, _)| n)
    }

    pub fn mb_b(&self) -> Option<usize> {
        self.top()
    }

    /// The luma 4x4 block left of (x, y), as macroblock and raster index.
    pub fn luma_a(&self, x: usize, y: usize) -> Option<(usize, usize)> {
        if x > 0 {
            return Some((self.addr, y * 4 + x - 1));
        }
        self.left(4 * y as i32, 16)
            .map(|(n, row)| (n, (row as usize / 4) * 4 + 3))
    }

    pub fn luma_b(&self, x: usize, y: usize) -> Option<(usize, usize)> {
        if y > 0 {
            return Some((self.addr, (y - 1) * 4 + x));
        }
        self.top().map(|n| (n, 12 + x))
    }

    pub fn chroma_a(&self, x: usize, y: usize) -> Option<(usize, usize)> {
        if x > 0 {
            return Some((self.addr, y * self.wc + x - 1));
        }
        self.left(4 * y as i32, 4 * self.hc as i32)
            .map(|(n, row)| (n, (row as usize / 4) * self.wc + self.wc - 1))
    }

    pub fn chroma_b(&self, x: usize, y: usize) -> Option<(usize, usize)> {
        if y > 0 {
            return Some((self.addr, (y - 1) * self.wc + x));
        }
        self.top().map(|n| (n, (self.hc - 1) * self.wc + x))
    }

    /// The 8x8 luma block left of / above 8x8 block `b8`, as macroblock and 8x8 index.
    pub fn luma8_a(&self, b8: usize) -> Option<(usize, usize)> {
        if b8 % 2 == 1 {
            return Some((self.addr, b8 - 1));
        }
        self.left(8 * (b8 / 2) as i32, 16)
            .map(|(n, row)| (n, (row as usize / 8) * 2 + 1))
    }

    pub fn luma8_b(&self, b8: usize) -> Option<(usize, usize)> {
        if b8 >= 2 {
            return Some((self.addr, b8 - 2));
        }
        self.top().map(|n| (n, 2 + b8))
    }

    /// Fills `left_nz`, `top_nz`, `left_dc` and `top_dc` for the current macroblock, which is
    /// what makes its residual blocks cheap to put in context.
    pub fn edges(&mut self, cabac: bool) {
        let intra = self.intra();
        let value = |s: &Self, n: Option<(usize, usize)>, offset: usize| match n {
            None if cabac => u8::from(intra),
            None => NONE,
            // I_PCM counts as coded, and its TotalCoeff is 16, which is what it stores
            Some((n, i)) if cabac => u8::from(s.mbs[n].nz[offset + i] != 0),
            Some((n, i)) => s.mbs[n].nz[offset + i],
        };
        let luma_planes = if self.chroma == 3 { 3 } else { 1 };
        for plane in 0..luma_planes {
            for i in 0..4 {
                self.left_nz[plane][i] = value(self, self.luma_a(0, i), 16 * plane);
                self.top_nz[plane][i] = value(self, self.luma_b(i, 0), 16 * plane);
            }
        }
        if self.chroma == 1 || self.chroma == 2 {
            for c in 0..2 {
                for y in 0..self.hc {
                    self.left_nz[1 + c][y] = value(self, self.chroma_a(0, y), 16 + 16 * c);
                }
                for x in 0..self.wc {
                    self.top_nz[1 + c][x] = value(self, self.chroma_b(x, 0), 16 + 16 * c);
                }
            }
        }
        let dc = |s: &Self, n: Option<usize>| match n {
            None => 7 * u8::from(intra),
            Some(n) => s.mbs[n].dc,
        };
        self.left_dc = dc(self, self.mb_a());
        self.top_dc = dc(self, self.mb_b());
    }

    /// The left and upper neighbour of the 4x4 residual block at (x, y) of `plane` (0 for luma,
    /// 1 and 2 for Cb and Cr), whose plane is `width` blocks wide, as `edges` and the current
    /// macroblock hold them.
    #[inline]
    pub fn block_neighbours(&self, plane: usize, x: usize, y: usize, width: usize) -> (u8, u8) {
        let own = &self.mbs[self.addr].nz[16 * plane..16 * plane + 16];
        let at = y * width + x;
        let a = if x > 0 {
            own[at - 1]
        } else {
            self.left_nz[plane][y]
        };
        let b = if y > 0 {
            own[at - width]
        } else {
            self.top_nz[plane][x]
        };
        (a, b)
    }

    /// The coordinates ffmpeg names a macroblock by: of the top macroblock of a pair, and
    /// in frame rows for fields.
    pub fn coords(&self) -> (usize, usize) {
        if self.mbaff {
            let pair = self.addr / 2;
            return (pair % self.width, pair / self.width * 2);
        }
        let (x, y) = (self.addr % self.width, self.addr / self.width);
        if self.field_pic {
            (x, 2 * y + usize::from(self.bottom_field))
        } else {
            (x, y)
        }
    }

    fn fill_refs(&mut self, list: usize, x: usize, y: usize, w: usize, h: usize, r: i8) {
        for by in (y / 2)..(y + h).div_ceil(2) {
            for bx in (x / 2)..(x + w).div_ceil(2) {
                self.mbs[self.addr].refs[list][by * 2 + bx] = r;
            }
        }
    }

    fn fill_mvd(&mut self, list: usize, x: usize, y: usize, w: usize, h: usize, m: [u8; 2]) {
        for by in y..y + h {
            for bx in x..x + w {
                self.mbs[self.addr].mvd[list][by * 4 + bx] = m;
            }
        }
    }

    /// Stores a P_Skip or B_Skip macroblock.
    pub fn skipped(&mut self) {
        let kind = if self.slice_type.is_b() {
            SKIP | DIRECT
        } else {
            SKIP
        };
        self.mbs[self.addr].kind |= kind;
        self.last_dqp = false;
    }

    /// Intra4x4PredMode / Intra8x8PredMode predicted for the block whose top-left 4x4 block is
    /// at (x, y), from the neighbouring blocks `a` and `b` (8.3.1.1).
    fn predicted_mode(&self, a: Option<(usize, usize)>, b: Option<(usize, usize)>) -> i8 {
        let (Some((na, ia)), Some((nb, ib))) = (a, b) else {
            return 2;
        };
        let inter = |n: usize| !self.is(n, INTRA);
        if self.constrained_intra && (inter(na) || inter(nb)) {
            return 2;
        }
        let mode = |n: usize, i: usize| {
            if self.is(n, INXN) {
                self.mbs[n].ipred[i]
            } else {
                2
            }
        };
        mode(na, ia).min(mode(nb, ib))
    }

    /// Whether intra prediction may use the samples above, and those left of each row.
    fn intra_samples(&self) -> (bool, [bool; 16]) {
        let usable = |n: usize| !self.constrained_intra || self.is(n, INTRA);
        let top = self.top().is_some_and(usable);
        let mut left = [false; 16];
        for (y, row) in left.iter_mut().enumerate() {
            *row = self.left(y as i32, 16).is_some_and(|(n, _)| usable(n));
        }
        (top, left)
    }

    /// The macroblock_layer() after mb_skip_flag and mb_field_decoding_flag.
    pub fn macroblock<E: Entropy>(&mut self, e: &mut E) -> Parse<()> {
        let mb_type = e.mb_type(self)?;
        let addr = self.addr;
        let (mut cbp, mut kind) = (0u8, 0u8);
        let mut intra16 = None;
        match mb_type {
            MbType::Pcm => {
                let mb = &mut self.mbs[addr];
                mb.kind |= INTRA | PCM;
                mb.cbp = 0x2F;
                mb.dc = 7;
                mb.nz = [16; 48];
                e.pcm(self)?;
                self.last_dqp = false;
                return Ok(());
            }
            MbType::INxN => kind = INTRA | INXN,
            MbType::I16 { mode, cbp: carried } => {
                kind = INTRA | I16;
                cbp = carried;
                intra16 = Some(mode);
            }
            MbType::BDirect => kind = DIRECT,
            _ => {}
        }
        self.mbs[addr].kind |= kind;
        let mut transform_8x8 = false;
        // noSubMbPartSizeLessThan8x8Flag and the B_Direct_16x16 condition together
        let mut big_parts = true;
        match mb_type {
            MbType::INxN => {
                if self.transform_8x8_mode {
                    transform_8x8 = e.transform_8x8(self)?;
                    if transform_8x8 {
                        self.mbs[addr].kind |= T8X8;
                    }
                }
                self.intra_nxn_modes(e, transform_8x8)?;
                self.chroma_mode(e)?;
            }
            MbType::I16 { .. } => {
                // ffmpeg's numbering: vertical 2, horizontal 1, DC 0, plane 3
                let mode = [2u8, 1, 0, 3][usize::from(intra16.unwrap_or(0))];
                self.check_intra_mode(mode)?;
                self.chroma_mode(e)?;
            }
            MbType::Inter { shape, preds } => self.partitions(e, shape, preds)?,
            MbType::P8x8(ref0) => big_parts = self.sub_partitions(e, false, ref0)?,
            MbType::B8x8 => big_parts = self.sub_partitions(e, true, false)?,
            MbType::BDirect => big_parts = self.direct_8x8_inference,
            MbType::Pcm => unreachable!(),
        }
        if intra16.is_none() {
            cbp = e.cbp(self, matches!(mb_type, MbType::INxN))?;
        } else if self.chroma == 0 && cbp > 15 {
            return said("gray chroma".into());
        }
        self.mbs[addr].cbp = cbp;
        if cbp & 15 != 0
            && self.transform_8x8_mode
            && !self.intra()
            && big_parts
            && e.transform_8x8(self)?
        {
            transform_8x8 = true;
            self.mbs[addr].kind |= T8X8;
        }
        if cbp == 0 && intra16.is_none() {
            self.last_dqp = false;
            return Ok(());
        }
        let dqp = e.qp_delta(self)?;
        self.last_dqp = dqp != 0;
        self.residual(e, cbp, intra16.is_some(), transform_8x8)
    }

    fn intra_nxn_modes<E: Entropy>(&mut self, e: &mut E, transform_8x8: bool) -> Parse<()> {
        let addr = self.addr;
        if transform_8x8 {
            for b8 in 0..4 {
                let (x, y) = (2 * (b8 % 2), 2 * (b8 / 2));
                let a = if x > 0 {
                    Some((addr, y * 4 + 1))
                } else {
                    self.left(4 * y as i32, 16)
                        .map(|(n, row)| (n, (row as usize / 8) * 8 + 3))
                };
                let b = if y > 0 {
                    Some((addr, 4 + x))
                } else {
                    self.top().map(|n| (n, 12 + x))
                };
                let mode = e.intra_mode(self, self.predicted_mode(a, b))?;
                for i in [0, 1, 4, 5] {
                    self.mbs[addr].ipred[y * 4 + x + i] = mode;
                }
            }
        } else {
            for &at in &RASTER {
                let (x, y) = (at % 4, at / 4);
                let predicted = self.predicted_mode(self.luma_a(x, y), self.luma_b(x, y));
                let mode = e.intra_mode(self, predicted)?;
                self.mbs[addr].ipred[at] = mode;
            }
        }
        // ffmpeg's ff_h264_check_intra4x4_pred_mode, on the edge blocks
        const TOP: [i8; 12] = [-1, 0, 9, -1, -1, -1, -1, -1, 0, 0, 0, 0];
        const LEFT: [i8; 12] = [0, -1, 10, 0, -1, -1, -1, 0, -1, 11, 0, 0];
        let (top, left) = self.intra_samples();
        let mut modes = self.mbs[addr].ipred;
        if !top {
            for mode in &mut modes[..4] {
                let status = TOP[*mode as usize % 12];
                if status < 0 {
                    return said(format!(
                        "top block unavailable for requested intra mode {status}"
                    ));
                }
                if status > 0 {
                    *mode = status;
                }
            }
        }
        for row in 0..4 {
            if left[4 * row..4 * row + 4].iter().all(|&usable| usable) {
                continue;
            }
            let status = LEFT[modes[4 * row] as usize % 12];
            if status < 0 {
                return said(format!(
                    "left block unavailable for requested intra4x4 mode {status}"
                ));
            }
        }
        Ok(())
    }

    /// ffmpeg's ff_h264_check_intra_pred_mode, in its numbering: DC 0, horizontal 1,
    /// vertical 2, plane 3.
    fn check_intra_mode(&self, mode: u8) -> Parse<()> {
        if mode > 3 {
            return said("out of range intra chroma pred mode".into());
        }
        let (top, left) = self.intra_samples();
        let mut mode = mode as i8;
        if !top {
            mode = [4, 1, -1, -1][mode as usize];
            if mode < 0 {
                return said("top block unavailable for requested intra mode".into());
            }
        }
        if !left.iter().all(|&usable| usable) {
            mode = [5, -1, 2, -1, 6][mode as usize];
            if mode < 0 {
                return said("left block unavailable for requested intra mode".into());
            }
        }
        Ok(())
    }

    fn chroma_mode<E: Entropy>(&mut self, e: &mut E) -> Parse<()> {
        if self.chroma != 1 && self.chroma != 2 {
            return Ok(());
        }
        let mode = e.chroma_mode(self)?;
        self.check_intra_mode(mode)?;
        self.mbs[self.addr].chroma_mode = mode;
        Ok(())
    }

    fn ref_count(&self, list: usize) -> u32 {
        self.num_ref_idx[list] << u32::from(self.mbaff && self.field)
    }

    fn partitions<E: Entropy>(&mut self, e: &mut E, shape: Shape, preds: [u8; 2]) -> Parse<()> {
        let parts: &[(usize, usize, usize, usize)] = match shape {
            Shape::P16x16 => &[(0, 0, 4, 4)],
            Shape::P16x8 => &[(0, 0, 4, 2), (0, 2, 4, 2)],
            Shape::P8x16 => &[(0, 0, 2, 4), (2, 0, 2, 4)],
        };
        for list in 0..2 {
            let count = self.ref_count(list);
            for (&(x, y, w, h), pred) in parts.iter().zip(preds) {
                if pred >> list & 1 == 0 {
                    continue;
                }
                let r = if count > 1 {
                    e.ref_idx(self, list, x, y, count)?
                } else {
                    0
                };
                self.fill_refs(list, x, y, w, h, r);
            }
        }
        for list in 0..2 {
            for (&(x, y, w, h), pred) in parts.iter().zip(preds) {
                if pred >> list & 1 == 1 {
                    let m = e.mvd(self, list, x, y)?;
                    self.fill_mvd(list, x, y, w, h, m);
                }
            }
        }
        Ok(())
    }

    /// sub_mb_pred(); whether every partition is 8x8 or larger.
    fn sub_partitions<E: Entropy>(&mut self, e: &mut E, b: bool, ref0: bool) -> Parse<bool> {
        let mut subs = [(0usize, 1u8); 4];
        let mut big = true;
        let mut direct = [false; 4];
        for (i, sub) in subs.iter_mut().enumerate() {
            let t = e.sub_mb_type(self)? as usize;
            *sub = if !b {
                (t, 1)
            } else if t == 0 {
                direct[i] = true;
                (0, 0)
            } else {
                B_SUB_TYPES[t - 1]
            };
            big &= if direct[i] {
                self.direct_8x8_inference
            } else {
                sub.0 == 0
            };
        }
        for list in 0..2 {
            let count = if ref0 { 1 } else { self.ref_count(list) };
            for (i, &(_, pred)) in subs.iter().enumerate() {
                if pred >> list & 1 == 0 {
                    continue;
                }
                let (x, y) = (2 * (i % 2), 2 * (i / 2));
                let r = if count > 1 {
                    e.ref_idx(self, list, x, y, count)?
                } else {
                    0
                };
                self.mbs[self.addr].refs[list][i] = r;
            }
        }
        for list in 0..2 {
            for (i, &(shape, pred)) in subs.iter().enumerate() {
                if pred >> list & 1 == 0 {
                    continue;
                }
                let (x, y) = (2 * (i % 2), 2 * (i / 2));
                for &(dx, dy, w, h) in SUB_PARTS[shape] {
                    let m = e.mvd(self, list, x + dx, y + dy)?;
                    self.fill_mvd(list, x + dx, y + dy, w, h, m);
                }
            }
        }
        Ok(big)
    }

    fn residual<E: Entropy>(
        &mut self,
        e: &mut E,
        cbp: u8,
        intra16: bool,
        transform_8x8: bool,
    ) -> Parse<()> {
        self.edges(E::CABAC);
        self.residual_luma(e, 0, cbp, intra16, transform_8x8)?;
        match self.chroma {
            1 | 2 => {
                let chroma = cbp >> 4;
                let dc_max = 2 * self.hc;
                if chroma & 3 != 0 {
                    for c in 0..2 {
                        if e.block(self, Block::ChromaDc { c }, dc_max)? > 0 {
                            self.mbs[self.addr].dc |= 2 << c;
                        }
                    }
                }
                if chroma & 2 != 0 {
                    for c in 0..2 {
                        for at in 0..self.wc * self.hc {
                            let count = e.block(self, Block::ChromaAc { c, at }, 15)?;
                            self.mbs[self.addr].nz[16 + 16 * c + at] = count;
                        }
                    }
                }
            }
            3 => {
                self.residual_luma(e, 1, cbp, intra16, transform_8x8)?;
                self.residual_luma(e, 2, cbp, intra16, transform_8x8)?;
            }
            _ => {}
        }
        Ok(())
    }

    fn residual_luma<E: Entropy>(
        &mut self,
        e: &mut E,
        plane: usize,
        cbp: u8,
        intra16: bool,
        transform_8x8: bool,
    ) -> Parse<()> {
        let addr = self.addr;
        if intra16 && e.block(self, Block::LumaDc { plane }, 16)? > 0 {
            self.mbs[addr].dc |= 1 << plane;
        }
        for b8 in 0..4 {
            if cbp >> b8 & 1 == 0 {
                continue;
            }
            let corner = (b8 / 2) * 8 + (b8 % 2) * 2;
            if transform_8x8 && E::CABAC {
                let count = e.block(self, Block::Luma8x8 { plane, at: corner }, 64)?;
                for i in [0, 1, 4, 5] {
                    self.mbs[addr].nz[16 * plane + corner + i] = count;
                }
                continue;
            }
            for i in [0, 1, 4, 5] {
                let at = corner + i;
                let (block, max) = if intra16 {
                    (
                        Block::Luma4x4 {
                            plane,
                            at,
                            ac: true,
                        },
                        15,
                    )
                } else {
                    (
                        Block::Luma4x4 {
                            plane,
                            at,
                            ac: false,
                        },
                        16,
                    )
                };
                let count = e.block(self, block, max)?;
                self.mbs[addr].nz[16 * plane + at] = count;
            }
        }
        Ok(())
    }
}

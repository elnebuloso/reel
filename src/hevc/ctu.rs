// SPDX-License-Identifier: LGPL-2.1-or-later
//
// Derived from FFmpeg 6.1.1, rewritten in Rust and changed for reel in 2026. From:
//   libavcodec/hevcdec.c
//   libavcodec/hevc_cabac.c
//
// Copyright (C) 2012 - 2013 Guillaume Martres
// Copyright (C) 2012 - 2013 Mickael Raulet
// Copyright (C) 2012 - 2013 Gildas Cocherel
// Copyright (C) 2012 - 2013 Wassim Hamidouche

//! The slice segment data (ITU-T H.265 7.3.8): every coding tree unit parsed to its last bin
//! the way ffmpeg 6.1's `hevcdec.c` and `hevc_cabac.c` read it, without predicting or
//! transforming a single sample. Only what decides how the next bins are read is kept: the
//! depth, skip flag and intra mode of the blocks around, and the CABAC contexts.

use crate::bitstream::Bits;
use crate::cabac::{Cabac, PEEKED, context};

use super::contexts::INIT_VALUES;
use super::ps::{Pps, Sps};
use super::slice::{SliceHeader, SliceType};

// The first context of each syntax element, as ffmpeg's `elem_offset` counts them.
const SAO_MERGE: usize = 0;
const SAO_TYPE: usize = 1;
const SPLIT_CU: usize = 2;
const TRANSQUANT_BYPASS: usize = 5;
const SKIP: usize = 6;
const CU_QP_DELTA: usize = 9;
const PRED_MODE: usize = 12;
const PART_MODE: usize = 13;
const PREV_INTRA_LUMA: usize = 17;
const INTRA_CHROMA: usize = 18;
const MERGE_FLAG: usize = 20;
const MERGE_IDX: usize = 21;
const INTER_PRED_IDC: usize = 22;
const REF_IDX: usize = 27;
const MVD_GREATER0: usize = 31;
const MVD_GREATER1: usize = 33;
const MVP: usize = 35;
const NO_RESIDUAL: usize = 36;
const SPLIT_TRANSFORM: usize = 37;
const CBF_LUMA: usize = 40;
const CBF_CHROMA: usize = 42;
const TRANSFORM_SKIP: usize = 47;
const EXPLICIT_RDPCM: usize = 49;
const EXPLICIT_RDPCM_DIR: usize = 51;
const LAST_X_PREFIX: usize = 53;
const LAST_Y_PREFIX: usize = 71;
const SIG_GROUP: usize = 89;
const SIG: usize = 93;
const GREATER1: usize = 137;
const GREATER2: usize = 161;
const RES_SCALE_ABS: usize = 167;
const RES_SCALE_SIGN: usize = 175;
const CHROMA_QP_OFFSET_FLAG: usize = 177;
const CHROMA_QP_OFFSET_IDX: usize = 178;
const CONTEXTS: usize = 179;

const INTRA_DC: u8 = 1;
/// ffmpeg's AVERROR_INVALIDDATA, which it takes for a cu_qp_delta it could not read.
const INVALID_DATA: i64 = -1_145_981_432;

/// The up-right diagonal scan of 6.5.3 for a block of `SIZE` x `SIZE`, as (x, y).
const fn diagonal<const N: usize>(size: usize) -> [(u8, u8); N] {
    let mut scan = [(0u8, 0u8); N];
    let (mut i, mut x, mut y) = (0usize, 0i32, 0i32);
    while i < N {
        while y >= 0 {
            if (x as usize) < size && (y as usize) < size {
                scan[i] = (x as u8, y as u8);
                i += 1;
            }
            y -= 1;
            x += 1;
        }
        y = x;
        x = 0;
    }
    scan
}

const DIAG_2X2: [(u8, u8); 4] = diagonal::<4>(2);
const DIAG_4X4: [(u8, u8); 16] = diagonal::<16>(4);
const DIAG_8X8: [(u8, u8); 64] = diagonal::<64>(8);
/// The horizontal scan of a 2x2 and a 4x4 block; read with x and y swapped, the vertical one.
const HORIZ_2X2: [(u8, u8); 4] = [(0, 0), (1, 0), (0, 1), (1, 1)];
const HORIZ_4X4: [(u8, u8); 16] = {
    let mut scan = [(0u8, 0u8); 16];
    let mut i = 0;
    while i < 16 {
        scan[i] = ((i % 4) as u8, (i / 4) as u8);
        i += 1;
    }
    scan
};

/// The position in a diagonal scan of each (x, y), indexed `[y][x]`.
const fn inverse<const S: usize, const N: usize>(scan: [(u8, u8); N]) -> [[u8; S]; S] {
    let mut inv = [[0u8; S]; S];
    let mut i = 0;
    while i < N {
        inv[scan[i].1 as usize][scan[i].0 as usize] = i as u8;
        i += 1;
    }
    inv
}

const DIAG_2X2_INV: [[u8; 2]; 2] = inverse::<2, 4>(DIAG_2X2);
const DIAG_4X4_INV: [[u8; 4]; 4] = inverse::<4, 16>(DIAG_4X4);
const DIAG_8X8_INV: [[u8; 8]; 8] = inverse::<8, 64>(DIAG_8X8);

/// sigCtx by position in a 4x4 group, as ffmpeg's `ctx_idx_map`: for 4x4 blocks, for the three
/// patterns of coded groups to the right and below, and for transform-skip contexts.
const CTX_IDX_MAP: [u8; 80] = [
    0, 1, 4, 5, 2, 3, 4, 5, 6, 6, 8, 8, 7, 7, 8, 8, //
    1, 1, 1, 0, 1, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, //
    2, 2, 2, 2, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0, //
    2, 1, 0, 0, 2, 1, 0, 0, 2, 1, 0, 0, 2, 1, 0, 0, //
    2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2,
];

/// The chroma mode by luma mode for 4:2:2 (table 8-3), as ffmpeg's `tab_mode_idx`.
const MODE_422: [u8; 35] = [
    0, 1, 2, 2, 2, 2, 3, 5, 7, 8, 10, 12, 13, 15, 17, 18, 19, 20, 21, 22, 23, 23, 24, 24, 25, 25,
    26, 27, 27, 28, 28, 29, 29, 30, 31,
];

/// The rows of `CTX_IDX_MAP` in the order each `Scan` reads a group, so the next bin needs no
/// coordinates.
const SIG_CTX: [[[u8; 16]; 5]; 3] = {
    let mut table = [[[0u8; 16]; 5]; 3];
    let mut i = 0;
    while i < 3 * 5 * 16 {
        let (scan, row, n) = (i / 80, i / 16 % 5, i % 16);
        let (x, y) = match scan {
            0 => DIAG_4X4[n],
            1 => HORIZ_4X4[n],
            _ => (HORIZ_4X4[n].1, HORIZ_4X4[n].0),
        };
        table[scan][row][n] = CTX_IDX_MAP[row * 16 + y as usize * 4 + x as usize];
        i += 1;
    }
    table
};

#[derive(Clone, Copy, PartialEq)]
enum Scan {
    Diagonal,
    Horizontal,
    Vertical,
}

#[derive(Clone, Copy, PartialEq)]
enum Part {
    Whole,
    Wide,
    Tall,
    Quarters,
    WideUp,
    WideDown,
    TallLeft,
    TallRight,
}

/// What a 4x4 block of the picture leaves for the blocks after it.
#[derive(Clone, Copy, Default)]
pub struct Cell {
    depth: u8,
    skip: bool,
    mode: u8,
}

/// The CABAC contexts and Rice statistics kept for a later CTU.
#[derive(Clone, Copy)]
struct Saved {
    contexts: [u8; CONTEXTS],
    stat: [u8; 4],
}

impl Default for Saved {
    fn default() -> Self {
        Saved {
            contexts: [0; CONTEXTS],
            stat: [0; 4],
        }
    }
}

/// What a thread keeps of the picture it parses, from one slice segment to the next.
#[derive(Default)]
pub struct Picture {
    cells: Vec<Cell>,
    /// The picture stamp above the SliceAddrRs of the slice each CTB was parsed in.
    ctbs: Vec<u64>,
    stamp: u32,
    /// The storage of 9.3.2.4 for wavefront rows and for dependent slice segments.
    wpp: Saved,
    dependent: Saved,
}

impl Picture {
    /// Forgets every CTB of the picture before, sized for this SPS.
    pub fn start(&mut self, sps: &Sps) {
        let cells = (sps.width as usize >> 2) * (sps.height as usize >> 2);
        if self.cells.len() < cells {
            self.cells.resize(cells, Cell::default());
        }
        let ctbs = (sps.ctb_width * sps.ctb_height) as usize;
        if self.ctbs.len() < ctbs {
            self.ctbs.resize(ctbs, 0);
        }
        self.stamp = self.stamp.wrapping_add(1).max(1);
    }
}

/// A slice segment that breaks the syntax, with what ffmpeg says on the way.
pub struct Broken(pub Vec<String>);

/// Parses the slice data of a segment whose header `header` ends inside `data`, an RBSP whose
/// stop bit is bit `end`. Gives the number of CTBs covered; on a break the lines to say,
/// the last naming the CTB, in `Broken`. Remarks ffmpeg makes and parses on after land in
/// `said`.
pub fn slice_data(
    data: &[u8],
    end: usize,
    header: &SliceHeader,
    picture: &mut Picture,
    said: &mut Vec<String>,
) -> Result<usize, Broken> {
    let pps = &*header.pps;
    let sps = &*pps.sps;
    let width = sps.ctb_width as usize;
    let total = width * sps.ctb_height as usize;
    let me = u64::from(picture.stamp) << 32 | u64::from(header.slice_address);
    let first = pps.rs_to_ts[header.segment_address as usize] as usize;
    if header.dependent && picture.ctbs[pps.ts_to_rs[first - 1] as usize] != me {
        return Err(Broken(vec!["Previous slice segment missing".into()]));
    }
    let at = |ts: usize| {
        let rs = pps.ts_to_rs[ts] as usize;
        (rs % width, rs / width)
    };
    let fail = |ts: usize, mut lines: Vec<String>| {
        let (x, y) = at(ts);
        lines.push(format!("error while decoding CTB {x} {y}"));
        Broken(lines)
    };
    // byte_alignment(): a one, then zeros
    let mut bits = Bits::new(data, end);
    bits.seek(header.end);
    if !bits.bit() {
        return Err(fail(first, Vec::new()));
    }
    while !bits.byte_aligned() {
        if bits.bit() {
            return Err(fail(first, Vec::new()));
        }
    }
    let initial = initial_contexts(header);
    let mut ctu = Ctu {
        engine: Cabac::new(data, bits.position() / 8),
        contexts: initial.contexts,
        stat: [0; 4],
        sps,
        pps,
        header,
        stride: sps.width as usize >> 2,
        cells: &mut picture.cells,
        left: false,
        up: false,
        said,
        depth: 0,
        qp_delta_coded: false,
        chroma_offset_coded: false,
        bypass: false,
        intra: true,
        part: Part::Whole,
        intra_split: false,
        max_trafo_depth: 0,
        merge: false,
        modes: [INTRA_DC; 4],
        modes_c: [INTRA_DC; 4],
        chroma_modes: [4; 4],
        mode: INTRA_DC,
        mode_c: INTRA_DC,
        chroma_mode: 4,
    };
    let ctb_size = 1usize << sps.log2_ctb;
    let mut covered = 0;
    let mut ts = first;
    loop {
        let rs = pps.ts_to_rs[ts] as usize;
        let (x, y) = (rs % width, rs / width);
        let tile = pps.tile_id[ts];
        let same_tile = |rs: usize| pps.tile_id[pps.rs_to_ts[rs] as usize] == tile;
        picture.ctbs[rs] = me;
        let wpp_row = pps.entropy_coding_sync && x == pps.column_start[x] as usize;
        let state = if ts == 0 || tile != pps.tile_id[ts - 1] {
            initial
        } else if wpp_row {
            let available = y > 0
                && x + 1 < width
                && picture.ctbs[rs - width + 1] == me
                && same_tile(rs - width + 1);
            if available { picture.wpp } else { initial }
        } else if ts == first && header.dependent {
            picture.dependent
        } else if ts == first {
            initial
        } else {
            Saved {
                contexts: ctu.contexts,
                stat: ctu.stat,
            }
        };
        ctu.contexts = state.contexts;
        ctu.stat = state.stat;
        ctu.left = x > 0 && picture.ctbs[rs - 1] == me && same_tile(rs - 1);
        ctu.up = y > 0 && picture.ctbs[rs - width] == me && same_tile(rs - width);
        ctu.sao(x, y);
        let (x0, y0) = (x * ctb_size, y * ctb_size);
        if let Err(Broken(lines)) = ctu.coding_quadtree(x0 as u32, y0 as u32, sps.log2_ctb, 0) {
            return Err(fail(ts, lines));
        }
        if ctu.engine.position() > (data.len() + 2) * 8 {
            return Err(fail(ts, Vec::new()));
        }
        covered += 1;
        let last = ctu.engine.terminate() == 1;
        if pps.entropy_coding_sync && x == pps.column_start[x] as usize + 1 {
            picture.wpp = Saved {
                contexts: ctu.contexts,
                stat: ctu.stat,
            };
        }
        if last {
            if pps.dependent_slice_segments {
                picture.dependent = Saved {
                    contexts: ctu.contexts,
                    stat: ctu.stat,
                };
            }
            // the last bin's last bit is the rbsp_stop_one_bit; bytes behind it are let pass, as
            // ffmpeg lets them: a conformance stream carries one, and a check that refuses them
            // finds no more damage in bent films
            if ctu.engine.position() > end + 1 {
                return Err(fail(ts, Vec::new()));
            }
            return Ok(covered);
        }
        ts += 1;
        if ts >= total {
            return Err(fail(ts - 1, Vec::new()));
        }
        let (next_x, _) = at(ts);
        let new_tile = pps.tiles && pps.tile_id[ts] != tile;
        let new_row = pps.entropy_coding_sync && next_x == pps.column_start[next_x] as usize;
        if new_tile || new_row {
            // end_of_subset_one_bit, then byte_alignment() up to the next substream
            if ctu.engine.terminate() != 1 {
                return Err(fail(ts - 1, Vec::new()));
            }
            ctu.engine = Cabac::new(data, ctu.engine.position().div_ceil(8));
        }
    }
}

/// The contexts of 9.3.2.2 for the slice's initType and QP.
fn initial_contexts(header: &SliceHeader) -> Saved {
    let kind = match header.slice_type {
        SliceType::I => 0,
        SliceType::P => 1 + usize::from(header.cabac_init),
        SliceType::B => 2 - usize::from(header.cabac_init),
    };
    let qp = header.slice_qp.clamp(0, 51) as i32;
    let mut saved = Saved::default();
    for (state, &value) in saved.contexts.iter_mut().zip(&INIT_VALUES[kind]) {
        let m = i32::from(value >> 4) * 5 - 45;
        let n = (i32::from(value & 15) << 3) - 16;
        *state = context((((m * qp) >> 4) + n).clamp(1, 126));
    }
    saved
}

struct Ctu<'a, 'p> {
    engine: Cabac<'a>,
    contexts: [u8; CONTEXTS],
    /// StatCoeff of persistent Rice adaptation.
    stat: [u8; 4],
    sps: &'p Sps,
    pps: &'p Pps,
    header: &'p SliceHeader,
    cells: &'p mut [Cell],
    stride: usize,
    /// Whether the CTB to the left and the one above are in the same slice and tile.
    left: bool,
    up: bool,
    said: &'p mut Vec<String>,
    // the coding unit being parsed
    depth: u32,
    qp_delta_coded: bool,
    chroma_offset_coded: bool,
    bypass: bool,
    intra: bool,
    part: Part,
    intra_split: bool,
    max_trafo_depth: u32,
    merge: bool,
    modes: [u8; 4],
    modes_c: [u8; 4],
    chroma_modes: [u8; 4],
    // the transform unit being parsed
    mode: u8,
    mode_c: u8,
    chroma_mode: u8,
}

type Parsed<T> = Result<T, Broken>;

impl Ctu<'_, '_> {
    #[inline(always)]
    fn bin(&mut self, ctx: usize) -> bool {
        self.engine.decision(&mut self.contexts[ctx]) == 1
    }

    #[inline(always)]
    fn bypass(&mut self) -> bool {
        self.engine.bypass() == 1
    }

    fn bypass_bits(&mut self, count: u32) -> u32 {
        self.engine.bypass_bits(count)
    }

    fn cell(&self, x: u32, y: u32) -> Cell {
        self.cells[(y as usize >> 2) * self.stride + (x as usize >> 2)]
    }

    /// Sets what `with` changes in every 4x4 block of the w x h rectangle at (x0, y0).
    fn fill(&mut self, x0: u32, y0: u32, w: u32, h: u32, with: impl Fn(&mut Cell)) {
        for y in (y0 >> 2)..((y0 + h).max(y0 + 4) >> 2) {
            let row = y as usize * self.stride;
            for x in (x0 >> 2)..((x0 + w).max(x0 + 4) >> 2) {
                with(&mut self.cells[row + x as usize]);
            }
        }
    }

    fn ctb_mask(&self) -> u32 {
        (1 << self.sps.log2_ctb) - 1
    }

    /// sao() of 7.3.8.3. Merged parameters are copied, not read.
    fn sao(&mut self, rx: usize, ry: usize) {
        let header = self.header;
        if !header.sao_luma && !header.sao_chroma {
            return;
        }
        let mut merged = rx > 0 && self.left && self.bin(SAO_MERGE);
        merged = merged || (ry > 0 && self.up && self.bin(SAO_MERGE));
        if merged {
            return;
        }
        let components = if self.sps.chroma_format_idc == 0 {
            1
        } else {
            3
        };
        let longest = (1 << (self.sps.bit_depth.min(10) - 5)) - 1;
        let mut chroma_kind = 0;
        for c in 0..components {
            if !(if c == 0 {
                header.sao_luma
            } else {
                header.sao_chroma
            }) {
                continue;
            }
            // 0 not applied, 1 band offset, 2 edge offset
            let kind = if c == 2 {
                chroma_kind
            } else if !self.bin(SAO_TYPE) {
                0
            } else if !self.bypass() {
                1
            } else {
                2
            };
            if c == 1 {
                chroma_kind = kind;
            }
            if kind == 0 {
                continue;
            }
            let mut offsets = [0; 4];
            for offset in &mut offsets {
                while *offset < longest && self.bypass() {
                    *offset += 1;
                }
            }
            if kind == 1 {
                for offset in offsets {
                    if offset != 0 {
                        self.bypass();
                    }
                }
                self.bypass_bits(5);
            } else if c != 2 {
                self.bypass_bits(2);
            }
        }
    }

    fn coding_quadtree(&mut self, x0: u32, y0: u32, log2: u32, depth: u32) -> Parsed<()> {
        let (sps, pps) = (self.sps, self.pps);
        self.depth = depth;
        let size = 1 << log2;
        let split = if x0 + size <= sps.width && y0 + size <= sps.height && log2 > sps.log2_min_cb {
            let mut inc = 0;
            if self.left || x0 & self.ctb_mask() != 0 {
                inc += usize::from(u32::from(self.cell(x0 - 1, y0).depth) > depth);
            }
            if self.up || y0 & self.ctb_mask() != 0 {
                inc += usize::from(u32::from(self.cell(x0, y0 - 1).depth) > depth);
            }
            self.bin(SPLIT_CU + inc)
        } else {
            log2 > sps.log2_min_cb
        };
        if pps.cu_qp_delta && log2 >= sps.log2_ctb - pps.diff_cu_qp_delta_depth {
            self.qp_delta_coded = false;
        }
        if self.header.cu_chroma_qp_offset
            && log2
                >= sps
                    .log2_ctb
                    .saturating_sub(pps.diff_cu_chroma_qp_offset_depth)
        {
            self.chroma_offset_coded = false;
        }
        if !split {
            return self.coding_unit(x0, y0, log2);
        }
        let half = size / 2;
        let (x1, y1) = (x0 + half, y0 + half);
        self.coding_quadtree(x0, y0, log2 - 1, depth + 1)?;
        if x1 < sps.width {
            self.coding_quadtree(x1, y0, log2 - 1, depth + 1)?;
        }
        if y1 < sps.height {
            self.coding_quadtree(x0, y1, log2 - 1, depth + 1)?;
        }
        if x1 < sps.width && y1 < sps.height {
            self.coding_quadtree(x1, y1, log2 - 1, depth + 1)?;
        }
        Ok(())
    }

    fn coding_unit(&mut self, x0: u32, y0: u32, log2: u32) -> Parsed<()> {
        let sps = self.sps;
        let size = 1 << log2;
        self.intra = true;
        self.part = Part::Whole;
        self.intra_split = false;
        self.modes = [INTRA_DC; 4];
        self.bypass = self.pps.transquant_bypass && self.bin(TRANSQUANT_BYPASS);
        let mut skip = false;
        if self.header.slice_type != SliceType::I {
            let mut inc = 0;
            if self.left || x0 & self.ctb_mask() != 0 {
                inc += usize::from(self.cell(x0 - 1, y0).skip);
            }
            if self.up || y0 & self.ctb_mask() != 0 {
                inc += usize::from(self.cell(x0, y0 - 1).skip);
            }
            skip = self.bin(SKIP + inc);
            self.intra = false;
        }
        self.fill(x0, y0, size, size, |cell| cell.skip = skip);
        if skip {
            self.prediction_unit(size, size, true);
            self.fill(x0, y0, size, size, |cell| cell.mode = INTRA_DC);
        } else {
            if self.header.slice_type != SliceType::I {
                self.intra = self.bin(PRED_MODE);
            }
            if !self.intra || log2 == sps.log2_min_cb {
                self.part = self.part_mode(log2);
                self.intra_split = self.part == Part::Quarters && self.intra;
            }
            let mut pcm = false;
            if self.intra {
                if let Some(range) = &sps.pcm
                    && self.part == Part::Whole
                    && (range.log2_min..=range.log2_max).contains(&log2)
                {
                    pcm = self.engine.terminate() == 1;
                }
                if pcm {
                    self.fill(x0, y0, size, size, |cell| cell.mode = INTRA_DC);
                    self.pcm_sample(log2)?;
                } else {
                    self.intra_prediction_unit(x0, y0, log2);
                }
            } else {
                self.fill(x0, y0, size, size, |cell| cell.mode = INTRA_DC);
                let (q, h) = (size / 4, size / 2);
                // width and height of each prediction unit, in order
                let units: &[(u32, u32)] = match self.part {
                    Part::Whole => &[(size, size)],
                    Part::Wide => &[(size, h), (size, h)],
                    Part::Tall => &[(h, size), (h, size)],
                    Part::WideUp => &[(size, q), (size, size - q)],
                    Part::WideDown => &[(size, size - q), (size, q)],
                    Part::TallLeft => &[(q, size), (size - q, size)],
                    Part::TallRight => &[(size - q, size), (q, size)],
                    Part::Quarters => &[(h, h); 4],
                };
                for &(w, hh) in units {
                    self.prediction_unit(w, hh, false);
                }
            }
            if !pcm {
                let root_cbf =
                    self.intra || (self.part == Part::Whole && self.merge) || self.bin(NO_RESIDUAL);
                if root_cbf {
                    self.max_trafo_depth = if self.intra {
                        sps.max_depth_intra + u32::from(self.intra_split)
                    } else {
                        sps.max_depth_inter
                    };
                    self.transform_tree(log2, 0, 0, [false; 2], [false; 2])?;
                }
            }
        }
        let depth = self.depth as u8;
        self.fill(x0, y0, size, size, |cell| cell.depth = depth);
        Ok(())
    }

    fn part_mode(&mut self, log2: u32) -> Part {
        if self.bin(PART_MODE) {
            return Part::Whole;
        }
        if log2 == self.sps.log2_min_cb {
            if self.intra {
                return Part::Quarters;
            }
            if self.bin(PART_MODE + 1) {
                return Part::Wide;
            }
            if log2 == 3 || self.bin(PART_MODE + 2) {
                return Part::Tall;
            }
            return Part::Quarters;
        }
        if !self.sps.amp {
            return if self.bin(PART_MODE + 1) {
                Part::Wide
            } else {
                Part::Tall
            };
        }
        if self.bin(PART_MODE + 1) {
            if self.bin(PART_MODE + 3) {
                Part::Wide
            } else if self.bypass() {
                Part::WideDown
            } else {
                Part::WideUp
            }
        } else if self.bin(PART_MODE + 3) {
            Part::Tall
        } else if self.bypass() {
            Part::TallRight
        } else {
            Part::TallLeft
        }
    }

    /// pcm_sample(): the samples are skipped and the engine starts again behind them.
    fn pcm_sample(&mut self, log2: u32) -> Parsed<()> {
        let sps = self.sps;
        let pcm = sps.pcm.as_ref().unwrap();
        let size = 1usize << log2;
        let mut length = size * size * pcm.bit_depth as usize;
        if sps.chroma_format_idc != 0 {
            let (hs, vs) = shifts(sps.chroma_format_idc);
            length += 2 * (size >> hs) * (size >> vs) * pcm.bit_depth_chroma as usize;
        }
        let next = self.engine.position().div_ceil(8) + length.div_ceil(8);
        if next > self.engine.data().len() {
            return Err(Broken(Vec::new()));
        }
        self.engine = Cabac::new(self.engine.data(), next);
        Ok(())
    }

    fn intra_prediction_unit(&mut self, x0: u32, y0: u32, log2: u32) {
        let split = u32::from(self.part == Part::Quarters);
        let size = (1 << log2) >> split;
        let side = split as usize + 1;
        let mut prev = [false; 4];
        for flag in prev.iter_mut().take(side * side) {
            *flag = self.bin(PREV_INTRA_LUMA);
        }
        for i in 0..side {
            for j in 0..side {
                let index = 2 * i + j;
                let value = if prev[index] {
                    let mut mpm = 0;
                    while mpm < 2 && self.bypass() {
                        mpm += 1;
                    }
                    mpm
                } else {
                    self.bypass_bits(5)
                };
                let (x, y) = (x0 + size * j as u32, y0 + size * i as u32);
                self.modes[index] = self.luma_mode(x, y, size, prev[index], value);
            }
        }
        const CHROMA: [u8; 4] = [0, 26, 10, 1];
        let derive = |mode: u8, chroma: u8| match chroma {
            4 => mode,
            _ if mode == CHROMA[chroma as usize] => 34,
            _ => CHROMA[chroma as usize],
        };
        match self.sps.chroma_format_idc {
            3 => {
                for index in [0, 1, 2, 3].into_iter().take(side * side) {
                    let index = if side == 1 { 0 } else { index };
                    let chroma = self.chroma_pred_mode();
                    self.chroma_modes[index] = chroma;
                    self.modes_c[index] = derive(self.modes[index], chroma);
                }
            }
            2 => {
                let chroma = self.chroma_pred_mode();
                self.chroma_modes[0] = chroma;
                self.modes_c[0] = MODE_422[derive(self.modes[0], chroma) as usize];
            }
            1 => {
                let chroma = self.chroma_pred_mode();
                self.chroma_modes[0] = chroma;
                self.modes_c[0] = derive(self.modes[0], chroma);
            }
            _ => {}
        }
    }

    fn chroma_pred_mode(&mut self) -> u8 {
        if !self.bin(INTRA_CHROMA) {
            return 4;
        }
        self.bypass_bits(2) as u8
    }

    /// IntraPredModeY of 8.4.2 from the candidates left and above, written into the blocks.
    fn luma_mode(&mut self, x0: u32, y0: u32, size: u32, mpm: bool, value: u32) -> u8 {
        let mask = self.ctb_mask();
        // the candidate above is not taken across the CTB row
        let up = if y0 & mask != 0 {
            self.cell(x0, y0 - 1).mode
        } else {
            INTRA_DC
        };
        let left = if self.left || x0 & mask != 0 {
            self.cell(x0 - 1, y0).mode
        } else {
            INTRA_DC
        };
        let mut candidates = if left == up {
            if left < 2 {
                [0, 1, 26]
            } else {
                [left, 2 + ((left + 29) & 31), 2 + ((left - 1) & 31)]
            }
        } else {
            let third = if left != 0 && up != 0 {
                0
            } else if left != 1 && up != 1 {
                1
            } else {
                26
            };
            [left, up, third]
        };
        let mode = if mpm {
            candidates[value as usize]
        } else {
            candidates.sort_unstable();
            let mut mode = value as u8;
            for candidate in candidates {
                if mode >= candidate {
                    mode += 1;
                }
            }
            mode
        };
        self.fill(x0, y0, size, size, |cell| cell.mode = mode);
        mode
    }

    fn prediction_unit(&mut self, w: u32, h: u32, skip: bool) {
        if !skip {
            self.merge = self.bin(MERGE_FLAG);
        }
        if skip || self.merge {
            if self.header.max_num_merge_cand > 1 {
                self.merge_idx();
            }
            return;
        }
        // 0 list 0, 1 list 1, 2 both
        let direction = if self.header.slice_type != SliceType::B {
            0
        } else if w + h == 12 {
            u32::from(self.bin(INTER_PRED_IDC + 4))
        } else if self.bin(INTER_PRED_IDC + self.depth as usize) {
            2
        } else {
            u32::from(self.bin(INTER_PRED_IDC + 4))
        };
        if direction != 1 {
            self.ref_idx(self.header.num_ref_idx[0]);
            self.mvd();
            self.bin(MVP);
        }
        if direction != 0 {
            self.ref_idx(self.header.num_ref_idx[1]);
            if !(self.header.mvd_l1_zero && direction == 2) {
                self.mvd();
            }
            self.bin(MVP);
        }
    }

    fn merge_idx(&mut self) {
        if self.bin(MERGE_IDX) {
            let mut index = 1;
            while index < self.header.max_num_merge_cand - 1 && self.bypass() {
                index += 1;
            }
        }
    }

    fn ref_idx(&mut self, count: u32) {
        if count == 0 {
            return;
        }
        let max = count - 1;
        let mut index = 0;
        while index < max.min(2) && self.bin(REF_IDX + index as usize) {
            index += 1;
        }
        if index == 2 {
            while index < max && self.bypass() {
                index += 1;
            }
        }
    }

    /// mvd_coding() of 7.3.8.9.
    fn mvd(&mut self) {
        let x = u32::from(self.bin(MVD_GREATER0));
        let y = u32::from(self.bin(MVD_GREATER0));
        let x = if x == 1 {
            x + u32::from(self.bin(MVD_GREATER1 + 1))
        } else {
            0
        };
        let y = if y == 1 {
            y + u32::from(self.bin(MVD_GREATER1 + 1))
        } else {
            0
        };
        for greater in [x, y] {
            match greater {
                2 => {
                    let mut k = 1;
                    while k < 31 && self.bypass() {
                        k += 1;
                    }
                    if k == 31 {
                        self.said.push(format!("CABAC_MAX_BIN : {k}"));
                        continue;
                    }
                    self.bypass_bits(k);
                    self.bypass();
                }
                1 => {
                    self.bypass();
                }
                _ => {}
            }
        }
    }

    fn transform_tree(
        &mut self,
        log2: u32,
        depth: u32,
        block: usize,
        parent_cb: [bool; 2],
        parent_cr: [bool; 2],
    ) -> Parsed<()> {
        let sps = self.sps;
        let chroma = sps.chroma_format_idc;
        let (mut cb, mut cr) = (parent_cb, parent_cr);
        if self.intra_split {
            if depth == 1 {
                self.mode = self.modes[block];
                let at = if chroma == 3 { block } else { 0 };
                self.mode_c = self.modes_c[at];
                self.chroma_mode = self.chroma_modes[at];
            }
        } else {
            self.mode = self.modes[0];
            self.mode_c = self.modes_c[0];
            self.chroma_mode = self.chroma_modes[0];
        }
        let split = if log2 <= sps.log2_max_tb
            && log2 > sps.log2_min_tb
            && depth < self.max_trafo_depth
            && !(self.intra_split && depth == 0)
        {
            self.bin(SPLIT_TRANSFORM + 5 - log2 as usize)
        } else {
            let inter_split =
                sps.max_depth_inter == 0 && !self.intra && self.part != Part::Whole && depth == 0;
            log2 > sps.log2_max_tb || (self.intra_split && depth == 0) || inter_split
        };
        if chroma != 0 && (log2 > 2 || chroma == 3) {
            for flags in [&mut cb, &mut cr] {
                if depth == 0 || flags[0] {
                    flags[0] = self
                        .engine
                        .decision(&mut self.contexts[CBF_CHROMA + depth as usize])
                        == 1;
                    if chroma == 2 && (!split || log2 == 3) {
                        flags[1] = self
                            .engine
                            .decision(&mut self.contexts[CBF_CHROMA + depth as usize])
                            == 1;
                    }
                }
            }
        }
        if split {
            for index in 0..4 {
                self.transform_tree(log2 - 1, depth + 1, index, cb, cr)?;
            }
            return Ok(());
        }
        let luma =
            !(self.intra || depth != 0 || cb[0] || cr[0] || (chroma == 2 && (cb[1] || cr[1])))
                || self.bin(CBF_LUMA + usize::from(depth == 0));
        self.transform_unit(log2, block, luma, cb, cr)
    }

    fn transform_unit(
        &mut self,
        log2: u32,
        block: usize,
        luma: bool,
        cb: [bool; 2],
        cr: [bool; 2],
    ) -> Parsed<()> {
        let sps = self.sps;
        let chroma = sps.chroma_format_idc;
        let any_chroma = cb[0] || cr[0] || (chroma == 2 && (cb[1] || cr[1]));
        if !luma && !any_chroma {
            return Ok(());
        }
        if self.pps.cu_qp_delta && !self.qp_delta_coded {
            self.cu_qp_delta()?;
            self.qp_delta_coded = true;
        }
        if self.header.cu_chroma_qp_offset
            && any_chroma
            && !self.bypass
            && !self.chroma_offset_coded
        {
            if self.bin(CHROMA_QP_OFFSET_FLAG) && self.pps.chroma_qp_offset_list_len_minus1 > 0 {
                let longest = self.pps.chroma_qp_offset_list_len_minus1.max(5);
                let mut index = 0;
                while index < longest && self.bin(CHROMA_QP_OFFSET_IDX) {
                    index += 1;
                }
                self.said
                    .push("cu_chroma_qp_offset_idx not yet tested.".into());
            }
            self.chroma_offset_coded = true;
        }
        let (mut scan, mut scan_c) = (Scan::Diagonal, Scan::Diagonal);
        if self.intra && log2 < 4 {
            scan = scan_of(self.mode);
            scan_c = scan_of(self.mode_c);
        }
        if luma {
            self.residual(log2, scan, 0);
        }
        let blocks = if chroma == 2 { 2 } else { 1 };
        if chroma != 0 && (log2 > 2 || chroma == 3) {
            let log2_c = log2 - u32::from(chroma != 3);
            let cross = self.pps.cross_component_prediction
                && luma
                && (!self.intra || self.chroma_mode == 4);
            for (c, flags) in [(1, cb), (2, cr)] {
                if cross {
                    self.cross_component(c - 1);
                }
                for &coded in &flags[..blocks] {
                    if coded {
                        self.residual(log2_c, scan_c, c);
                    }
                }
            }
        } else if chroma != 0 && block == 3 {
            for (c, flags) in [(1, cb), (2, cr)] {
                for &coded in &flags[..blocks] {
                    if coded {
                        self.residual(log2, scan_c, c);
                    }
                }
            }
        }
        Ok(())
    }

    fn cu_qp_delta(&mut self) -> Parsed<()> {
        let mut prefix = 0i64;
        let mut inc = 0;
        while prefix < 5 && self.bin(CU_QP_DELTA + inc) {
            prefix += 1;
            inc = 1;
        }
        let mut delta = prefix;
        if prefix >= 5 {
            let mut k = 0;
            let mut suffix = 0i64;
            while k < 7 && self.bypass() {
                suffix += 1 << k;
                k += 1;
            }
            if k == 7 {
                self.said.push(format!("CABAC_MAX_BIN : {k}"));
                delta = INVALID_DATA;
            } else {
                suffix += i64::from(self.bypass_bits(k));
                delta = prefix + suffix;
            }
        }
        if delta != 0 && self.bypass() {
            delta = -delta;
        }
        let half = 6 * i64::from(self.sps.bit_depth - 8) / 2;
        if delta < -(26 + half) || delta > 25 + half {
            return Err(Broken(vec![format!(
                "The cu_qp_delta {delta} is outside the valid range [{}, {}].",
                -(26 + half),
                25 + half
            )]));
        }
        Ok(())
    }

    fn cross_component(&mut self, index: usize) {
        let mut value = 0;
        while value < 4 && self.bin(RES_SCALE_ABS + 4 * index + value) {
            value += 1;
        }
        if value != 0 {
            self.bin(RES_SCALE_SIGN + index);
        }
    }

    /// residual_coding() of 7.3.8.11 as ffmpeg's `ff_hevc_hls_residual_coding` reads it.
    fn residual(&mut self, log2: u32, scan: Scan, c: usize) {
        let (sps, pps) = (self.sps, self.pps);
        let chroma = c > 0;
        let mut transform_skip = false;
        if !self.bypass && pps.transform_skip && log2 <= pps.log2_max_transform_skip_size {
            transform_skip = self.bin(TRANSFORM_SKIP + usize::from(chroma));
        }
        let mut explicit_rdpcm = false;
        if !self.intra && sps.explicit_rdpcm && (transform_skip || self.bypass) {
            explicit_rdpcm = self.bin(EXPLICIT_RDPCM + usize::from(chroma));
            if explicit_rdpcm {
                self.bin(EXPLICIT_RDPCM_DIR + usize::from(chroma));
            }
        }
        // last_sig_coeff_x_prefix and _y_prefix, then their suffixes
        let longest = (log2 << 1) - 1;
        let (offset, shift) = if chroma {
            (15, log2 - 2)
        } else {
            (3 * (log2 - 2) + ((log2 - 1) >> 2), (log2 + 1) >> 2)
        };
        let mut last = [0u32; 2];
        for (prefix, base) in last.iter_mut().zip([LAST_X_PREFIX, LAST_Y_PREFIX]) {
            while *prefix < longest && self.bin(base + ((*prefix >> shift) + offset) as usize) {
                *prefix += 1;
            }
        }
        for value in &mut last {
            if *value > 3 {
                let length = (*value >> 1) - 1;
                let suffix = self.bypass_bits(length.max(1));
                *value = (1 << ((*value >> 1) - 1)) * (2 + (*value & 1)) + suffix;
            }
        }
        let [mut last_x, mut last_y] = last;
        if scan == Scan::Vertical {
            std::mem::swap(&mut last_x, &mut last_y);
        }
        let (last_x_cg, last_y_cg) = (last_x >> 2, last_y >> 2);
        let size = 1u32 << log2;
        let (groups, mut num_coeff): (&[(u8, u8)], u32) = match scan {
            Scan::Diagonal => {
                let within = u32::from(DIAG_4X4_INV[(last_y & 3) as usize][(last_x & 3) as usize]);
                let (groups, group): (&[(u8, u8)], u32) = match size {
                    4 => (&[(0, 0)], 0),
                    8 => (
                        &DIAG_2X2,
                        DIAG_2X2_INV[last_y_cg as usize][last_x_cg as usize].into(),
                    ),
                    16 => (
                        &DIAG_4X4,
                        DIAG_4X4_INV[last_y_cg as usize][last_x_cg as usize].into(),
                    ),
                    _ => (
                        &DIAG_8X8,
                        DIAG_8X8_INV[last_y_cg as usize][last_x_cg as usize].into(),
                    ),
                };
                (groups, within + (group << 4))
            }
            Scan::Horizontal => (&HORIZ_2X2, horizontal_position(last_x, last_y)),
            Scan::Vertical => (&HORIZ_2X2, horizontal_position(last_y, last_x)),
        };
        // the vertical scan is the horizontal one with x and y swapped
        let swap = scan == Scan::Vertical;
        let at = |table: &[(u8, u8)], i: usize| {
            let (x, y) = table[i];
            if swap {
                (y as u32, x as u32)
            } else {
                (x as u32, y as u32)
            }
        };
        num_coeff += 1;
        let last_subset = (num_coeff - 1) >> 4;
        let groups_side = (size >> 2) as usize;
        let mut coded_groups = [[false; 8]; 8];
        let mut greater1_ctx = 1;
        let ts_context = sps.transform_skip_context && (transform_skip || self.bypass);
        let pred_mode = if chroma { self.mode_c } else { self.mode };
        let sign_hidden_off = self.bypass
            || (self.intra
                && sps.implicit_rdpcm
                && transform_skip
                && (pred_mode == 10 || pred_mode == 26))
            || explicit_rdpcm;
        // the engine on the stack, so its state stays in registers through the block
        let mut engine = self.engine;
        let contexts = &mut self.contexts;
        for i in (0..=last_subset as usize).rev() {
            let (x_cg, y_cg) = at(groups, i);
            let (xg, yg) = (x_cg as usize, y_cg as usize);
            let mut implicit_non_zero = false;
            if i < last_subset as usize && i > 0 {
                let mut ctx = 0;
                if xg + 1 < groups_side {
                    ctx += usize::from(coded_groups[xg + 1][yg]);
                }
                if yg + 1 < groups_side {
                    ctx += usize::from(coded_groups[xg][yg + 1]);
                }
                coded_groups[xg][yg] = engine
                    .decision(&mut contexts[SIG_GROUP + ctx.min(1) + if chroma { 2 } else { 0 }])
                    == 1;
                implicit_non_zero = true;
            } else {
                coded_groups[xg][yg] =
                    (x_cg == last_x_cg && y_cg == last_y_cg) || (x_cg == 0 && y_cg == 0);
            }
            let last_scan_pos = num_coeff as i32 - (i as i32) * 16 - 1;
            // a bit for each position read, set where a coefficient is, the last position lowest
            let mut found = 0u32;
            let mut count = 0;
            let n_end = if i == last_subset as usize {
                found = 1;
                count = 1;
                last_scan_pos - 1
            } else {
                15
            };
            let mut prev_sig = 0;
            if xg + 1 < groups_side {
                prev_sig += usize::from(coded_groups[xg + 1][yg]);
            }
            if yg + 1 < groups_side {
                prev_sig += usize::from(coded_groups[xg][yg + 1]) << 1;
            }
            if coded_groups[xg][yg] && n_end >= 0 {
                let mut scf_offset = 0;
                let row = if ts_context {
                    scf_offset = if chroma { 14 + 27 } else { 40 };
                    4
                } else {
                    if chroma {
                        scf_offset = 27;
                    }
                    if log2 == 2 {
                        0
                    } else {
                        if !chroma {
                            if x_cg > 0 || y_cg > 0 {
                                scf_offset += 3;
                            }
                            scf_offset += if log2 == 3 {
                                if scan == Scan::Diagonal { 9 } else { 15 }
                            } else {
                                21
                            };
                        } else {
                            scf_offset += if log2 == 3 { 9 } else { 12 };
                        }
                        prev_sig + 1
                    }
                };
                let map = &SIG_CTX[scan as usize][row];
                let before = count;
                for &inc in map[1..=n_end as usize].iter().rev() {
                    let context = &mut contexts[SIG + usize::from(inc) + scf_offset];
                    let bin = engine.decision_unforeseen(context);
                    found = found << 1 | bin;
                    count += bin as usize;
                }
                implicit_non_zero &= count == before;
                found <<= 1;
                if !implicit_non_zero {
                    let offset = if ts_context {
                        if chroma { 16 + 27 } else { 42 }
                    } else if i == 0 {
                        if chroma { 27 } else { 0 }
                    } else {
                        2 + scf_offset
                    };
                    if engine.decision(&mut contexts[SIG + offset]) == 1 {
                        found |= 1;
                        count += 1;
                    }
                } else {
                    found |= 1;
                    count += 1;
                }
            }
            if count == 0 {
                continue;
            }
            let mut ctx_set = if i > 0 && !chroma { 2 } else { 0 };
            let mut rice = 0;
            let mut stat_type = 0;
            if sps.persistent_rice_adaptation {
                stat_type = 2 * usize::from(!chroma) + usize::from(transform_skip || self.bypass);
                rice = u32::from(self.stat[stat_type] / 4);
            }
            if i != last_subset as usize && greater1_ctx == 0 {
                ctx_set += 1;
            }
            greater1_ctx = 1;
            let mut greater1 = [false; 8];
            let mut first_greater1 = None;
            for (m, flag) in greater1.iter_mut().enumerate().take(count.min(8)) {
                let inc = (ctx_set << 2) + greater1_ctx + if chroma { 16 } else { 0 };
                *flag = engine.decision(&mut contexts[GREATER1 + inc]) == 1;
                if *flag {
                    greater1_ctx = 0;
                    first_greater1.get_or_insert(m);
                } else if greater1_ctx > 0 && greater1_ctx < 3 {
                    greater1_ctx += 1;
                }
            }
            let mut greater2 = false;
            if first_greater1.is_some() {
                let inc = ctx_set + if chroma { 4 } else { 0 };
                greater2 = engine.decision(&mut contexts[GREATER2 + inc]) == 1;
            }
            let distance = found.ilog2() - found.trailing_zeros();
            let sign_hidden = !sign_hidden_off && distance >= 4;
            let signs = if pps.sign_data_hiding && sign_hidden {
                count - 1
            } else {
                count
            };
            engine.bypass_bits(signs as u32);
            let mut rice_init = false;
            for m in 0..count {
                // the first eight carry greater-than flags; the rest are read in full
                let remaining_needed = match greater1.get(m) {
                    Some(&flag) => {
                        let first = first_greater1 == Some(m);
                        let base = 1 + u32::from(flag) + u32::from(first && greater2);
                        (base == if first { 3 } else { 2 }).then_some(base)
                    }
                    None => Some(1),
                };
                let Some(base) = remaining_needed else {
                    continue;
                };
                let remaining = coeff_abs_level_remaining(&mut engine, rice, self.said);
                let level = i64::from(base) + remaining;
                if rice < 62 && level > (3i64 << rice) {
                    rice = if sps.persistent_rice_adaptation {
                        rice + 1
                    } else {
                        (rice + 1).min(4)
                    };
                }
                if sps.persistent_rice_adaptation && !rice_init {
                    let init = u32::from(self.stat[stat_type] / 4);
                    if remaining >= (3i64 << init) {
                        self.stat[stat_type] = self.stat[stat_type].saturating_add(1);
                    } else if 2 * remaining < (1i64 << init) && self.stat[stat_type] > 0 {
                        self.stat[stat_type] -= 1;
                    }
                    rice_init = true;
                }
            }
        }
        self.engine = engine;
    }
}

#[inline(always)]
fn coeff_abs_level_remaining(engine: &mut Cabac, rice: u32, said: &mut Vec<String>) -> i64 {
    // shortcut: a Rice parameter past 31, which only persistent adaptation on a broken
    // stream reaches, reads 31 bits; ffmpeg's shift is undefined there
    let rice = rice.min(31);
    let bins = engine.peek_bypass();
    let mut prefix = (bins << (32 - PEEKED)).leading_ones();
    let extra = prefix.saturating_sub(3);
    let length = prefix + 1 + extra + rice;
    if length <= PEEKED {
        engine.skip_bypass(bins, length);
        let suffix = bins >> (PEEKED - length) & ((1 << (extra + rice)) - 1);
        return (i64::from((1 << extra) - 1 + prefix - extra) << rice) + i64::from(suffix);
    }
    // a code longer than what was peeked
    prefix = 0;
    while prefix < 31 && engine.bypass() == 1 {
        prefix += 1;
    }
    if prefix < 3 {
        return (i64::from(prefix) << rice) + i64::from(engine.bypass_bits(rice));
    }
    let extra = prefix - 3;
    if prefix == 31 || extra + rice > 16 + 6 {
        said.push(format!("CABAC_MAX_BIN : {prefix}"));
        return 0;
    }
    let suffix = i64::from(engine.bypass_bits(extra + rice));
    (((1i64 << extra) + 3 - 1) << rice) + suffix
}

/// The scan of a 4x4 or 8x8 intra block by its prediction mode (7.4.9.11).
fn scan_of(mode: u8) -> Scan {
    match mode {
        6..=14 => Scan::Vertical,
        22..=30 => Scan::Horizontal,
        _ => Scan::Diagonal,
    }
}

/// The position in ffmpeg's `horiz_scan8x8_inv` of (x, y): 4x4 groups in rows, rows in groups.
fn horizontal_position(x: u32, y: u32) -> u32 {
    (((y >> 2) * 2 + (x >> 2)) << 4) + ((y & 3) << 2) + (x & 3)
}

/// The horizontal and vertical chroma shifts of a chroma format.
fn shifts(chroma_format_idc: u32) -> (usize, usize) {
    match chroma_format_idc {
        1 => (1, 1),
        2 => (1, 0),
        _ => (0, 0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_diagonal_scans_run_up_and_right_as_the_standard_draws_them() {
        assert_eq!(DIAG_2X2, [(0, 0), (0, 1), (1, 0), (1, 1)]);
        assert_eq!(
            &DIAG_4X4[..6],
            &[(0, 0), (0, 1), (1, 0), (0, 2), (1, 1), (2, 0)]
        );
        assert_eq!(DIAG_4X4_INV[0], [0, 2, 5, 9]);
        assert_eq!(DIAG_8X8_INV[7], [28, 36, 43, 49, 54, 58, 61, 63]);
    }

    /// coeff_abs_level_remaining read bin by bin.
    fn remaining_by_bins(engine: &mut Cabac, rice: u32) -> Option<i64> {
        let mut prefix = 0;
        while prefix < 31 && engine.bypass() == 1 {
            prefix += 1;
        }
        let extra = u32::saturating_sub(prefix, 3);
        if prefix == 31 || (prefix >= 3 && extra + rice > 22) {
            return None;
        }
        let suffix = (0..extra + rice).fold(0, |value, _| value << 1 | engine.bypass());
        let base = if prefix < 3 {
            i64::from(prefix)
        } else {
            (1 << extra) + 2
        };
        Some((base << rice) + i64::from(suffix))
    }

    #[test]
    fn a_level_read_at_once_is_the_one_read_bin_by_bin() {
        // from all ones to none, so codes of every length come up, too long ones as well
        for ones in [0xFFu8, 0xFE, 0xF0, 0x80, 0x00] {
            for rice in [0, 1, 4, 9, 16, 31] {
                let stream: Vec<u8> = (0..2000u32)
                    .map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8 | ones)
                    .map(|byte| if byte == 0xFF { ones } else { byte })
                    .collect();
                // starts at an offset a whole slice may have
                let stream = [vec![0x12], stream].concat();
                let mut single = Cabac::new(&stream, 0);
                let mut batch = Cabac::new(&stream, 0);
                while single.position() < stream.len() * 8 {
                    let mut said = Vec::new();
                    let want = remaining_by_bins(&mut single, rice);
                    let got = coeff_abs_level_remaining(&mut batch, rice, &mut said);
                    assert_eq!(
                        (got, said.len()),
                        (want.unwrap_or(0), usize::from(want.is_none()))
                    );
                    assert_eq!(batch.position(), single.position());
                }
            }
        }
    }

    #[test]
    fn the_horizontal_scan_goes_by_4x4_groups() {
        assert_eq!(horizontal_position(4, 0), 16);
        assert_eq!(horizontal_position(3, 4), 35);
        assert_eq!(horizontal_position(4, 3), 28);
        assert_eq!(horizontal_position(7, 7), 63);
    }
}

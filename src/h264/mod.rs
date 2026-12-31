// SPDX-License-Identifier: LGPL-2.1-or-later
//
// Derived from FFmpeg 6.1.1, rewritten in Rust and changed for reel in 2026. From:
//   libavcodec/h264_slice.c
//   libavcodec/h2645_parse.c
//
// Copyright (c) 2003 Michael Niedermayer <michaelni@gmx.at>

//! `verify` for H.264: every NAL unit of every sample parsed to its last syntax element, the
//! way ffmpeg's decoder reads it, without reconstructing a single sample. Where the stream breaks
//! the syntax, the complaint is the one ffmpeg 6.1 logs there.
//!
//! A slice needs nothing outside itself but the parameter sets, so samples are checked in any
//! order and in parallel; only the parameter sets sent inside the stream are gathered first, in
//! order.

mod cabac_mb;
mod cavlc;
mod cavlc_tables;
mod contexts;
mod mb;
mod ps;
mod slice;

use std::cell::RefCell;
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use rayon::prelude::*;

use crate::bitstream::{Bits, payload_bits, rbsp};
use crate::verify::{Codec, Samples, request_sample, tiled};
use cabac_mb::CabacCoder;
use cavlc::CavlcCoder;
use mb::{Broken, FIELD, Mb, Slice};
use ps::ParamSets;
use slice::SliceHeader;

const NAME: &str = "[h264] ";
/// The NAL units of a sample, by the rule of ffmpeg's `ff_h2645_packet_split`: behind a
/// big-endian length field of `length_size` bytes, or behind start codes in Annex B where
/// `length_size` is 0. Those before a broken length field land in `nals` all the same; the
/// complaints about it, without the decoder's name, are the error.
pub fn split(
    sample: &[u8],
    length_size: usize,
    nals: &mut Vec<Range<usize>>,
) -> Result<(), Vec<String>> {
    nals.clear();
    let unsplittable = || "Error splitting the input into NAL units.".to_string();
    if length_size == 0 {
        return annex_b(sample, nals).map_err(|missing| vec![missing.to_string(), unsplittable()]);
    }
    let mut at = 0;
    while sample.len() - at >= 4 {
        let left = sample.len() - at;
        if left <= length_size {
            return Err(vec![unsplittable()]);
        }
        let field = &sample[at..at + length_size];
        // ffmpeg reads the field into an `int`, so a set top bit makes it negative
        let size = field.iter().fold(0u32, |n, &byte| n << 8 | u32::from(byte)) as i32;
        at += length_size;
        let left = sample.len() - at;
        if size <= 0 || size as usize > left {
            return Err(vec![
                format!("Invalid NAL unit size ({size} > {left})."),
                unsplittable(),
            ]);
        }
        nals.push(at..at + size as usize);
        at += size as usize;
    }
    Ok(())
}

/// The NAL units between the start codes of a sample, trailing zero bytes left off.
fn annex_b(sample: &[u8], nals: &mut Vec<Range<usize>>) -> Result<(), &'static str> {
    // where the start code at or after `from` ends
    let next = |from: usize| start_code(sample, from).map(|at| at + 3);
    if sample.len() < 4 {
        return Ok(());
    }
    let Some(mut start) = next(0) else {
        return Err("No start code is found.");
    };
    loop {
        let found = next(start);
        let mut end = found.map_or(sample.len(), |after| after - 3);
        while end > start && sample[end - 1] == 0 {
            end -= 1;
        }
        if end > start {
            nals.push(start..end);
        }
        match found {
            Some(after) => start = after,
            None => return Ok(()),
        }
    }
}

/// Where the next `00 00 01` at or after `from` starts. Eight bytes without a zero hold no start
/// of one, and most of a slice is like that, so the search goes a word at a time.
fn start_code(data: &[u8], from: usize) -> Option<usize> {
    const ONES: u64 = 0x0101_0101_0101_0101;
    let mut at = from;
    while at + 3 <= data.len() {
        if let Some(word) = data.get(at..at + 8) {
            let word = u64::from_le_bytes(word.try_into().unwrap());
            if word.wrapping_sub(ONES) & !word & (ONES << 7) == 0 {
                at += 8;
                continue;
            }
        }
        for i in at..(at + 8).min(data.len() - 2) {
            if data[i..i + 3] == [0, 0, 1] {
                return Some(i);
            }
        }
        at += 8;
    }
    None
}

/// What a thread keeps from one sample to the next, so a sample allocates nothing.
#[derive(Default)]
struct Scratch {
    nals: Vec<Range<usize>>,
    rbsp: Vec<u8>,
    mbs: Vec<Mb>,
    stamp: u32,
}

thread_local! {
    static SCRATCH: RefCell<Scratch> = RefCell::new(Scratch::default());
}

pub struct H264 {
    /// ffmpeg's index of the stream, which it names a corrupt frame by.
    stream: usize,
    length_size: usize,
    /// The parameter sets in effect from a sample on, by sample index.
    sets: Vec<(usize, Arc<ParamSets>)>,
    /// ffmpeg treats 8x8 blocks of 4:4:4 the way x264 before build 151 wrote them.
    x264_old: bool,
    /// Whether slices are parsed to their last macroblock or only to the end of their header.
    deep: bool,
    /// What `check` saw, for measuring against ffmpeg's frame count.
    pub pictures: AtomicUsize,
    pub slices: AtomicUsize,
}

/// One picture of a sample: how many macroblocks it has and which each slice covered.
struct Picture {
    expected: usize,
    covered: Vec<Range<usize>>,
    broken: bool,
    frame_num: u32,
    idr: bool,
}

impl H264 {
    /// The checker of a stream whose `avcC` box body is `config`; without `deep` a slice is
    /// read up to the end of its header.
    pub fn new(stream: usize, config: &[u8], deep: bool) -> H264 {
        // like ffmpeg, a stream without an avcC record starting with version 1 is Annex B
        let length_size = match config {
            [1, _, _, _, size, ..] => usize::from(size & 3) + 1,
            _ => 0,
        };
        let mut sets = ParamSets::default();
        let mut at = 5;
        for kind in [7u32, 8] {
            let Some(&count) = config.get(at) else { break };
            at += 1;
            let count = if kind == 7 { count & 0x1F } else { count };
            for _ in 0..count {
                let Some(size) = config.get(at..at + 2) else {
                    break;
                };
                let size = usize::from(u16::from_be_bytes([size[0], size[1]]));
                at += 2;
                let Some(nal) = config.get(at..at + size) else {
                    break;
                };
                at += size;
                // what is wrong in avcC ffmpeg says once when it opens the stream; the slices
                // that need the set say it again
                let _ = parameter_set(&mut sets, nal, kind);
            }
        }
        H264 {
            stream,
            length_size,
            sets: vec![(0, Arc::new(sets))],
            x264_old: false,
            deep,
            pictures: AtomicUsize::new(0),
            slices: AtomicUsize::new(0),
        }
    }

    fn sets_for(&self, index: usize) -> &ParamSets {
        let at = self.sets.partition_point(|(from, _)| *from <= index);
        &self.sets[at.saturating_sub(1)].1
    }
}

/// Parses an SPS (`kind` 7) or PPS NAL unit into `sets`.
fn parameter_set(sets: &mut ParamSets, nal: &[u8], kind: u32) -> Result<(), String> {
    let mut scratch = Vec::new();
    let data = rbsp(nal, &mut scratch);
    let mut bits = Bits::new(data, payload_bits(data));
    bits.skip(8);
    if kind == 7 {
        sets.add_sps(&mut bits)
    } else {
        sets.add_pps(&mut bits)
    }
}

/// Width and height of the picture an SPS NAL unit (header byte included) describes, cropped.
pub fn sps_size(nal: &[u8]) -> Option<(u32, u32)> {
    let mut scratch = Vec::new();
    let data = rbsp(nal, &mut scratch);
    let mut bits = Bits::new(data, payload_bits(data));
    bits.skip(8);
    let sps = ps::parse_sps(&mut bits).ok()?;
    Some((sps.width, sps.height))
}

/// The x264 build named in a SEI NAL unit, as ffmpeg reads it from user_data_unregistered.
fn x264_build(nal: &[u8]) -> Option<u32> {
    let tag = b"x264 - core ";
    let at = nal.windows(tag.len()).position(|window| window == tag)? + tag.len();
    let digits: String = nal[at..]
        .iter()
        .take_while(|byte| byte.is_ascii_digit())
        .map(|&byte| byte as char)
        .collect();
    digits.parse().ok().filter(|&build| build > 0)
}

impl Codec for H264 {
    fn prepare(&mut self, samples: &dyn Samples) {
        let length_size = self.length_size;
        // the samples carrying parameter sets are few, finding them is not; SEI, which a
        // transport stream sends with every picture, only matters for the x264 build
        let found: Vec<(usize, bool, bool)> = (0..samples.count())
            .into_par_iter()
            .filter_map(|index| {
                let (mut sets, mut old) = (false, false);
                samples.read(index, &mut |sample| {
                    let mut nals = Vec::new();
                    let _ = split(sample, length_size, &mut nals);
                    for nal in &nals {
                        let nal = &sample[nal.clone()];
                        match nal[0] & 0x1F {
                            6 => old |= x264_build(nal).is_some_and(|build| build < 151),
                            7 | 8 => sets = true,
                            _ => {}
                        }
                    }
                });
                (sets || old).then_some((index, sets, old))
            })
            .collect();
        self.x264_old |= found.iter().any(|&(_, _, old)| old);
        let mut current = self.sets[0].1.clone();
        let mut nals = Vec::new();
        for index in found
            .iter()
            .filter(|&&(_, sets, _)| sets)
            .map(|&(index, _, _)| index)
        {
            let mut changed: Option<ParamSets> = None;
            samples.read(index, &mut |sample| {
                let _ = split(sample, length_size, &mut nals);
                for nal in &nals {
                    let nal = &sample[nal.clone()];
                    let kind = nal[0] & 0x1F;
                    if matches!(kind, 7 | 8) {
                        let sets = changed.get_or_insert_with(|| (*current).clone());
                        let _ = parameter_set(sets, nal, u32::from(kind));
                    }
                }
            });
            if let Some(sets) = changed
                && !same_sets(&sets, &current)
            {
                current = Arc::new(sets);
                self.sets.push((index + 1, current.clone()));
            }
        }
    }

    fn check(&self, index: usize, sample: &[u8], complaints: &mut Vec<String>) {
        if sample.is_empty() {
            return;
        }
        SCRATCH.with(|scratch| {
            let scratch = &mut *scratch.borrow_mut();
            let mut nals = std::mem::take(&mut scratch.nals);
            let split = split(sample, self.length_size, &mut nals);
            match split {
                Err(said) => {
                    complaints.extend(said.into_iter().map(|text| format!("{NAME}{text}")));
                    complaints.push(format!(
                        "[vist#0:{}/h264] Error submitting packet to decoder: Invalid data \
                         found when processing input",
                        self.stream
                    ));
                }
                Ok(()) => self.access_unit(index, sample, &nals, scratch, complaints),
            }
            scratch.nals = nals;
        });
    }
}

fn same_sets(a: &ParamSets, b: &ParamSets) -> bool {
    let sps = a.sps.iter().zip(&b.sps).all(|(x, y)| x == y);
    sps && a.pps.iter().zip(&b.pps).all(|(x, y)| x == y)
}

impl H264 {
    fn access_unit(
        &self,
        index: usize,
        sample: &[u8],
        nals: &[Range<usize>],
        scratch: &mut Scratch,
        complaints: &mut Vec<String>,
    ) {
        let say = |complaints: &mut Vec<String>, text: &str| {
            complaints.extend(
                text.split('\n')
                    .filter(|line| !line.is_empty())
                    .map(|line| format!("{NAME}{line}")),
            );
        };
        let base = self.sets_for(index);
        let mut local: Option<ParamSets> = None;
        let mut pictures: Vec<Picture> = Vec::new();
        let mut slices = 0;
        // ffmpeg's frame threads take over after the first slice at or after the last NAL
        // unit the picture needs; a SEI after that point it does not read
        let needed = last_needed_nal(sample, nals);
        let mut setup_finished = false;
        for (i, range) in nals.iter().enumerate() {
            let raw = &sample[range.clone()];
            if raw[0] & 0x80 != 0 {
                say(complaints, "Invalid NAL unit 0, skipping.");
                continue;
            }
            let data = rbsp(raw, &mut scratch.rbsp);
            let end = payload_bits(data);
            if end == 0 {
                continue;
            }
            let (ref_idc, kind) = (u32::from(raw[0] >> 5 & 3), u32::from(raw[0] & 0x1F));
            let sets = local.as_ref().unwrap_or(base);
            match kind {
                1 | 5 => {
                    slices += 1;
                    let mut bits = Bits::new(data, end);
                    bits.skip(8);
                    let parity = range.start & 1;
                    self.slice(
                        &mut bits,
                        (kind, ref_idc),
                        sets,
                        parity,
                        &mut pictures,
                        &mut scratch.mbs,
                        &mut scratch.stamp,
                        complaints,
                    );
                    if i >= needed {
                        setup_finished = true;
                    }
                }
                2..=4 => say(complaints, &request_sample("data partitioning")),
                6 => {
                    if setup_finished {
                        say(complaints, &request_sample("Late SEI"));
                    } else {
                        let mut bits = Bits::new(data, end);
                        bits.skip(8);
                        if let Err(text) = sei(&mut bits, sets) {
                            say(complaints, &text);
                        }
                    }
                }
                7 | 8 => {
                    let mut changed = local.take().unwrap_or_else(|| base.clone());
                    let mut bits = Bits::new(data, end);
                    bits.skip(8);
                    let result = if kind == 7 {
                        changed.add_sps(&mut bits)
                    } else {
                        changed.add_pps(&mut bits)
                    };
                    if let Err(text) = result {
                        say(complaints, &text);
                    }
                    local = Some(changed);
                }
                16..=18 | 22 | 23 => {
                    say(
                        complaints,
                        &format!("Unknown NAL code: {kind} ({end} bits)"),
                    );
                }
                _ => {}
            }
        }
        if pictures
            .iter_mut()
            .any(|picture| picture.broken || !tiled(&mut picture.covered, picture.expected))
        {
            complaints.push(format!(
                "[vist#0:{}/h264] corrupt decoded frame",
                self.stream
            ));
        }
        self.pictures.fetch_add(pictures.len(), Ordering::Relaxed);
        self.slices.fetch_add(slices, Ordering::Relaxed);
    }

    #[allow(clippy::too_many_arguments)]
    fn slice(
        &self,
        bits: &mut Bits,
        (kind, ref_idc): (u32, u32),
        sets: &ParamSets,
        parity: usize,
        pictures: &mut Vec<Picture>,
        mbs: &mut Vec<Mb>,
        stamp: &mut u32,
        complaints: &mut Vec<String>,
    ) {
        let mut remarks = Vec::new();
        let parsed = slice::parse(bits, kind, ref_idc, sets, &mut remarks);
        complaints.extend(remarks.iter().map(|text| format!("{NAME}{text}")));
        let header_error = |complaints: &mut Vec<String>, text: &str| {
            complaints.extend(
                text.split('\n')
                    .chain(["decode_slice_header error"])
                    .map(|line| format!("{NAME}{line}")),
            );
        };
        let header = match parsed {
            Ok(header) => header,
            Err(text) => {
                header_error(complaints, &text);
                if let Some(picture) = pictures.last_mut() {
                    picture.broken = true;
                }
                return;
            }
        };
        let sps = &header.pps.sps;
        let size = (sps.mb_width * sps.mb_height) as usize >> usize::from(header.field_pic);
        let mbaff = sps.mb_aff && !header.field_pic;
        let first = header.first_mb as usize * (1 + usize::from(mbaff));
        let idr = kind == 5;
        if header.first_mb == 0 || pictures.is_empty() {
            pictures.push(Picture {
                expected: size,
                covered: Vec::new(),
                broken: false,
                frame_num: header.frame_num,
                idr,
            });
        } else {
            let picture = pictures.last().unwrap();
            let problem = if picture.frame_num != header.frame_num {
                Some(format!(
                    "Frame num change from {} to {}",
                    picture.frame_num, header.frame_num
                ))
            } else if picture.idr != idr {
                Some("Invalid mix of IDR and non-IDR slices".to_string())
            } else {
                None
            };
            if let Some(text) = problem {
                header_error(complaints, &text);
                pictures.last_mut().unwrap().broken = true;
                return;
            }
        }
        let picture = pictures.last_mut().unwrap();
        if first >= size {
            header_error(complaints, "first_mb_in_slice overflow");
            picture.broken = true;
            return;
        }
        if !self.deep {
            // without the macroblocks it is unknown how far a slice reaches
            picture.covered.clear();
            picture.covered.push(0..picture.expected);
            return;
        }
        if header.redundant_pic_cnt > 0 {
            // ffmpeg decodes primary pictures only
            return;
        }
        if mbs.len() < size {
            mbs.resize(size, Mb::default());
        }
        *stamp = stamp.wrapping_add(1).max(1);
        let chroma = sps.chroma_format_idc;
        let (wc, hc) = match chroma {
            1 => (2, 2),
            2 => (2, 4),
            3 => (4, 4),
            _ => (0, 0),
        };
        let mut s = Slice {
            mbs: &mut mbs[..size],
            stamp: *stamp,
            width: sps.mb_width as usize,
            size,
            mbaff,
            field_pic: header.field_pic,
            bottom_field: header.bottom_field,
            slice_type: header.slice_type,
            chroma,
            wc,
            hc,
            bit_depth_luma: sps.bit_depth_luma,
            bit_depth_chroma: sps.bit_depth_chroma,
            transform_8x8_mode: header.pps.transform_8x8_mode,
            constrained_intra: header.pps.constrained_intra_pred,
            direct_8x8_inference: sps.direct_8x8_inference,
            num_ref_idx: header.num_ref_idx,
            x264_old: self.x264_old,
            addr: first,
            field: header.field_pic,
            a: None,
            b: None,
            pair_a: None,
            pair_b: None,
            last_dqp: false,
            left_nz: [[0; 4]; 3],
            top_nz: [[0; 4]; 3],
            left_dc: 0,
            top_dc: 0,
        };
        let result = if header.pps.cabac {
            cabac_slice(&mut s, &header, bits, parity)
        } else {
            cavlc_slice(&mut s, bits)
        };
        match result {
            Ok(covered) => picture.covered.push(first..first + covered),
            Err(said) => {
                complaints.extend(said.into_iter().map(|text| format!("{NAME}{text}")));
                picture.broken = true;
            }
        }
    }
}

/// The index of the last NAL unit ffmpeg's `get_last_needed_nal` waits for.
fn last_needed_nal(sample: &[u8], nals: &[Range<usize>]) -> usize {
    let mut needed = 0;
    let mut first_kind = 0;
    for (i, range) in nals.iter().enumerate() {
        let nal = &sample[range.clone()];
        match nal[0] & 0x1F {
            7 | 8 => needed = i,
            kind @ (1 | 2 | 5) => {
                let mut bits = Bits::new(&nal[1..], (nal.len() - 1) * 8);
                if bits.ue() == 0 || first_kind == 0 || first_kind != kind {
                    needed = i;
                }
                if first_kind == 0 {
                    first_kind = kind;
                }
            }
            _ => {}
        }
    }
    needed
}

/// The SEI messages of a NAL unit, framed as ffmpeg's `ff_h264_sei_decode` reads them.
fn sei(bits: &mut Bits, sets: &ParamSets) -> Result<(), String> {
    let data = bits.data();
    let start = bits.position() / 8;
    let end = start + (bits.left().max(0) as usize) / 8;
    let mut at = start;
    while end - at > 2 && (data[at] != 0 || data[at + 1] != 0) {
        let number = |at: &mut usize| -> Option<u32> {
            let mut value = 0u32;
            loop {
                let byte = *data[..end].get(*at)?;
                *at += 1;
                value += u32::from(byte);
                if byte != 255 {
                    return Some(value);
                }
            }
        };
        let (Some(kind), Some(size)) = (number(&mut at), number(&mut at)) else {
            return Ok(());
        };
        let size = size as usize;
        if size > end - at {
            return Err(format!(
                "SEI type {kind} size {size} truncated at {}",
                end - at
            ));
        }
        let mut payload = Bits::new(&data[at..at + size], size * 8);
        match kind {
            0 => {
                let id = payload.ue();
                if id > 31 || sets.sps[id as usize].is_none() {
                    return Err(format!(
                        "non-existing SPS {} referenced in buffering period",
                        id as i32
                    ));
                }
            }
            6 => {
                let count = payload.ue();
                if count >= 1 << 16 {
                    return Err(format!("recovery_frame_cnt {count} is out of range"));
                }
            }
            _ => {}
        }
        at += size;
    }
    Ok(())
}

/// ffmpeg's `bytestream_end - bytestream` for a CABAC decoder that has taken `consumed` bits
/// from `start` on, its buffer ending at byte `end`; it loads two bytes at a time, three at
/// first when the buffer starts at an odd address, and reads on past the end unchecked.
fn ffmpeg_bytes_left(start: usize, consumed: usize, end: usize, parity: usize) -> i64 {
    let first = 2 + parity;
    let loaded = first as i64 + 2 * ((consumed as i64 - 8 * first as i64 + 16).max(0) / 16);
    end as i64 - (start as i64 + loaded)
}

fn cabac_slice(
    s: &mut Slice,
    header: &SliceHeader,
    bits: &mut Bits,
    parity: usize,
) -> Result<usize, Vec<String>> {
    let data = bits.data();
    let end = bits.end();
    // cabac_alignment_one_bit
    while !bits.byte_aligned() {
        if !bits.bit() {
            let (x, y) = s.coords();
            return Err(vec![format!(
                "error while decoding MB {x} {y}, bytestream 0"
            )]);
        }
    }
    let start = bits.position() / 8;
    let end_bytes = end.div_ceil(8);
    let mut coder = CabacCoder::new(
        data,
        start,
        end_bytes,
        header.slice_type.is_intra(),
        header.cabac_init_idc,
        header.qp,
    );
    let parity = (parity + start) & 1;
    let fail = |s: &Slice, coder: &CabacCoder, broken: Option<String>| {
        let (x, y) = s.coords();
        let consumed = coder.engine.position() - 8 * start;
        let left = ffmpeg_bytes_left(start, consumed, end_bytes, parity);
        broken
            .into_iter()
            .chain([format!(
                "error while decoding MB {x} {y}, bytestream {left}"
            )])
            .collect::<Vec<_>>()
    };
    let mut addr = s.addr;
    let mut covered = 0;
    let mut top_skipped = false;
    loop {
        s.start(addr);
        if s.mbaff {
            let field = if addr.is_multiple_of(2) {
                top_skipped = false;
                s.inferred_field()
            } else {
                s.field
            };
            s.set_field(field);
        }
        let skip = !s.slice_type.is_intra() && coder.skip_flag(s);
        if skip {
            s.skipped();
            top_skipped = s.mbaff && addr.is_multiple_of(2);
        } else {
            if s.mbaff && (addr.is_multiple_of(2) || top_skipped) {
                let field = coder.field_flag(s);
                s.set_field(field);
                if addr % 2 == 1 {
                    let top = &mut s.mbs[addr - 1].kind;
                    *top = if field { *top | FIELD } else { *top & !FIELD };
                }
            }
            if let Err(Broken(said)) = s.macroblock(&mut coder) {
                return Err(fail(s, &coder, said));
            }
        }
        covered += 1;
        if coder.engine.position() > data.len() * 8 {
            return Err(fail(s, &coder, None));
        }
        if (!s.mbaff || addr % 2 == 1) && coder.engine.terminate() == 1 {
            // the last bit of the arithmetic code is the rbsp_stop_one_bit
            if coder.engine.position() > end + 1 || coder.engine.position() + 24 < end + 1 {
                return Err(fail(s, &coder, None));
            }
            return Ok(covered);
        }
        addr += 1;
        if addr >= s.size {
            return Err(fail(s, &coder, None));
        }
    }
}

fn cavlc_slice(s: &mut Slice, bits: &mut Bits) -> Result<usize, Vec<String>> {
    let fail = |s: &Slice, broken: Option<String>| {
        let (x, y) = s.coords();
        broken
            .into_iter()
            .chain([format!("error while decoding MB {x} {y}")])
            .collect::<Vec<_>>()
    };
    let mut coder = CavlcCoder {
        bits: Bits::new(bits.data(), bits.end()),
    };
    coder.bits.seek(bits.position());
    let frame_mbs = s.size << usize::from(s.field_pic);
    let mut addr = s.addr;
    let mut covered = 0;
    let mut run: i64 = -1;
    let mut previous_skipped = false;
    loop {
        s.start(addr);
        if s.mbaff {
            let field = if addr.is_multiple_of(2) {
                s.inferred_field()
            } else {
                s.field
            };
            s.set_field(field);
        }
        let mut coded = true;
        if !s.slice_type.is_intra() {
            if run < 0 {
                let read = coder.bits.ue();
                if read as usize > frame_mbs {
                    return Err(fail(
                        s,
                        Some(format!("mb_skip_run {} is invalid", read as i32)),
                    ));
                }
                run = i64::from(read);
                previous_skipped = run > 0;
            }
            if run > 0 {
                run -= 1;
                coded = false;
                s.skipped();
            } else {
                run = -1;
            }
        }
        if coded {
            if s.mbaff && (addr.is_multiple_of(2) || previous_skipped) {
                let field = coder.bits.bit();
                s.set_field(field);
                if addr % 2 == 1 {
                    let top = &mut s.mbs[addr - 1].kind;
                    *top = if field { *top | FIELD } else { *top & !FIELD };
                }
            }
            if let Err(Broken(said)) = s.macroblock(&mut coder) {
                return Err(fail(s, said));
            }
        }
        covered += 1;
        if coder.bits.left() < 0 {
            return Err(fail(s, None));
        }
        let more = (!coded && run > 0) || coder.bits.more_data();
        if !more {
            return Ok(covered);
        }
        addr += 1;
        if addr >= s.size {
            return Err(fail(s, None));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ps::tests::{Writer, high_sps};

    /// A CABAC PPS 0 on SPS 0, with one reference index per list.
    fn pps() -> Vec<u8> {
        pps_with(1)
    }

    fn pps_with(entropy_coding_mode: u64) -> Vec<u8> {
        Writer::new()
            .ue(0)
            .ue(0)
            .u(1, entropy_coding_mode)
            .u(1, 0)
            .ue(0)
            .ue(0)
            .ue(0)
            .u(1, 0)
            .u(2, 0)
            .se(0)
            .se(0)
            .se(0)
            .u(1, 1)
            .u(1, 0)
            .u(1, 0)
            .finish()
    }

    /// A NAL unit of `kind` around `rbsp`, behind a four byte length.
    fn nal(kind: u8, rbsp: &[u8]) -> Vec<u8> {
        let mut unit = ((rbsp.len() + 1) as u32).to_be_bytes().to_vec();
        unit.push(kind);
        unit.extend_from_slice(rbsp);
        unit
    }

    /// The checker of a stream whose avcC holds `high_sps(0)` and `pps()`.
    #[test]
    fn annex_b_is_split_at_its_start_codes_with_trailing_zeros_left_off() {
        let sample = [
            0, 0, 0, 1, 0x09, 0xF0, 0, 0, 1, 0x67, 1, 2, 0, 0, 0, 0, 1, 0x65, 3, 0, 0, 3, 4,
        ];
        let mut nals = Vec::new();
        assert_eq!(split(&sample, 0, &mut nals), Ok(()));
        assert_eq!(nals, [4..6, 9..12, 17..23]);
        // a start code across the eight-byte words the search goes by
        let mut long = vec![7u8; 30];
        long[13..16].copy_from_slice(&[0, 0, 1]);
        assert_eq!(split(&long, 0, &mut nals), Ok(()));
        assert_eq!(nals, vec![16..30]);
        assert_eq!(
            split(&[1, 2, 3, 4, 5], 0, &mut nals),
            Err(vec![
                "No start code is found.".to_string(),
                "Error splitting the input into NAL units.".to_string()
            ])
        );
    }

    fn checker() -> H264 {
        checker_at(true)
    }

    fn checker_at(deep: bool) -> H264 {
        let (sps, pps) = (high_sps(0), pps());
        let mut config = vec![1, 100, 0, 31, 0xFF, 0xE1];
        config.extend_from_slice(&((sps.len() + 1) as u16).to_be_bytes());
        config.push(0x67);
        config.extend_from_slice(&sps);
        config.push(1);
        config.extend_from_slice(&((pps.len() + 1) as u16).to_be_bytes());
        config.push(0x68);
        config.extend_from_slice(&pps);
        H264::new(0, &config, deep)
    }

    fn said(sample: &[u8]) -> Vec<String> {
        let mut found = Vec::new();
        checker().check(0, sample, &mut found);
        found
    }

    /// An I slice header for `pps`, up to its slice data.
    fn slice_header(pps: u64, slice_type: u64) -> Vec<u8> {
        Writer::new()
            .ue(0)
            .ue(slice_type)
            .ue(pps)
            .u(4, 0) // frame_num
            .ue(0) // idr_pic_id
            .u(4, 0) // pic_order_cnt_lsb
            .u(2, 0) // dec_ref_pic_marking
            .se(0)
            .finish()
    }

    /// A CAVLC P slice from macroblock `first` on that skips `skipped` of them and ends.
    fn skipping_slice(first: u64, skipped: u64) -> Vec<u8> {
        let rbsp = Writer::new()
            .ue(first)
            .ue(5)
            .ue(0)
            .u(4, 0) // frame_num
            .u(6, 0) // pic_order_cnt_lsb
            .u(1, 0) // num_ref_idx_active_override_flag
            .u(1, 0) // ref_pic_list_modification_flag_l0
            .se(0)
            .ue(1) // disable_deblocking_filter_idc
            .ue(skipped)
            .finish();
        nal(0x01, &rbsp)
    }

    #[test]
    fn a_slice_running_into_the_next_corrupts_the_frame() {
        let cavlc = [&[0x68], &pps_with(0)[..]].concat();
        let picture = |slices: [Vec<u8>; 2]| {
            let mut sample = nal(cavlc[0], &cavlc[1..]);
            sample.extend(slices.concat());
            said(&sample)
        };
        // 20x12 macroblocks
        let whole = picture([skipping_slice(0, 100), skipping_slice(100, 140)]);
        assert_eq!(whole, Vec::<String>::new());
        let corrupt = ["[vist#0:0/h264] corrupt decoded frame"];
        for slices in [
            [skipping_slice(0, 104), skipping_slice(100, 140)],
            // four too many in one, four too few in the other: the sum is right
            [skipping_slice(0, 104), skipping_slice(100, 136)],
            [skipping_slice(0, 96), skipping_slice(100, 140)],
        ] {
            assert_eq!(picture(slices), corrupt);
        }
    }

    #[test]
    fn a_nal_unit_with_the_forbidden_bit_is_skipped_with_ffmpegs_words() {
        let mut sample = nal(0x86, &[0x80]);
        sample.extend(nal(0x65, &slice_header(0, 7)));
        let found = said(&sample);
        assert_eq!(found[0], "[h264] Invalid NAL unit 0, skipping.");
    }

    #[test]
    fn a_reserved_nal_unit_type_is_a_finding() {
        assert_eq!(
            said(&nal(0x11, &[0x80])),
            ["[h264] Unknown NAL code: 17 (8 bits)"]
        );
    }

    #[test]
    fn a_slice_of_an_unknown_pps_breaks_the_header() {
        assert_eq!(
            said(&nal(0x65, &slice_header(5, 7))),
            [
                "[h264] non-existing PPS 5 referenced",
                "[h264] decode_slice_header error",
            ]
        );
    }

    #[test]
    fn a_quick_check_reads_the_slice_header_and_nothing_behind_it() {
        let quick = |sample: &[u8]| {
            let mut found = Vec::new();
            checker_at(false).check(0, sample, &mut found);
            found
        };
        let mut garbage = slice_header(0, 7);
        garbage.extend([0xFF; 16]);

        assert!(!said(&nal(0x65, &garbage)).is_empty());
        assert_eq!(quick(&nal(0x65, &garbage)), Vec::<String>::new());
        assert_eq!(
            quick(&nal(0x65, &slice_header(5, 7))),
            said(&nal(0x65, &slice_header(5, 7)))
        );
    }

    #[test]
    fn a_slice_type_out_of_range_breaks_the_header() {
        assert_eq!(
            said(&nal(0x65, &slice_header(0, 12)))[..2],
            [
                "[h264] slice type 12 too large at 0",
                "[h264] decode_slice_header error"
            ]
        );
    }

    #[test]
    fn a_sei_after_the_first_slice_is_late() {
        let mut sample = nal(0x65, &slice_header(5, 7));
        sample.extend(nal(0x06, &[5, 1, 0, 0x80]));
        let found = said(&sample);
        assert!(
            found.contains(
                &"[h264] Late SEI is not implemented. Update your FFmpeg version to the \
                             newest one from Git. If the problem still occurs, it means that your \
                             file has a feature which has not been implemented."
                    .to_string()
            ),
            "{found:?}"
        );
    }

    #[test]
    fn a_sei_longer_than_its_nal_unit_is_truncated() {
        let mut sample = nal(0x06, &[5, 40, 1, 2, 0x80]);
        sample.extend(nal(0x65, &slice_header(0, 7)));
        assert_eq!(said(&sample)[0], "[h264] SEI type 5 size 40 truncated at 2");
    }

    #[test]
    fn ffmpeg_counts_what_its_cabac_reader_has_left_in_two_byte_steps() {
        // after the 9 bits of initialisation ffmpeg holds two bytes, at an odd start three
        assert_eq!(ffmpeg_bytes_left(10, 9, 100, 0), 88);
        assert_eq!(ffmpeg_bytes_left(10, 16, 100, 0), 86);
        assert_eq!(ffmpeg_bytes_left(10, 23, 100, 1), 87);
        assert_eq!(ffmpeg_bytes_left(10, 24, 100, 1), 85);
        assert_eq!(ffmpeg_bytes_left(10, 1600, 100, 0), -112);
    }

    /// Every picture of the film `make bench` fetches;
    /// `cargo test --release -- --ignored the_test_film` runs it.
    #[test]
    #[ignore]
    fn the_test_film_is_clean_frame_by_frame() {
        use crate::mp4::{self, Movie};
        let path = std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/.tmp/bbb/h264.mp4"));
        let movie = Movie::read(path).unwrap_or_else(|mp4::Failed(why)| panic!("{why}"));
        let (stream, track) = movie
            .tracks
            .iter()
            .enumerate()
            .find(|(_, track)| &track.handler == b"vide")
            .unwrap();
        let entry = &movie.moov[track.sample_entry.clone().unwrap()];
        let (_, body) = mp4::boxes(entry, 86..entry.len())
            .filter_map(Result::ok)
            .find(|(fourcc, _)| fourcc == b"avcC")
            .unwrap();
        let mut codec = H264::new(stream, &entry[body], true);
        let file = std::fs::File::open(path).unwrap();
        // SAFETY: the test film is only read
        let data = unsafe { memmap2::Mmap::map(&file) }.unwrap();
        let samples: Vec<Range<usize>> = movie
            .samples(track)
            .unwrap_or_else(|mp4::Failed(why)| panic!("{why}"))
            .map(|sample| sample.offset as usize..(sample.offset + u64::from(sample.size)) as usize)
            .collect();
        let started = std::time::Instant::now();
        codec.prepare(&crate::verify::Ranges {
            data: &data,
            ranges: &samples,
        });
        let prepared = started.elapsed();
        let said: Vec<String> = samples
            .par_iter()
            .enumerate()
            .flat_map_iter(|(index, range)| {
                let mut found = Vec::new();
                codec.check(index, &data[range.clone()], &mut found);
                found
            })
            .collect();
        eprintln!(
            "in-band parameter sets {prepared:?}, everything {:?}",
            started.elapsed()
        );
        assert_eq!(said, Vec::<String>::new());
        // ffprobe counts 42,945 frames; every one has eight slices
        assert_eq!(codec.pictures.load(Ordering::Relaxed), 42_945);
        assert_eq!(codec.slices.load(Ordering::Relaxed), 343_560);
    }

    #[test]
    fn the_x264_build_is_read_from_its_sei() {
        let nal = b"\x06\x05\x40uuuuuuuuuuuuuuuux264 - core 148 r2643 5c65704";
        assert_eq!(x264_build(nal), Some(148));
        assert_eq!(x264_build(b"\x06\x05\x10nothing"), None);
    }
}

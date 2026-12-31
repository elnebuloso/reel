// SPDX-License-Identifier: LGPL-2.1-or-later
//
// Derived from FFmpeg 6.1.1, rewritten in Rust and changed for reel in 2026. From:
//   libavcodec/hevcdec.c
//   libavcodec/hevc_refs.c
//   libavcodec/h2645_parse.c
//
// Copyright (C) 2012 - 2013 Guillaume Martres
// Copyright (C) 2012 - 2013 Mickael Raulet
// Copyright (C) 2012 - 2013 Gildas Cocherel
// Copyright (C) 2012 - 2013 Wassim Hamidouche

//! `verify` for HEVC: every NAL unit of every sample parsed the way ffmpeg 6.1's decoder reads
//! it, without reconstructing a single sample. Where the stream breaks the syntax and ffmpeg
//! says something, the complaint is what it says there.
//!
//! ffmpeg's HEVC decoder drops a broken slice without a word and never marks a frame corrupt.
//! reel is stricter there: a slice whose coding tree units break their syntax is named
//! `error while decoding CTB x y`, in CTBs as ffmpeg's H.264 decoder names macroblocks, and its
//! picture `corrupt decoded frame`, as ffmpeg says of a broken H.264 picture.
//!
//! A slice needs nothing outside its picture but the parameter sets, so samples are checked in
//! any order and in parallel; only the parameter sets sent inside the stream are gathered first.

mod contexts;
mod ctu;
mod ps;
mod slice;

use std::cell::RefCell;
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use rayon::prelude::*;

use crate::bitstream::{Bits, payload_bits, rbsp};
use crate::h264::split;
use crate::verify::{Codec, Samples, tiled};
use ctu::Broken;
use ps::ParamSets;
use slice::SliceHeader;

const NAME: &str = "[hevc] ";

/// What a thread keeps from one sample to the next, so a sample allocates nothing.
#[derive(Default)]
struct Scratch {
    nals: Vec<Range<usize>>,
    rbsp: Vec<u8>,
    picture: ctu::Picture,
}

thread_local! {
    static SCRATCH: RefCell<Scratch> = RefCell::new(Scratch::default());
}

pub struct Hevc {
    /// ffmpeg's index of the stream, which it names a corrupt frame by.
    stream: usize,
    length_size: usize,
    /// The parameter sets in effect from a sample on, by sample index.
    sets: Vec<(usize, Arc<ParamSets>)>,
    /// Whether slices are parsed to their last CTU or only to the end of their header.
    deep: bool,
    /// What `check` saw, for measuring against ffmpeg's frame count.
    pub pictures: AtomicUsize,
    pub slices: AtomicUsize,
}

/// One picture of a sample: how many CTBs it has and which each slice segment covered,
/// both in tile scan.
struct Picture {
    expected: usize,
    covered: Vec<Range<usize>>,
    broken: bool,
}

/// What became of a slice segment: parsed, left out as ffmpeg leaves it out, or the end of the
/// sample, as a broken header is for ffmpeg.
enum Slice {
    Parsed,
    Skipped,
    Abort(String),
}

impl Hevc {
    /// The checker of a stream whose `hvcC` box body or Matroska CodecPrivate is `config`;
    /// without `deep` a slice is read up to the end of its header.
    pub fn new(stream: usize, config: &[u8], deep: bool) -> Hevc {
        let mut sets = ParamSets::default();
        let mut length_size = 0;
        // like ffmpeg, a configuration that does not start like Annex B is an hvcC record
        if config.len() > 3 && (config[0] != 0 || config[1] != 0 || config[2] > 1) {
            length_size = usize::from(config.get(21).copied().unwrap_or(3) & 3) + 1;
            let mut at = 23;
            for _ in 0..config.get(22).copied().unwrap_or(0) {
                let Some(count) = config.get(at + 1..at + 3) else {
                    break;
                };
                at += 3;
                for _ in 0..u16::from_be_bytes([count[0], count[1]]) {
                    let Some(size) = config.get(at..at + 2) else {
                        break;
                    };
                    let size = usize::from(u16::from_be_bytes([size[0], size[1]]));
                    let Some(nal) = config.get(at + 2..at + 2 + size) else {
                        break;
                    };
                    at += 2 + size;
                    // what is wrong in hvcC ffmpeg says once when it opens the stream; the
                    // slices that need the set say it again
                    let _ = parameter_set(&mut sets, nal);
                }
            }
        } else {
            let mut nals = Vec::new();
            let _ = split(config, 0, &mut nals);
            for nal in nals {
                let _ = parameter_set(&mut sets, &config[nal]);
            }
        }
        Hevc {
            stream,
            length_size,
            sets: vec![(0, Arc::new(sets))],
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

/// The type of a NAL unit of the base layer whose header is valid, from its first two bytes.
fn base_kind(nal: &[u8]) -> Option<u32> {
    let (&[first, second], _) = nal.split_first_chunk::<2>()?;
    let layer = (first & 1) << 5 | second >> 3;
    (first & 0x80 == 0 && second & 7 != 0 && layer == 0).then_some(u32::from(first >> 1 & 0x3F))
}

/// The bits of an RBSP up to its stop bit, by ffmpeg's `get_bit_length` for HEVC: a unit of no
/// more than its header keeps all of it; `None` where ffmpeg drops the unit.
fn bit_length(data: &[u8]) -> Option<usize> {
    let size = data.iter().rposition(|&byte| byte != 0)? + 1;
    if size <= 2 {
        return (data.len() >= 2).then_some(16);
    }
    Some(payload_bits(data))
}

/// Parses a VPS, SPS or PPS NAL unit, header included, into `sets`; anything else is left.
fn parameter_set(sets: &mut ParamSets, nal: &[u8]) -> Result<(), String> {
    let mut scratch = Vec::new();
    let data = rbsp(nal, &mut scratch);
    let (Some(kind), Some(end)) = (base_kind(data), bit_length(data)) else {
        return Ok(());
    };
    let mut bits = Bits::new(data, end);
    bits.skip(16);
    match kind {
        32 => sets.add_vps(&mut bits),
        33 => sets.add_sps(&mut bits),
        34 => sets.add_pps(&mut bits),
        _ => Ok(()),
    }
}

/// Width and height of the picture an SPS NAL unit (header included) describes, cropped by its
/// conformance window.
pub fn sps_size(nal: &[u8]) -> Option<(u32, u32)> {
    let mut scratch = Vec::new();
    let data = rbsp(nal, &mut scratch);
    let mut bits = Bits::new(data, bit_length(data)?);
    bits.skip(16);
    Some(ps::parse_sps(&mut bits, None).ok()?.cropped)
}

impl Codec for Hevc {
    fn prepare(&mut self, samples: &dyn Samples) {
        let length_size = self.length_size;
        // the samples carrying parameter sets are few, finding them is not; their units are
        // copied out on the way, so no sample is read twice
        let found: Vec<(usize, Vec<Vec<u8>>)> = (0..samples.count())
            .into_par_iter()
            .filter_map(|index| {
                let mut units = Vec::new();
                samples.read(index, &mut |sample| {
                    let mut nals = Vec::new();
                    let _ = split(sample, length_size, &mut nals);
                    for nal in nals {
                        let nal = &sample[nal];
                        if base_kind(nal).is_some_and(|kind| (32..=34).contains(&kind)) {
                            units.push(nal.to_vec());
                        }
                    }
                });
                (!units.is_empty()).then_some((index, units))
            })
            .collect();
        let mut current = self.sets[0].1.clone();
        for (index, units) in found {
            let mut changed = (*current).clone();
            for nal in &units {
                let _ = parameter_set(&mut changed, nal);
            }
            if !same_sets(&changed, &current) {
                current = Arc::new(changed);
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
            match split(sample, self.length_size, &mut nals) {
                Err(said) => {
                    complaints.extend(said.into_iter().map(|text| format!("{NAME}{text}")));
                    complaints.push(self.unsubmitted());
                }
                Ok(()) => self.access_unit(index, sample, &nals, scratch, complaints),
            }
            scratch.nals = nals;
        });
    }
}

fn same_sets(a: &ParamSets, b: &ParamSets) -> bool {
    let same = |x: &Option<Arc<_>>, y: &Option<Arc<_>>| match (x, y) {
        (Some(x), Some(y)) => Arc::ptr_eq(x, y),
        (None, None) => true,
        _ => false,
    };
    a.vps.iter().zip(&b.vps).all(|(x, y)| x == y)
        && a.sps.iter().zip(&b.sps).all(|(x, y)| same(x, y))
        && a.pps.iter().zip(&b.pps).all(|(x, y)| x == y)
}

/// Says each line of `text` as ffmpeg's HEVC decoder; an empty one is a refusal without words.
fn say(complaints: &mut Vec<String>, text: &str) {
    complaints.extend(
        text.split('\n')
            .filter(|line| !line.is_empty())
            .map(|line| format!("{NAME}{line}")),
    );
}

impl Hevc {
    /// What ffmpeg says of a packet its decoder refused.
    fn unsubmitted(&self) -> String {
        format!(
            "[vist#0:{}/hevc] Error submitting packet to decoder: Invalid data found when \
             processing input",
            self.stream
        )
    }

    fn access_unit(
        &self,
        index: usize,
        sample: &[u8],
        nals: &[Range<usize>],
        scratch: &mut Scratch,
        complaints: &mut Vec<String>,
    ) {
        let base = self.sets_for(index);
        let mut local: Option<ParamSets> = None;
        let mut pictures: Vec<Picture> = Vec::new();
        let mut current: Option<SliceHeader> = None;
        let mut first_kind = 0;
        let mut slices = 0;
        // ffmpeg numbers the units it kept, not the ones with a broken header
        let mut number = 0;
        for range in nals {
            let data = rbsp(&sample[range.clone()], &mut scratch.rbsp);
            let Some(end) = bit_length(data) else {
                continue;
            };
            let (first, second) = (data[0], data[1]);
            let kind = u32::from(first >> 1 & 0x3F);
            if first & 0x80 != 0 || second & 7 == 0 {
                let named = if first & 0x80 != 0 { 0 } else { kind };
                say(complaints, &format!("Invalid NAL unit {named}, skipping."));
                continue;
            }
            number += 1;
            if base_kind(data).is_none() {
                continue;
            }
            let sets = local.as_ref().unwrap_or(base);
            let mut bits = Bits::new(data, end);
            bits.skip(16);
            match kind {
                32..=34 => {
                    let mut changed = local.take().unwrap_or_else(|| base.clone());
                    let result = match kind {
                        32 => changed.add_vps(&mut bits),
                        33 => changed.add_sps(&mut bits),
                        _ => changed.add_pps(&mut bits),
                    };
                    if let Err(text) = result {
                        say(complaints, &text);
                    }
                    local = Some(changed);
                }
                39 => {
                    if let Some(text) = sei(&mut bits) {
                        say(complaints, &text);
                    }
                }
                0..=9 | 16..=21 => {
                    slices += 1;
                    let parsed = self.slice(
                        &mut bits,
                        kind,
                        sets,
                        &mut current,
                        &mut first_kind,
                        &mut pictures,
                        &mut scratch.picture,
                        complaints,
                    );
                    if let Slice::Abort(text) = parsed {
                        say(complaints, &text);
                        say(
                            complaints,
                            &format!("Error parsing NAL unit #{}.", number - 1),
                        );
                        complaints.push(self.unsubmitted());
                        match pictures.last_mut() {
                            Some(picture) => picture.broken = true,
                            None => pictures.push(Picture {
                                expected: 0,
                                covered: Vec::new(),
                                broken: true,
                            }),
                        }
                        break;
                    }
                }
                _ => {}
            }
        }
        if pictures
            .iter_mut()
            .any(|picture| picture.broken || !tiled(&mut picture.covered, picture.expected))
        {
            complaints.push(format!(
                "[vist#0:{}/hevc] corrupt decoded frame",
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
        kind: u32,
        sets: &ParamSets,
        current: &mut Option<SliceHeader>,
        first_kind: &mut u32,
        pictures: &mut Vec<Picture>,
        picture: &mut ctu::Picture,
        complaints: &mut Vec<String>,
    ) -> Slice {
        let first_slice = bits.peek() >> 63 == 1;
        if first_slice && current.is_some() {
            say(
                complaints,
                "Two slices reporting being the first in the same frame.",
            );
            return Slice::Skipped;
        }
        if !first_slice && current.is_none() {
            // shortcut: ffmpeg reads the header first, and says what is wrong in it before this
            say(complaints, "First slice in a frame missing.");
            return Slice::Skipped;
        }
        let mut remarks = Vec::new();
        let parsed = slice::parse(bits, kind, sets, current.as_ref(), &mut remarks);
        for remark in &remarks {
            say(complaints, remark);
        }
        let header = match parsed {
            Ok(header) => header,
            Err(text) => return Slice::Abort(text),
        };
        let sps = &header.pps.sps;
        if first_slice {
            *first_kind = kind;
            pictures.push(Picture {
                expected: (sps.ctb_width * sps.ctb_height) as usize,
                covered: Vec::new(),
                broken: false,
            });
            picture.start(sps);
        } else if kind != *first_kind {
            return Slice::Abort(format!(
                "Non-matching NAL types of the VCL NALUs: {} {kind}",
                *first_kind
            ));
        }
        *current = Some(header.clone());
        let counted = pictures.last_mut().unwrap();
        if sps.profile_idc == 9 {
            say(
                complaints,
                "SCC profile is not yet implemented in hevc native decoder.",
            );
            counted.broken = true;
            return Slice::Skipped;
        }
        // shortcut: palette mode and CABAC bypass alignment are not parsed, as ffmpeg does not;
        // such a slice is taken as whole
        if !self.deep || sps.palette_mode || sps.cabac_bypass_alignment {
            counted.covered.clear();
            counted.covered.push(0..counted.expected);
            return Slice::Parsed;
        }
        let mut said = Vec::new();
        let result = ctu::slice_data(bits.data(), bits.end(), &header, picture, &mut said);
        for text in &said {
            say(complaints, text);
        }
        match result {
            Ok(covered) => {
                let first = header.pps.rs_to_ts[header.segment_address as usize] as usize;
                counted.covered.push(first..first + covered);
            }
            Err(Broken(lines)) => {
                for line in &lines {
                    say(complaints, line);
                }
                counted.broken = true;
            }
        }
        Slice::Parsed
    }
}

/// The SEI messages of a prefix SEI NAL unit, framed as ffmpeg's `ff_hevc_decode_nal_sei`
/// reads them. ffmpeg says nothing of a broken frame and stops reading the unit there; of
/// the messages, only active parameter sets can make it say something.
fn sei(bits: &mut Bits) -> Option<String> {
    let data = bits.data();
    let start = bits.position() / 8;
    let end = (start + bits.left().max(0) as usize / 8).min(data.len());
    let mut at = start;
    loop {
        let mut kind = 0u32;
        let mut byte = 0xFF;
        while byte == 0xFF {
            if end - at < 2 {
                return None;
            }
            byte = data[at];
            at += 1;
            kind += u32::from(byte);
        }
        let mut size = 0usize;
        byte = 0xFF;
        while byte == 0xFF {
            if end - at < 1 + size {
                return None;
            }
            byte = data[at];
            at += 1;
            size += usize::from(byte);
        }
        if end - at < size {
            return None;
        }
        if kind == 129 {
            let mut payload = Bits::new(&data[at..at + size], size * 8);
            payload.skip(6);
            let count = payload.ue();
            if count > 15 {
                return Some(format!("num_sps_ids_minus1 {} invalid", count as i32));
            }
            let id = payload.ue();
            if id >= 16 {
                return Some(format!("active_parameter_set_id {id} invalid"));
            }
        }
        at += size;
        if at >= end {
            return None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ps::tests::{Writer, pps, sps, vps};

    /// A NAL unit of `kind` around `rbsp`, behind a four byte length.
    fn nal(kind: u8, rbsp: &[u8]) -> Vec<u8> {
        let mut unit = ((rbsp.len() + 2) as u32).to_be_bytes().to_vec();
        unit.extend([kind << 1, 1]);
        unit.extend_from_slice(rbsp);
        unit
    }

    /// An hvcC record with a VPS, SPS and PPS and four byte lengths.
    fn hvcc(pps_rbsp: &[u8]) -> Vec<u8> {
        let mut config = vec![1, 1, 0x60, 0, 0, 0, 0x90, 0, 0, 0, 0, 0, 90, 0xF0, 0, 0xFC];
        config.extend([0xFD, 0xF8, 0xF8, 0, 0, 0x0F, 3]);
        for (kind, rbsp) in [(32u8, vps()), (33, sps(64, 48)), (34, pps_rbsp.to_vec())] {
            config.extend([kind, 0, 1]);
            config.extend(((rbsp.len() + 2) as u16).to_be_bytes());
            config.extend([kind << 1, 1]);
            config.extend(rbsp);
        }
        config
    }

    fn said(deep: bool, sample: &[u8]) -> Vec<String> {
        let mut found = Vec::new();
        Hevc::new(0, &hvcc(&pps(false, None, false)), deep).check(0, sample, &mut found);
        found
    }

    /// The header of the first I slice of an IDR picture on PPS `pps_id`, up to its data.
    fn idr_header(pps_id: u64) -> Vec<u8> {
        Writer::new()
            .u(1, 1)
            .u(1, 0)
            .ue(pps_id)
            .ue(2)
            .u(1, 1)
            .u(1, 1)
            .se(0)
            .u(1, 0)
            .finish()
    }

    #[test]
    fn an_hvcc_record_gives_the_parameter_sets_and_the_length_size() {
        let codec = Hevc::new(0, &hvcc(&pps(false, None, false)), true);
        assert_eq!(codec.length_size, 4);
        let sets = codec.sets_for(0);
        assert!(sets.vps[0].is_some() && sets.sps[0].is_some() && sets.pps[0].is_some());
    }

    #[test]
    fn a_slice_of_an_unknown_pps_ends_the_packet_with_ffmpegs_words() {
        assert_eq!(
            said(false, &nal(19, &idr_header(3))),
            [
                "[hevc] PPS id out of range: 3",
                "[hevc] Error parsing NAL unit #0.",
                "[vist#0:0/hevc] Error submitting packet to decoder: Invalid data found when \
                 processing input",
                "[vist#0:0/hevc] corrupt decoded frame",
            ]
        );
    }

    #[test]
    fn a_nal_unit_with_a_broken_header_is_skipped_with_ffmpegs_words() {
        let mut sample = nal(0x40, &[0x80]);
        sample.extend(nal(35, &[0x50]));
        let mut zero_tid = nal(35, &[0x50]);
        zero_tid[5] = 0;
        sample.extend(zero_tid);
        assert_eq!(
            said(false, &sample),
            [
                "[hevc] Invalid NAL unit 0, skipping.",
                "[hevc] Invalid NAL unit 35, skipping."
            ]
        );
    }

    #[test]
    fn a_quick_check_reads_the_slice_header_and_nothing_behind_it() {
        let mut garbage = idr_header(0);
        garbage.extend([0x5A; 16]);
        assert_eq!(said(false, &nal(19, &garbage)), Vec::<String>::new());
        let deep = said(true, &nal(19, &garbage));
        assert!(
            deep.iter()
                .any(|text| text.starts_with("[hevc] error while decoding CTB ")),
            "{deep:?}"
        );
        assert_eq!(
            deep.last().unwrap(),
            "[vist#0:0/hevc] corrupt decoded frame"
        );
    }

    #[test]
    fn a_slice_that_is_not_the_first_needs_the_first() {
        let header = Writer::new()
            .u(1, 0)
            .ue(0)
            .u(4, 1)
            .ue(2)
            .u(1, 1)
            .u(1, 1)
            .se(0)
            .u(1, 0)
            .finish();
        assert_eq!(
            said(false, &nal(1, &header)),
            ["[hevc] First slice in a frame missing."]
        );
        let mut twice = nal(19, &idr_header(0));
        twice.extend(nal(19, &idr_header(0)));
        assert_eq!(
            said(false, &twice),
            ["[hevc] Two slices reporting being the first in the same frame."]
        );
    }

    #[test]
    fn an_active_parameter_sets_message_out_of_range_is_named() {
        let payload = Writer::new().u(4, 0).u(2, 0).ue(16).finish();
        let mut rbsp = vec![129, payload.len() as u8];
        rbsp.extend(payload);
        rbsp.push(0x80);
        assert_eq!(
            said(false, &nal(39, &rbsp)),
            ["[hevc] num_sps_ids_minus1 16 invalid"]
        );
    }

    /// Every picture of the HEVC film `make bench` makes;
    /// `cargo test --release -- --ignored hevc_test_film` runs it.
    #[test]
    #[ignore]
    fn the_hevc_test_film_is_clean_frame_by_frame() {
        use crate::mp4::{self, Movie};
        let path = std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/.tmp/bbb/hevc.mp4"));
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
            .find(|(fourcc, _)| fourcc == b"hvcC")
            .unwrap();
        let file = std::fs::File::open(path).unwrap();
        // SAFETY: the test film is only read
        let data = unsafe { memmap2::Mmap::map(&file) }.unwrap();
        let samples: Vec<Range<usize>> = movie
            .samples(track)
            .unwrap_or_else(|mp4::Failed(why)| panic!("{why}"))
            .map(|sample| sample.offset as usize..(sample.offset + u64::from(sample.size)) as usize)
            .collect();
        for deep in [false, true] {
            let mut codec = Hevc::new(stream, &entry[body.clone()], deep);
            let started = std::time::Instant::now();
            codec.prepare(&crate::verify::Ranges {
                data: &data,
                ranges: &samples,
            });
            let said: Vec<String> = samples
                .par_iter()
                .enumerate()
                .flat_map_iter(|(index, range)| {
                    let mut found = Vec::new();
                    codec.check(index, &data[range.clone()], &mut found);
                    found
                })
                .collect();
            eprintln!("deep {deep}: {:?}", started.elapsed());
            assert_eq!(said, Vec::<String>::new());
            // ffprobe counts 15,840 frames; x265 writes one slice to each
            assert_eq!(codec.pictures.load(Ordering::Relaxed), 15_840);
            assert_eq!(codec.slices.load(Ordering::Relaxed), 15_840);
        }
    }

    #[test]
    fn the_picture_size_comes_from_the_sps_cropped() {
        let mut unit = vec![0x42, 0x01];
        unit.extend(sps(64, 48));
        assert_eq!(sps_size(&unit), Some((64, 48)));
    }
}

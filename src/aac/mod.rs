// SPDX-License-Identifier: LGPL-2.1-or-later
//
// Derived from FFmpeg 6.1.1, rewritten in Rust and changed for reel in 2026. From:
//   libavcodec/aacdec_template.c
//   libavcodec/mpeg4audio.c
//
// Copyright (c) 2005-2006 Oded Shimon ( ods15 ods15 dyndns org )
// Copyright (c) 2006-2007 Maxim Gavrilov ( maxim.gavrilov gmail com )
// Copyright (c) 2008-2013 Alex Converse <alex.converse@gmail.com>
// Copyright (c) 2008-2010 Paul Kendall <paul@kcbbs.gen.nz>
// Copyright (c) 2010      Janne Grunau <janne-libav@jannau.net>
// Copyright (c) 2013 MIPS Technologies, Inc., California.
// Copyright (c) 2008 Baptiste Coudurier <baptiste.coudurier@free.fr>
// Copyright (c) 2009 Alex Converse <alex.converse@gmail.com>

//! `verify` for AAC: every raw data block parsed to its last Huffman codeword, the way ffmpeg's
//! decoder reads it, without reconstructing a single sample. Where the stream breaks the syntax,
//! the complaint is the one ffmpeg 6.1 logs there.
//!
//! A frame needs nothing from the one before it, so frames are checked in any order and in
//! parallel. ffmpeg carries a little state from frame to frame (which channel element went where,
//! warnings it gives once); reel starts every frame from the stream's configuration.
//!
//! The SBR data of HE-AAC is the exception: it builds on the frame before. Each frame puts its own
//! aside, and `finish` parses them in order.

mod ps;
mod sbr;
mod tables;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

use crate::bitstream::Bits;
use crate::verify::{Codec, Samples, missing_feature, request_sample};
use sbr::{Payload, Step};
use tables::{SCALEFACTOR, SPECTRAL, SWB_OFFSET_128, SWB_OFFSET_1024};

const NAME: &str = "[aac] ";
const OVERREAD: &str = "Input buffer exhausted before END element found";
const INVALID: &str = "Invalid data found when processing input";

// syntactic elements of a raw data block
const SCE: u32 = 0;
const CPE: u32 = 1;
const CCE: u32 = 2;
const LFE: u32 = 3;
const DSE: u32 = 4;
const PCE: u32 = 5;
const FIL: u32 = 6;
const END: u32 = 7;

const NOISE_BT: u8 = 13;
const EIGHT_SHORT_SEQUENCE: u32 = 2;
const AOT_AAC_MAIN: u32 = 1;
const AOT_AAC_LC: u32 = 2;
/// The scalefactor bands a Main profile predictor reaches, by sampling frequency index.
const PRED_SFB_MAX: [usize; 13] = [33, 33, 38, 40, 40, 40, 41, 41, 37, 37, 37, 34, 34];

const SAMPLE_RATES: [u32; 13] = [
    96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
];

/// A Huffman codebook looked up 8 bits at a time: what a prefix decodes to, or where the
/// subtable for the bits after a longer prefix starts.
struct Huffman {
    table: Vec<Entry>,
}

#[derive(Clone, Copy, Default)]
struct Entry {
    value: u16,
    length: u8,
    /// The width of the subtable `value` points to; zero for a decoded entry.
    more: u8,
}

const FIRST: u8 = 8;

impl Huffman {
    /// The codebook of `codes`, (code, length) by symbol; a symbol decodes to `value(symbol)`.
    fn new(codes: &[(u32, u8)], value: impl Fn(usize) -> u16) -> Huffman {
        let mut table = vec![Entry::default(); 1 << FIRST];
        let mut widths = [0u8; 1 << FIRST];
        for &(code, length) in codes {
            if length > FIRST {
                let prefix = (code >> (length - FIRST)) as usize;
                widths[prefix] = widths[prefix].max(length - FIRST);
            }
        }
        for (prefix, &width) in widths.iter().enumerate() {
            if width > 0 {
                table[prefix] = Entry {
                    value: table.len() as u16,
                    length: FIRST,
                    more: width,
                };
                table.resize(table.len() + (1 << width), Entry::default());
            }
        }
        for (symbol, &(code, length)) in codes.iter().enumerate() {
            let value = value(symbol);
            let (first, free, length) = if length <= FIRST {
                let free = FIRST - length;
                ((code as usize) << free, free, length)
            } else {
                let rest = length - FIRST;
                let sub = table[(code >> rest) as usize];
                let free = sub.more - rest;
                let low = (code & ((1 << rest) - 1)) as usize;
                (usize::from(sub.value) + (low << free), free, rest)
            };
            table[first..first + (1 << free)].fill(Entry {
                value,
                length,
                more: 0,
            });
        }
        Huffman { table }
    }

    #[inline]
    fn read(&self, bits: &mut Bits) -> u16 {
        let word = bits.peek();
        let entry = self.table[(word >> (64 - FIRST)) as usize];
        if entry.more == 0 {
            bits.skip(usize::from(entry.length));
            return entry.value;
        }
        let index = (word << FIRST) >> (64 - entry.more);
        let sub = self.table[usize::from(entry.value) + index as usize];
        bits.skip(usize::from(FIRST + sub.length));
        sub.value
    }
}

struct Books {
    scalefactor: Huffman,
    /// Per spectral codebook, each codeword as the count of sign bits behind it plus 16 times
    /// the count of escape sequences behind those.
    spectral: Vec<Huffman>,
}

fn books() -> &'static Books {
    static BOOKS: OnceLock<Books> = OnceLock::new();
    BOOKS.get_or_init(|| Books {
        scalefactor: Huffman::new(&SCALEFACTOR, |symbol| symbol as u16),
        spectral: SPECTRAL
            .iter()
            .enumerate()
            .map(|(book, codes)| {
                // books 1, 2, 5 and 6 code signed values; the others are unsigned with one sign
                // bit per value that is not zero, book 11 with 16 as escape
                let (dimension, modulo, unsigned) = match book + 1 {
                    1 | 2 => (4, 3, false),
                    3 | 4 => (4, 3, true),
                    5 | 6 => (2, 9, false),
                    7 | 8 => (2, 8, true),
                    9 | 10 => (2, 13, true),
                    _ => (2, 17, true),
                };
                Huffman::new(codes, |symbol| {
                    if !unsigned {
                        return 0;
                    }
                    let mut rest = symbol;
                    let mut value = 0;
                    for _ in 0..dimension {
                        let digit = rest % modulo;
                        rest /= modulo;
                        value += u16::from(digit != 0) + 16 * u16::from(digit == 16);
                    }
                    value
                })
            })
            .collect(),
    })
}

/// How far `bits` got as ffmpeg counts: its reader stops eight bits behind the end of the packet.
fn spent(bits: &Bits) -> usize {
    bits.position().min(bits.end() + 8)
}

/// What the stream's AudioSpecificConfig settles for every frame.
#[derive(Default)]
struct Config {
    object_type: u32,
    sampling_index: usize,
    chan_config: u32,
    /// The channel elements a program config element lists; `None` without one.
    tags: Option<Vec<(u32, u32)>>,
    /// Whether SBR was signalled present or absent; `None` where only the stream can tell.
    sbr: Option<bool>,
    /// Whether SBR may carry Parametric Stereo.
    ps: bool,
}

impl Config {
    /// An AudioSpecificConfig of a kind reel can check: AAC Main, LC, SSR or LTP, possibly
    /// behind SBR or PS signalling, with 1024 samples per frame.
    fn parse(data: &[u8]) -> Option<Config> {
        let mut bits = Bits::new(data, data.len() * 8);
        let object_type = |bits: &mut Bits| match bits.bits(5) {
            31 => 32 + bits.bits(6),
            kind => kind,
        };
        let sampling_index = |bits: &mut Bits| {
            let index = bits.bits(4);
            if index == 15 {
                bits.skip(24);
            }
            index as usize
        };
        let mut config = Config {
            object_type: object_type(&mut bits),
            sampling_index: sampling_index(&mut bits),
            chan_config: bits.bits(4),
            tags: None,
            sbr: None,
            ps: false,
        };
        let ps;
        if matches!(config.object_type, 5 | 29) {
            config.sbr = Some(true);
            ps = (config.object_type == 29).then_some(true);
            sampling_index(&mut bits);
            config.object_type = object_type(&mut bits);
        } else {
            (config.sbr, ps) = sync_extension(data, bits.position(), config.sampling_index);
        }
        config.ps = config.chan_config < 2 && ps.unwrap_or(config.object_type == AOT_AAC_LC);
        // shortcut: a frame of 960 samples needs the band tables of 960/120 windows, which reel
        // does not carry; such a stream stays unchecked until one turns up
        let frame_length_short = bits.bit();
        if !(1..=4).contains(&config.object_type)
            || config.sampling_index > 12
            || frame_length_short
            || matches!(config.chan_config, 8..=10 | 15)
        {
            return None;
        }
        if bits.bit() {
            bits.skip(14);
        }
        bits.skip(1);
        if config.chan_config == 0 {
            let mut quiet = Vec::new();
            let mut frame = Frame::new(&config, true, data, &mut quiet);
            frame.bits.seek(bits.position() + 4);
            let tags = frame.pce(0).ok()?;
            let channels: u32 = tags
                .iter()
                .map(|&(kind, _)| [1, 2, 0, 1][kind as usize])
                .sum();
            config.ps &= channels < 2;
            config.tags = Some(tags);
            return Some(config);
        }
        (bits.left() >= 0).then_some(config)
    }
}

/// The SBR and the Parametric Stereo signalled by a sync extension behind the specific config,
/// looked for bit by bit from bit `from` on as ffmpeg's `ff_mpeg4audio_get_config_gb` does.
fn sync_extension(data: &[u8], from: usize, sampling_index: usize) -> (Option<bool>, Option<bool>) {
    let mut bits = Bits::new(data, data.len() * 8);
    bits.seek(from);
    while bits.left() > 15 {
        if bits.peek() >> 53 != 0x2B7 {
            bits.skip(1);
            continue;
        }
        bits.skip(11);
        let mut sbr = None;
        if bits.bits(5) == 5 {
            sbr = Some(bits.bit());
            if sbr == Some(true) {
                let index = bits.bits(4);
                if index == 15 {
                    // an explicit rate is taken as differing from the core's
                    bits.skip(24);
                }
                if index as usize == sampling_index {
                    sbr = None;
                }
            }
        }
        let ps = (bits.left() > 11 && bits.bits(11) == 0x548).then(|| bits.bit());
        return (sbr, ps);
    }
    (None, None)
}

/// The checker of one AAC track.
pub struct Aac {
    stream: usize,
    config: Config,
    /// Whether a frame is parsed to its END element or only to the ics_info of its first
    /// channel element.
    deep: bool,
    /// The frames `check` parsed without a complaint, for measuring against ffmpeg's count.
    pub frames: AtomicUsize,
    /// Of each frame of a stream with SBR its sample, its place in there, and what `sbr` needs
    /// of it.
    sbr: Mutex<Vec<(usize, usize, Vec<Step>)>>,
}

impl Aac {
    /// The checker of stream number `stream` whose decoder specific info is `config`: an
    /// AudioSpecificConfig, or nothing where every frame brings an ADTS header. `None` for a
    /// configuration reel cannot check.
    pub fn new(stream: usize, config: &[u8], deep: bool) -> Option<Aac> {
        let config = if config.is_empty() {
            Config {
                ps: true,
                ..Config::default()
            }
        } else {
            Config::parse(config)?
        };
        Some(Aac {
            stream,
            config,
            deep,
            frames: AtomicUsize::new(0),
            sbr: Mutex::default(),
        })
    }

    /// Checks the frame at place `part` of the sample with this index.
    pub fn check_part(
        &self,
        index: usize,
        part: usize,
        sample: &[u8],
        complaints: &mut Vec<String>,
    ) {
        let mut steps = Vec::new();
        self.frame(index + part == 0, sample, &mut steps, complaints);
        if !steps.is_empty() {
            self.sbr.lock().unwrap().push((index, part, steps));
        }
    }

    fn frame(
        &self,
        first: bool,
        sample: &[u8],
        steps: &mut Vec<Step>,
        complaints: &mut Vec<String>,
    ) {
        if sample.is_empty() {
            return;
        }
        // like ffmpeg, bytes left behind END that are not all zero are decoded as a frame of
        // their own; a failure there reaches the program as a decoding error
        let mut rest = sample;
        let mut audio = false;
        loop {
            let mut frame = Frame::new(&self.config, first, rest, complaints);
            frame.quick = !self.deep;
            let parsed = frame.parse();
            steps.append(&mut frame.steps);
            match parsed {
                Ok(()) if frame.quick => {
                    // where a frame ends is only known once its spectral data is read
                    self.frames.fetch_add(1, Ordering::Relaxed);
                    return;
                }
                Ok(()) => {
                    audio |= frame.audio_found;
                    if !steps.is_empty() {
                        steps.push(Step::Decoded);
                    }
                    let used = frame.bits.position().div_ceil(8).min(rest.len());
                    if rest[used..].iter().all(|&byte| byte == 0) {
                        self.frames.fetch_add(1, Ordering::Relaxed);
                        return;
                    }
                    rest = &rest[used..];
                }
                Err(failed) => {
                    if let Some(text) = failed.text {
                        frame.say(&text);
                    }
                    let stage = if audio {
                        "Decoding error"
                    } else {
                        "Error submitting packet to decoder"
                    };
                    complaints.push(format!(
                        "[aist#0:{}/aac] {stage}: {}",
                        self.stream, failed.why
                    ));
                    return;
                }
            }
        }
    }
}

impl Codec for Aac {
    /// SBR the configuration leaves open counts as present when it turns up before the end of
    /// the first intact frame.
    fn prepare(&mut self, samples: &dyn Samples) {
        if self.config.sbr.is_some() {
            return;
        }
        let (mut found, mut intact) = (false, false);
        for index in 0..samples.count() {
            samples.read(index, &mut |sample| {
                let mut quiet = Vec::new();
                let mut frame = Frame::new(&self.config, true, sample, &mut quiet);
                intact = frame.parse().is_ok() && frame.audio_found;
                found = frame.sbr_found;
            });
            if found || intact {
                break;
            }
        }
        if found {
            self.config.sbr = Some(true);
        }
    }

    fn check(&self, index: usize, sample: &[u8], complaints: &mut Vec<String>) {
        self.check_part(index, 0, sample, complaints);
    }

    fn finish(&self) -> Vec<(usize, String)> {
        let mut frames = std::mem::take(&mut *self.sbr.lock().unwrap());
        frames.sort_unstable_by_key(|&(index, part, _)| (index, part));
        sbr::check(frames.into_iter().map(|(index, _, steps)| (index, steps)))
    }
}

/// Why a frame failed: what ffmpeg logged, if anything, and the error it gave up with.
#[derive(Debug)]
struct Failed {
    text: Option<String>,
    why: &'static str,
}

type Parse<T> = Result<T, Failed>;

fn invalid<T>(text: impl Into<String>) -> Parse<T> {
    Err(Failed {
        text: Some(text.into()),
        why: INVALID,
    })
}

/// What an individual channel stream's ics_info says.
#[derive(Clone, Copy, Default)]
struct IcsInfo {
    sequence: u32,
    max_sfb: usize,
    groups: usize,
    group_len: [u8; 8],
    predictor: bool,
    sampling_index: usize,
}

impl IcsInfo {
    fn short(&self) -> bool {
        self.sequence == EIGHT_SHORT_SEQUENCE
    }

    fn offsets(&self) -> &'static [u16] {
        if self.short() {
            SWB_OFFSET_128[self.sampling_index]
        } else {
            SWB_OFFSET_1024[self.sampling_index]
        }
    }

    fn num_swb(&self) -> usize {
        self.offsets().len() - 1
    }
}

/// One frame being parsed, with what ffmpeg settles for it while reading.
struct Frame<'a> {
    bits: Bits<'a>,
    /// Whether this is the first frame of the stream.
    first: bool,
    sbr: Option<bool>,
    ps: bool,
    sbr_found: bool,
    /// What the SBR of a stream that has it needs of this frame.
    steps: Vec<Step>,
    audio_found: bool,
    object_type: u32,
    sampling_index: usize,
    chan_config: u32,
    tags: Option<Vec<(u32, u32)>>,
    /// The channel elements placed so far by position, ffmpeg's `tags_mapped`.
    mapped: usize,
    stereo_from_mono: bool,
    /// The band type of each scalefactor band of the last channel stream, window groups in turn.
    bands: [u8; 120],
    /// Stops after the ics_info of the first channel element: what follows is Huffman coded.
    quick: bool,
    complaints: &'a mut Vec<String>,
}

impl<'a> Frame<'a> {
    fn new(
        config: &Config,
        first: bool,
        data: &'a [u8],
        complaints: &'a mut Vec<String>,
    ) -> Frame<'a> {
        Frame {
            bits: Bits::new(data, data.len() * 8),
            first,
            sbr: config.sbr,
            ps: config.ps,
            sbr_found: false,
            steps: Vec::new(),
            audio_found: false,
            object_type: config.object_type,
            sampling_index: config.sampling_index,
            chan_config: config.chan_config,
            tags: config.tags.clone(),
            mapped: 0,
            stereo_from_mono: false,
            bands: [0; 120],
            quick: false,
            complaints,
        }
    }

    /// Logs what ffmpeg logs without giving up, one complaint per line.
    fn say(&mut self, text: &str) {
        self.complaints.extend(
            text.split('\n')
                .filter(|line| !line.is_empty())
                .map(|line| format!("{NAME}{line}")),
        );
    }

    /// `aac_decode_frame_int`: the ADTS header if there is one, then every element to END.
    fn parse(&mut self) -> Parse<()> {
        if self.bits.peek() >> 52 == 0xFFF {
            self.adts_header()?;
        }
        let alignment = self.bits.position();
        let mut presence = [[0u8; 16]; 4];
        // the last channel element: its kind, and the one of the configuration it stands for
        let mut last: Option<(u32, (u32, u32))> = None;
        let mut pce_found = false;
        loop {
            let kind = self.bits.bits(3);
            if kind == END {
                return Ok(());
            }
            let mut id = self.bits.bits(4);
            if self.chan_config == 0 && self.tags.is_none() && kind != PCE {
                // no channel layout known: ffmpeg fails without a word of its own
                return Err(Failed {
                    text: None,
                    why: INVALID,
                });
            }
            if kind < DSE {
                let seen = &mut presence[kind as usize][id as usize];
                if *seen > 1 {
                    return invalid(format!("channel element {kind}.{id} duplicate"));
                }
                *seen += 1;
                let Some(element) = self.place(kind, id) else {
                    return invalid(format!("channel element {kind}.{id} is not allocated"));
                };
                last = Some((kind, element));
                if kind != CCE {
                    self.step(Step::Element(element));
                }
            }
            match kind {
                SCE | LFE if self.quick => {
                    self.bits.skip(8);
                    self.ics_info()?;
                    return Ok(());
                }
                CPE if self.quick => {
                    if self.common_window()?.is_none() {
                        self.bits.skip(8);
                        self.ics_info()?;
                    }
                    return Ok(());
                }
                SCE | LFE => {
                    self.ics(None)?;
                }
                CPE => self.cpe()?,
                CCE => {
                    // only coupling after the filterbank gives the element a signal of its own
                    if self.cce()? {
                        self.step(Step::Element((kind, id)));
                    }
                }
                DSE => self.data_stream()?,
                PCE => {
                    let tags = self.pce(alignment)?;
                    if pce_found {
                        self.say(
                            "Not evaluating a further program_config_element as this \
                             construct is dubious at best.",
                        );
                    } else {
                        self.tags = Some(tags);
                        self.chan_config = 0;
                        pce_found = true;
                    }
                }
                FIL => {
                    if id == 15 {
                        id += self.bits.bits(8) - 1;
                    }
                    if self.bits.left() < 8 * id as isize {
                        return invalid(format!("TYPE_FIL: {OVERREAD}"));
                    }
                    let mut count = id as isize;
                    while count > 0 {
                        count -= self.extension_payload(count, last) as isize;
                    }
                }
                _ => unreachable!("three bits name eight elements"),
            }
            if kind != CCE && kind < DSE {
                self.audio_found = true;
            }
            if self.bits.left() < 3 {
                return invalid(OVERREAD);
            }
        }
    }

    /// `parse_adts_frame_header`: the header sets object type, rate and channels for its frame.
    fn adts_header(&mut self) -> Parse<()> {
        let bits = &mut self.bits;
        bits.skip(15);
        let crc_absent = bits.bit();
        let object_type = bits.bits(2) + 1;
        let sampling_index = bits.bits(4) as usize;
        bits.skip(1);
        let chan_config = bits.bits(3);
        bits.skip(4);
        let size = bits.bits(13);
        bits.skip(11);
        let blocks = bits.bits(2) + 1;
        if sampling_index > 12 || size < 7 {
            return invalid("Error decoding AAC frame header.");
        }
        if blocks != 1 {
            self.say(&request_sample("More than one AAC RDB per ADTS frame"));
        }
        self.chan_config = chan_config;
        self.object_type = object_type;
        self.sampling_index = sampling_index;
        if !crc_absent {
            self.bits.skip(16);
        }
        Ok(())
    }

    /// Keeps a step for the SBR of this stream, if it has any.
    fn step(&mut self, step: Step) {
        if self.sbr == Some(true) && !self.quick {
            self.steps.push(step);
        }
    }

    /// `get_che`: the channel element ffmpeg finds for this one, if any, placing the elements of
    /// a default channel configuration by their position in the frame.
    fn place(&mut self, kind: u32, id: u32) -> Option<(u32, u32)> {
        if self.chan_config == 0 {
            let tags = self.tags.as_ref()?;
            return tags.contains(&(kind, id)).then_some((kind, id));
        }
        if self.mapped == 0 && kind == CPE && self.chan_config == 1 {
            self.chan_config = 2;
            self.ps = false;
        }
        if self.mapped == 0 && kind == SCE && self.chan_config == 2 {
            self.stereo_from_mono = true;
            self.ps = true;
        }
        let config = self.chan_config;
        let m = self.mapped;
        let last = [0, 1, 1, 2, 3, 3, 4, 5, 0, 0, 0, 5, 5, 16, 5, 0][config as usize] - 1;
        // ffmpeg's switch falls through from the configuration down: a step applies to every
        // configuration at or above it in this order
        let rank = match config {
            14 => 0,
            13 => 1,
            12 | 7 => 2,
            11 => 3,
            6 => 4,
            5 => 5,
            4 => 6,
            3 | 2 => 8,
            1 => 9,
            _ => return None,
        };
        let last_channel = m as i32 == last && (kind == LFE || kind == SCE);
        let steps: [Option<(u32, u32)>; 10] = [
            (m > 2 && ((kind == CPE && id < 3) || (kind == LFE && id < 1))).then_some((kind, id)),
            (m > 3
                && ((kind == CPE && id < 8) || (kind == SCE && id < 6) || (kind == LFE && id < 2)))
                .then_some((kind, id)),
            (m == 3 && kind == CPE).then_some((CPE, 2)),
            (m == 3 && kind == SCE).then_some((SCE, 1)),
            last_channel.then_some((LFE, 0)),
            (m == 2 && kind == CPE).then_some((CPE, 1)),
            last_channel.then_some((SCE, 1)),
            (m == 2 && config == 4 && kind == SCE).then_some((SCE, 1)),
            if m == usize::from(config != 2) && kind == CPE {
                Some((CPE, 0))
            } else {
                (m == 1 && config == 2 && kind == SCE).then_some((SCE, 1))
            },
            (m == 0 && kind == SCE).then_some((SCE, 0)),
        ];
        let step = (rank..steps.len()).find(|&step| steps[step].is_some())?;
        let target = steps[step]?;
        if (step == 4 || step == 6) && (kind, id) != target {
            let name = if kind == SCE { "SCE" } else { "LFE" };
            let to = if step == 4 { "LFE[0]" } else { "SCE[1]" };
            self.say(&format!(
                "This stream seems to incorrectly report its last channel as {name}[{id}], \
                 mapping to {to}"
            ));
        }
        self.mapped += 1;
        let layout: &[(u32, u32)] = match config {
            1 => &[(SCE, 0)],
            2 if self.stereo_from_mono => &[(SCE, 0), (SCE, 1)],
            2 => &[(CPE, 0)],
            3 => &[(SCE, 0), (CPE, 0)],
            4 => &[(SCE, 0), (CPE, 0), (SCE, 1)],
            5 => &[(SCE, 0), (CPE, 0), (CPE, 1)],
            6 => &[(SCE, 0), (CPE, 0), (CPE, 1), (LFE, 0)],
            7 => &[(SCE, 0), (CPE, 0), (CPE, 1), (CPE, 2), (LFE, 0)],
            // shortcut: the layouts of configurations 11 to 14 are not kept, so whatever their
            // steps place counts as there; add them from ffmpeg's `aac_channel_layout_map` when
            // such a film turns up
            _ => return Some(target),
        };
        layout.contains(&target).then_some(target)
    }

    /// `decode_ics_info`.
    fn ics_info(&mut self) -> Parse<IcsInfo> {
        if self.bits.bit() {
            self.say("Reserved bit set.");
        }
        let mut info = IcsInfo {
            sequence: self.bits.bits(2),
            groups: 1,
            group_len: [1, 0, 0, 0, 0, 0, 0, 0],
            sampling_index: self.sampling_index,
            ..IcsInfo::default()
        };
        self.bits.skip(1);
        if info.short() {
            info.max_sfb = self.bits.bits(4) as usize;
            for _ in 0..7 {
                if self.bits.bit() {
                    info.group_len[info.groups - 1] += 1;
                } else {
                    info.groups += 1;
                    info.group_len[info.groups - 1] = 1;
                }
            }
        } else {
            info.max_sfb = self.bits.bits(6) as usize;
            info.predictor = self.bits.bit();
            if info.predictor {
                match self.object_type {
                    AOT_AAC_MAIN => self.prediction(info.max_sfb)?,
                    AOT_AAC_LC => return invalid("Prediction is not allowed in AAC-LC."),
                    _ => {
                        if self.bits.bit() {
                            self.ltp(info.max_sfb);
                        }
                    }
                }
            }
        }
        if info.max_sfb > info.num_swb() {
            return invalid(format!(
                "Number of scalefactor bands in group ({}) exceeds limit ({}).",
                info.max_sfb,
                info.num_swb()
            ));
        }
        Ok(info)
    }

    fn prediction(&mut self, max_sfb: usize) -> Parse<()> {
        if self.bits.bit() {
            let group = self.bits.bits(5);
            if group == 0 || group > 30 {
                return invalid("Invalid Predictor Reset Group.");
            }
        }
        self.bits
            .skip(max_sfb.min(PRED_SFB_MAX[self.sampling_index]));
        Ok(())
    }

    fn ltp(&mut self, max_sfb: usize) {
        self.bits.skip(14 + max_sfb.min(40));
    }

    /// `decode_ics`: one channel's stream, its ics_info from `common` where the channel pair
    /// shares one.
    fn ics(&mut self, common: Option<IcsInfo>) -> Parse<IcsInfo> {
        let global_gain = self.bits.bits(8) as i32;
        let info = match common {
            Some(info) => info,
            None => self.ics_info()?,
        };
        self.band_types(&info)?;
        self.scalefactors(&info, global_gain)?;
        if self.bits.bit() {
            if info.short() {
                return invalid("Pulse tool not allowed in eight short sequence.");
            }
            if !self.pulses(&info) {
                return invalid("Pulse data corrupt or invalid.");
            }
        }
        if self.bits.bit() {
            self.tns(&info)?;
        }
        if self.bits.bit() {
            self.gain_control(&info);
            self.say(&missing_feature("Gain control"));
        }
        self.spectral_data(&info)?;
        Ok(info)
    }

    /// `decode_band_types`: section data.
    fn band_types(&mut self, info: &IcsInfo) -> Parse<()> {
        let width = if info.short() { 3 } else { 5 };
        let escape = (1 << width) - 1;
        let mut index = 0;
        for _ in 0..info.groups {
            let mut k = 0;
            while k < info.max_sfb {
                let mut end = k;
                let book = self.bits.bits(4) as u8;
                if book == 12 {
                    return invalid("invalid band type");
                }
                loop {
                    let increment = self.bits.bits(width);
                    end += increment as usize;
                    if self.bits.left() < 0 {
                        return invalid(format!("decode_band_types: {OVERREAD}"));
                    }
                    if end > info.max_sfb {
                        return invalid(format!(
                            "Number of bands ({end}) exceeds limit ({}).",
                            info.max_sfb
                        ));
                    }
                    if increment != escape {
                        break;
                    }
                }
                self.bands[index..index + end - k].fill(book);
                index += end - k;
                k = end;
            }
        }
        Ok(())
    }

    /// `decode_scalefactors`.
    fn scalefactors(&mut self, info: &IcsInfo, global_gain: i32) -> Parse<()> {
        let book = &books().scalefactor;
        let mut offset = [global_gain, global_gain - 90, 0];
        let mut first_noise = true;
        for index in 0..info.groups * info.max_sfb {
            match self.bands[index] {
                0 => {}
                14 | 15 => {
                    offset[2] += i32::from(book.read(&mut self.bits)) - 60;
                    let clipped = offset[2].clamp(-155, 100);
                    if clipped != offset[2] {
                        self.say(&request_sample(&format!(
                            "If you heard an audible artifact, there may be a bug in the \
                             decoder. Clipped intensity stereo position ({} -> {clipped})",
                            offset[2]
                        )));
                    }
                }
                NOISE_BT => {
                    if first_noise {
                        first_noise = false;
                        offset[1] += self.bits.bits(9) as i32 - 256;
                    } else {
                        offset[1] += i32::from(book.read(&mut self.bits)) - 60;
                    }
                    let clipped = offset[1].clamp(-100, 155);
                    if clipped != offset[1] {
                        self.say(&request_sample(&format!(
                            "If you heard an audible artifact, there may be a bug in the \
                             decoder. Clipped noise gain ({} -> {clipped})",
                            offset[1]
                        )));
                    }
                }
                _ => {
                    offset[0] += i32::from(book.read(&mut self.bits)) - 60;
                    if offset[0] as u32 > 255 {
                        return invalid(format!("Scalefactor ({}) out of range.", offset[0]));
                    }
                }
            }
        }
        Ok(())
    }

    /// `decode_pulses`: whether every pulse lies inside the spectrum.
    fn pulses(&mut self, info: &IcsInfo) -> bool {
        let offsets = info.offsets();
        let end = usize::from(offsets[info.num_swb()]);
        let count = self.bits.bits(2) + 1;
        let band = self.bits.bits(6) as usize;
        if band >= info.num_swb() {
            return false;
        }
        let mut position = usize::from(offsets[band]);
        for _ in 0..count {
            position += self.bits.bits(5) as usize;
            if position >= end {
                return false;
            }
            self.bits.skip(4);
        }
        true
    }

    /// `decode_tns`.
    fn tns(&mut self, info: &IcsInfo) -> Parse<()> {
        let short = u32::from(info.short());
        let max_order = match (info.short(), self.object_type) {
            (true, _) => 7,
            (false, AOT_AAC_MAIN) => 20,
            _ => 12,
        };
        let windows = if info.short() { 8 } else { 1 };
        for _ in 0..windows {
            let filters = self.bits.bits(2 - short);
            if filters == 0 {
                continue;
            }
            let resolution = self.bits.bits(1);
            for _ in 0..filters {
                self.bits.skip(6 - 2 * short as usize);
                let order = self.bits.bits(5 - 2 * short);
                if order > max_order {
                    return invalid(format!(
                        "TNS filter order {order} is greater than maximum {max_order}."
                    ));
                }
                if order > 0 {
                    self.bits.skip(1);
                    let compress = self.bits.bits(1);
                    let length = resolution + 3 - compress;
                    self.bits.skip((order * length) as usize);
                }
            }
        }
        Ok(())
    }

    /// `decode_gain_control`, read past.
    fn gain_control(&mut self, info: &IcsInfo) {
        // windows, whether the first window's location is 4 bits, location bits otherwise
        let (windows, first_short, location) = match info.sequence {
            0 => (1, false, 5),
            1 => (2, true, 2),
            2 => (8, false, 2),
            _ => (2, true, 5),
        };
        let bands = self.bits.bits(2);
        for _ in 0..bands {
            for window in 0..windows {
                let adjustments = self.bits.bits(3);
                let width = if window == 0 && first_short {
                    4
                } else {
                    location
                };
                self.bits.skip((adjustments * (4 + width)) as usize);
            }
        }
    }

    /// `decode_spectrum_and_dequant` without the dequantising: every codeword, sign bit and
    /// escape sequence of the bands that carry spectral data.
    fn spectral_data(&mut self, info: &IcsInfo) -> Parse<()> {
        let offsets = info.offsets();
        let books = &books().spectral;
        let mut index = 0;
        for group in 0..info.groups {
            for band in 0..info.max_sfb {
                let book = self.bands[index];
                index += 1;
                if book == 0 || book >= NOISE_BT {
                    continue;
                }
                let dimension = if book <= 4 { 4 } else { 2 };
                let codewords = usize::from(offsets[band + 1] - offsets[band]) / dimension
                    * usize::from(info.group_len[group]);
                let huffman = &books[usize::from(book) - 1];
                for _ in 0..codewords {
                    let value = huffman.read(&mut self.bits);
                    self.bits.skip(usize::from(value & 15));
                    for _ in 0..value >> 4 {
                        let ones = ((self.bits.peek() >> 32) as u32).leading_ones() as usize;
                        if ones > 8 {
                            return invalid("error in spectral data, ESC overflow");
                        }
                        self.bits.skip(ones + 1 + ones + 4);
                    }
                }
            }
        }
        Ok(())
    }

    /// `decode_cpe`.
    fn cpe(&mut self) -> Parse<()> {
        let common = self.common_window()?;
        self.ics(common)?;
        self.ics(common)?;
        Ok(())
    }

    /// The head of `decode_cpe`: the ics_info both channels share, if they share one.
    fn common_window(&mut self) -> Parse<Option<IcsInfo>> {
        if !self.bits.bit() {
            return Ok(None);
        }
        let info = self.ics_info()?;
        if info.predictor && self.object_type != AOT_AAC_MAIN && self.bits.bit() {
            self.ltp(info.max_sfb);
        }
        match self.bits.bits(2) {
            3 => return invalid("ms_present = 3 is reserved."),
            1 => self.bits.skip(info.groups * info.max_sfb),
            _ => {}
        }
        Ok(Some(info))
    }

    /// `decode_cce`: whether the coupling comes after the filterbank.
    fn cce(&mut self) -> Parse<bool> {
        let mut point = 2 * self.bits.bits(1);
        let coupled = self.bits.bits(3);
        let mut gains = 0;
        for _ in 0..=coupled {
            gains += 1;
            let pair = self.bits.bit();
            self.bits.skip(4);
            if pair && self.bits.bits(2) == 3 {
                gains += 1;
            }
        }
        point += u32::from(self.bits.bit() || point >> 1 == 1);
        self.bits.skip(3);
        let info = self.ics(None)?;
        let book = &books().scalefactor;
        for _ in 1..gains {
            let common = point == 3 || self.bits.bit();
            if common {
                book.read(&mut self.bits);
            }
            if point != 3 && !common {
                for index in 0..info.groups * info.max_sfb {
                    if self.bands[index] != 0 {
                        book.read(&mut self.bits);
                    }
                }
            }
        }
        Ok(point == 3)
    }

    /// `skip_data_stream_element`.
    fn data_stream(&mut self) -> Parse<()> {
        let align = self.bits.bit();
        let mut count = self.bits.bits(8);
        if count == 255 {
            count += self.bits.bits(8);
        }
        if align {
            self.bits.skip(self.bits.position().wrapping_neg() & 7);
        }
        if self.bits.left() < 8 * count as isize {
            return invalid(format!("skip_data_stream_element: {OVERREAD}"));
        }
        self.bits.skip(8 * count as usize);
        Ok(())
    }

    /// `decode_pce`: the channel elements a program config element lists.
    fn pce(&mut self, alignment: usize) -> Parse<Vec<(u32, u32)>> {
        self.bits.skip(2);
        if self.bits.bits(4) as usize != self.sampling_index {
            self.say(
                "Sample rate index in program config element does not match the sample rate \
                 index configured by the container.",
            );
        }
        let bits = &mut self.bits;
        let front = bits.bits(4);
        let side = bits.bits(4);
        let back = bits.bits(4);
        let lfe = bits.bits(2);
        let assoc = bits.bits(3);
        let cc = bits.bits(4);
        for width in [4, 4, 3] {
            if bits.bit() {
                bits.skip(width);
            }
        }
        let needed = 5 * (front + side + back + cc) + 4 * (lfe + assoc + cc);
        if bits.left() < needed as isize {
            return Err(Failed {
                text: Some(format!("decode_pce: {OVERREAD}")),
                why: "Operation not permitted",
            });
        }
        let mut tags = Vec::new();
        for _ in 0..front + side + back {
            let kind = u32::from(bits.bit());
            tags.push((kind, bits.bits(4)));
        }
        for _ in 0..lfe {
            tags.push((LFE, bits.bits(4)));
        }
        bits.skip(4 * assoc as usize);
        for _ in 0..cc {
            bits.skip(1);
            tags.push((CCE, bits.bits(4)));
        }
        bits.skip(alignment.wrapping_sub(bits.position()) & 7);
        let comment = 8 * bits.bits(8) as isize;
        if bits.left() < comment {
            return invalid(format!("decode_pce: {OVERREAD}"));
        }
        bits.skip(comment as usize);
        Ok(tags)
    }

    /// `decode_extension_payload` of `count` bytes behind the channel element `last`; how many
    /// bytes ffmpeg counts it as.
    fn extension_payload(&mut self, count: isize, last: Option<(u32, (u32, u32))>) -> usize {
        let rest = (8 * count - 4) as usize;
        let kind = self.bits.bits(4);
        match (kind, last) {
            (13 | 14, None) => {
                self.say("SBR was found before the first channel element.");
            }
            (13 | 14, Some((of, element))) => {
                if self.sbr == Some(false) {
                    self.say("SBR signaled to be not-present but was found in the bitstream.");
                } else if self.sbr.is_none() && !self.first {
                    self.say(
                        "Implicit SBR was found with a first occurrence after the first frame.",
                    );
                }
                self.sbr_found = true;
                self.step(Step::Payload(Payload::new(
                    &self.bits,
                    count as usize,
                    kind == 14,
                    (of, element),
                    2 * SAMPLE_RATES[self.sampling_index],
                    self.ps,
                )));
                self.bits.skip(rest);
            }
            (11, _) => return self.dynamic_range(),
            _ => self.bits.skip(rest),
        }
        count as usize
    }

    /// `decode_dynamic_range`: how many bytes ffmpeg counts the read bits as.
    fn dynamic_range(&mut self) -> usize {
        let bits = &mut self.bits;
        let mut bytes = 1;
        let mut bands = 1;
        if bits.bit() {
            bits.skip(8);
            bytes += 1;
        }
        if bits.bit() {
            let mut excluded = 0;
            loop {
                bits.skip(7);
                excluded += 7;
                if excluded >= 64 - 7 || !bits.bit() {
                    break;
                }
            }
            bytes += excluded / 7;
        }
        if bits.bit() {
            let increment = bits.bits(4) as usize;
            bits.skip(4);
            bytes += 1;
            bands += increment;
            bits.skip(8 * bands);
            bytes += bands;
        }
        if bits.bit() {
            bits.skip(8);
            bytes += 1;
        }
        bits.skip(8 * bands);
        bytes + bands
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    const DATA: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data");
    /// AudioSpecificConfigs of AAC-LC at 48 kHz.
    const MONO: [u8; 2] = [0x11, 0x88];
    const STEREO: [u8; 2] = [0x11, 0x90];
    const SURROUND: [u8; 2] = [0x11, 0xB0];
    const SUBMIT: &str = "[aist#0:1/aac] Error submitting packet to decoder: Invalid data found when processing input";

    /// Writes a frame bit by bit, most significant bit first.
    #[derive(Default)]
    pub struct Writer {
        bits: Vec<bool>,
    }

    impl Writer {
        pub fn put(&mut self, value: u32, count: u32) -> &mut Self {
            self.bits
                .extend((0..count).rev().map(|bit| value >> bit & 1 == 1));
            self
        }

        pub fn code(&mut self, (code, length): (u32, u8)) -> &mut Self {
            self.put(code, u32::from(length))
        }

        /// A channel stream with one long window and no bands: global gain, ics_info, and no
        /// pulse, TNS or gain control.
        fn silent_ics(&mut self) -> &mut Self {
            self.put(100, 8).put(0, 4).put(0, 6).put(0, 1).put(0, 3)
        }

        /// Global gain and a long window's ics_info with `max_sfb` bands.
        fn long_ics(&mut self, gain: u32, max_sfb: u32) -> &mut Self {
            self.put(gain, 8).put(0, 4).put(max_sfb, 6).put(0, 1)
        }

        pub fn bytes(&self) -> Vec<u8> {
            self.bits
                .chunks(8)
                .map(|byte| {
                    byte.iter()
                        .enumerate()
                        .fold(0, |n, (at, &bit)| n | u8::from(bit) << (7 - at))
                })
                .collect()
        }
    }

    fn said(config: &[u8], frame: &[u8]) -> Vec<String> {
        let aac = Aac::new(1, config, true).unwrap();
        let mut found = Vec::new();
        aac.check(3, frame, &mut found);
        found
    }

    fn failed(config: &[u8], frame: &Writer, text: &str) {
        assert_eq!(
            said(config, &frame.bytes()),
            [format!("{NAME}{text}"), SUBMIT.into()]
        );
    }

    #[test]
    fn every_codebook_reads_back_each_of_its_codes() {
        let books = books();
        let sbr: Vec<_> = tables::SBR_AND_PS
            .iter()
            .map(|codes| (*codes, Huffman::new(codes, |symbol| symbol as u16)))
            .collect();
        let all = std::iter::once((&SCALEFACTOR[..], &books.scalefactor))
            .chain(SPECTRAL.iter().copied().zip(&books.spectral))
            .chain(sbr.iter().map(|(codes, huffman)| (*codes, huffman)));
        for (codes, huffman) in all {
            // the codebooks are complete: every prefix starts a code
            assert!(huffman.table.iter().all(|entry| entry.length > 0));
            for &code in codes {
                let mut writer = Writer::default();
                writer.put(0b101, 3).code(code).put(0b1100_1010, 8);
                let bytes = writer.bytes();
                let mut bits = Bits::new(&bytes, bytes.len() * 8);
                bits.skip(3);
                huffman.read(&mut bits);
                assert_eq!(bits.position(), 3 + usize::from(code.1), "{code:?}");
            }
        }
        let mut writer = Writer::default();
        writer.code(SCALEFACTOR[97]);
        let bytes = writer.bytes();
        assert_eq!(books.scalefactor.read(&mut Bits::new(&bytes, 32)), 97);
    }

    #[test]
    fn the_audio_specific_config_is_read_as_ffmpeg_reads_it() {
        let config = |bytes: &[u8]| {
            Config::parse(bytes).map(|c| (c.object_type, c.sampling_index, c.chan_config, c.sbr))
        };
        assert_eq!(config(&STEREO), Some((2, 3, 2, None)));
        // ffmpeg's encoder signals the absence of SBR in a sync extension
        assert_eq!(
            config(&[0x11, 0x90, 0x56, 0xE5, 0x00]),
            Some((2, 3, 2, Some(false)))
        );
        // HE-AAC: SBR at 48 kHz on an LC core at 24 kHz
        assert_eq!(
            config(&[0x2B, 0x11, 0x88, 0x00]),
            Some((2, 6, 2, Some(true)))
        );
        // the same with Parametric Stereo for its mono core, signalled or left open
        let ps = |bytes: &[u8]| Config::parse(bytes).unwrap().ps;
        assert!(ps(&[0xEB, 0x09, 0x88, 0x00]));
        assert!(ps(&[0x2B, 0x09, 0x88, 0x00]));
        assert!(ps(&[0x13, 0x08, 0x56, 0xE5, 0x9D, 0x48, 0x80]));
        assert!(!ps(&[0x13, 0x08, 0x56, 0xE5, 0x9D, 0x48, 0x00]));
        assert!(!ps(&[0x2B, 0x11, 0x88, 0x00]), "a stereo core has none");
        // 960 samples per frame are not checked
        assert_eq!(config(&[0x11, 0x94]), None);
    }

    #[test]
    fn a_silent_frame_says_nothing() {
        let mut frame = Writer::default();
        frame.put(SCE, 3).put(0, 4).silent_ics().put(END, 3);
        assert!(said(&MONO, &frame.bytes()).is_empty());
        // a mono configuration may carry a channel pair, as ffmpeg allows
        let mut pair = Writer::default();
        pair.put(CPE, 3)
            .put(0, 4)
            .put(0, 1)
            .silent_ics()
            .silent_ics()
            .put(END, 3);
        assert!(said(&MONO, &pair.bytes()).is_empty());
    }

    #[test]
    fn a_quick_check_stops_at_the_ics_info_of_the_first_channel_element() {
        let quick = |frame: &Writer| {
            let aac = Aac::new(1, &MONO, false).unwrap();
            let mut found = Vec::new();
            aac.check(3, &frame.bytes(), &mut found);
            found
        };
        let mut band = Writer::default();
        band.put(SCE, 3).put(0, 4).long_ics(100, 1).put(12, 4);
        assert_eq!(quick(&band), Vec::<String>::new());

        // 48 kHz has 49 scalefactor bands in a long window
        let mut bands = Writer::default();
        bands.put(SCE, 3).put(0, 4).long_ics(100, 50);
        assert_eq!(
            quick(&bands),
            [
                format!("{NAME}Number of scalefactor bands in group (50) exceeds limit (49)."),
                SUBMIT.to_string()
            ]
        );
    }

    #[test]
    fn a_reserved_band_type_is_named() {
        let mut frame = Writer::default();
        frame.put(SCE, 3).put(0, 4).long_ics(100, 1).put(12, 4);
        failed(&MONO, &frame, "invalid band type");
    }

    #[test]
    fn a_scalefactor_past_255_is_out_of_range() {
        let mut frame = Writer::default();
        frame
            .put(SCE, 3)
            .put(0, 4)
            .long_ics(255, 1)
            .put(1, 4)
            .put(1, 5);
        frame.code(SCALEFACTOR[61]);
        failed(&MONO, &frame, "Scalefactor (256) out of range.");
    }

    #[test]
    fn an_escape_of_more_than_eight_ones_overflows() {
        let mut frame = Writer::default();
        frame
            .put(SCE, 3)
            .put(0, 4)
            .long_ics(100, 1)
            .put(11, 4)
            .put(1, 5);
        frame.code(SCALEFACTOR[60]).put(0, 3);
        // (16, 0): one sign bit, then the escape of the 16
        frame.code(SPECTRAL[10][16 * 17]).put(0, 1).put(0x3FF, 10);
        failed(&MONO, &frame, "error in spectral data, ESC overflow");
    }

    #[test]
    fn pulses_need_a_long_window_inside_the_spectrum() {
        let mut short = Writer::default();
        short
            .put(SCE, 3)
            .put(0, 4)
            .put(100, 8)
            .put(0b0100, 4)
            .put(0, 4)
            .put(0, 7)
            .put(1, 1);
        failed(
            &MONO,
            &short,
            "Pulse tool not allowed in eight short sequence.",
        );
        let mut outside = Writer::default();
        outside
            .put(SCE, 3)
            .put(0, 4)
            .long_ics(100, 0)
            .put(1, 1)
            .put(0, 2)
            .put(49, 6);
        failed(&MONO, &outside, "Pulse data corrupt or invalid.");
    }

    #[test]
    fn a_tns_filter_longer_than_lc_allows_is_named() {
        let mut frame = Writer::default();
        frame
            .put(SCE, 3)
            .put(0, 4)
            .long_ics(100, 0)
            .put(0, 1)
            .put(1, 1);
        frame.put(1, 2).put(0, 1).put(20, 6).put(13, 5);
        failed(
            &MONO,
            &frame,
            "TNS filter order 13 is greater than maximum 12.",
        );
    }

    #[test]
    fn channel_elements_are_placed_as_ffmpeg_places_them() {
        let mut two_pairs = Writer::default();
        for id in 0..2 {
            two_pairs
                .put(CPE, 3)
                .put(id, 4)
                .put(0, 1)
                .silent_ics()
                .silent_ics();
        }
        two_pairs.put(END, 3);
        failed(&STEREO, &two_pairs, "channel element 1.1 is not allocated");

        // 5.1 whose last channel comes as a second SCE instead of the LFE
        let mut surround = Writer::default();
        surround.put(SCE, 3).put(0, 4).silent_ics();
        for id in 0..2 {
            surround
                .put(CPE, 3)
                .put(id, 4)
                .put(0, 1)
                .silent_ics()
                .silent_ics();
        }
        surround.put(SCE, 3).put(1, 4).silent_ics().put(END, 3);
        assert_eq!(
            said(&SURROUND, &surround.bytes()),
            [
                "[aac] This stream seems to incorrectly report its last channel as SCE[1], \
                 mapping to LFE[0]"
            ]
        );
    }

    #[test]
    fn bytes_behind_end_are_decoded_as_a_frame_of_their_own() {
        let mut frame = Writer::default();
        frame.put(SCE, 3).put(0, 4).silent_ics().put(END, 3);
        let mut bytes = frame.bytes();
        let clean = bytes.clone();
        bytes.extend([0, 0]);
        assert!(
            said(&MONO, &bytes).is_empty(),
            "zeros behind END are padding"
        );
        let mut bytes = clean;
        bytes.push(0x20);
        assert_eq!(
            said(&MONO, &bytes),
            [
                format!("{NAME}{OVERREAD}"),
                "[aist#0:1/aac] Decoding error: Invalid data found when processing input".into()
            ]
        );
    }

    #[test]
    fn an_adts_header_with_a_reserved_rate_fails_the_frame() {
        let header = [0xFF, 0xF1, 0b0111_0100, 0x80, 0x02, 0x1F, 0xFC];
        assert_eq!(
            said(&[], &header),
            ["[aac] Error decoding AAC frame header.", SUBMIT]
        );
    }

    /// The ADTS frames of the sound in a transport stream, cut out of its PES packets roughly:
    /// enough for a test film, no demuxer.
    fn adts_frames_of(ts: &[u8]) -> Vec<Vec<u8>> {
        let pid = |packet: &[u8]| u16::from(packet[1] & 0x1F) << 8 | u16::from(packet[2]);
        let payload = |packet: &[u8]| -> usize {
            if packet[3] & 0x20 != 0 {
                5 + usize::from(packet[4])
            } else {
                4
            }
        };
        let packets: Vec<&[u8]> = ts.as_chunks::<188>().0.iter().map(|p| &p[..]).collect();
        let section = |want: u16| {
            let packet = packets.iter().find(|p| pid(p) == want).unwrap();
            let at = payload(packet);
            &packet[at + 1 + usize::from(packet[at])..]
        };
        let pat = section(0);
        let pmt_pid = u16::from(pat[10] & 0x1F) << 8 | u16::from(pat[11]);
        let pmt = section(pmt_pid);
        let mut at = 12 + (usize::from(pmt[10] & 0x0F) << 8 | usize::from(pmt[11]));
        let audio = loop {
            let (kind, stream) = (
                pmt[at],
                u16::from(pmt[at + 1] & 0x1F) << 8 | u16::from(pmt[at + 2]),
            );
            if kind == 0x0F {
                break stream;
            }
            at += 5 + (usize::from(pmt[at + 3] & 0x0F) << 8 | usize::from(pmt[at + 4]));
        };
        let mut stream = Vec::new();
        for packet in packets.iter().filter(|p| pid(p) == audio) {
            let mut at = payload(packet);
            if packet[1] & 0x40 != 0 {
                at += 9 + usize::from(packet[at + 8]);
            }
            stream.extend_from_slice(&packet[at..]);
        }
        let mut frames = Vec::new();
        let mut rest = &stream[..];
        while rest.len() >= 7 && rest[0] == 0xFF && rest[1] & 0xF0 == 0xF0 {
            let length = usize::from(rest[3] & 3) << 11
                | usize::from(rest[4]) << 3
                | usize::from(rest[5] >> 5);
            frames.push(rest[..length].to_vec());
            rest = &rest[length..];
        }
        frames
    }

    #[test]
    fn the_adts_frames_of_the_transport_stream_are_clean() {
        let ts = std::fs::read(format!("{DATA}/fifth-of-a-second-with-sound.ts")).unwrap();
        let frames = adts_frames_of(&ts);
        // ffprobe counts 10 packets of mono AAC-LC at 44.1 kHz
        assert_eq!(frames.len(), 10);
        let aac = Aac::new(1, &[], true).unwrap();
        let mut found = Vec::new();
        for (index, frame) in frames.iter().enumerate() {
            aac.check(index, frame, &mut found);
        }
        assert_eq!(found, Vec::<String>::new());
        assert_eq!(aac.frames.load(Ordering::Relaxed), 10);
    }

    /// The sound frames of an MP4 test film.
    fn frames_of(name: &str) -> Vec<Vec<u8>> {
        let path = format!("{DATA}/{name}");
        let movie = crate::mp4::Movie::read(std::path::Path::new(&path))
            .unwrap_or_else(|crate::mp4::Failed(why)| panic!("{why}"));
        let data = std::fs::read(&path).unwrap();
        let track = movie.tracks.iter().find(|track| &track.handler == b"soun");
        movie
            .samples(track.unwrap())
            .unwrap_or_else(|crate::mp4::Failed(why)| panic!("{why}"))
            .map(|sample| data[sample.offset as usize..][..sample.size as usize].to_vec())
            .collect()
    }

    /// The checker of a stream of `frames`, prepared.
    fn prepared(config: &[u8], frames: &[Vec<u8>]) -> Aac {
        let data = frames.concat();
        let mut at = 0;
        let ranges: Vec<_> = frames
            .iter()
            .map(|frame| {
                at += frame.len();
                at - frame.len()..at
            })
            .collect();
        let mut aac = Aac::new(1, config, true).unwrap();
        aac.prepare(&crate::verify::Ranges {
            data: &data,
            ranges: &ranges,
        });
        aac
    }

    /// Whether a stream of `frames` has SBR and what is wrong with it, checked from its last
    /// frame to its first.
    fn stream(config: &[u8], frames: &[Vec<u8>]) -> (Option<bool>, Vec<(usize, String)>) {
        let aac = prepared(config, frames);
        let mut own = Vec::new();
        for (index, frame) in frames.iter().enumerate().rev() {
            aac.check(index, frame, &mut own);
        }
        assert_eq!(own, Vec::<String>::new());
        (aac.config.sbr, aac.finish())
    }

    #[test]
    fn sbr_is_parsed_whether_the_configuration_a_first_frame_or_adts_tells_of_it() {
        // AAC-LC at 24 kHz as an old decoder sees the stream, stereo and mono
        for (name, config, channels) in [
            ("one-second-he-aac.mp4", [0x13, 0x10], 2),
            ("one-second-he-aac-v2.mp4", [0x13, 0x08], 1),
        ] {
            let mut frames = frames_of(name);
            let mut adts = Vec::new();
            for frame in &frames {
                let size = frame.len() + 7;
                let mut header = Writer::default();
                header.put(0xFFF1, 16).put(1, 2).put(6, 4).put(0, 1);
                header.put(channels, 3).put(0, 4).put(size as u32, 13);
                header.put(0x7FF, 11).put(0, 2);
                adts.push([header.bytes(), frame.clone()].concat());
            }
            assert_eq!(stream(&config, &frames), (Some(true), Vec::new()), "{name}");
            assert_eq!(stream(&[], &adts), (Some(true), Vec::new()), "{name}");

            // a broken first frame leaves it to the next to tell
            frames[0].truncate(4);
            assert_eq!(prepared(&config, &frames).config.sbr, Some(true), "{name}");
        }
    }

    #[test]
    fn a_stream_that_loses_its_sbr_is_told_once() {
        let mut frames = frames_of("one-second-he-aac-v2.mp4");
        let mut silent = Writer::default();
        silent.put(SCE, 3).put(0, 4).silent_ics().put(END, 3);
        frames[10] = silent.bytes();
        let said = stream(&[0x13, 0x08], &frames).1;
        assert_eq!(
            said[0],
            (
                10,
                "[aac] No quantized data read for sbr_dequant.".to_string()
            )
        );
        assert_eq!(said.len(), 1, "{said:?}");
    }

    /// Every AAC frame of the film `make bench` fetches.
    /// `cargo test --release -- --ignored the_test_film_sound` runs it.
    #[test]
    #[ignore]
    fn the_test_film_sound_is_clean_frame_by_frame() {
        use crate::mp4::{self, Movie};
        use rayon::prelude::*;
        let path = std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/.tmp/bbb/h264.mp4"));
        let movie = Movie::read(path).unwrap_or_else(|mp4::Failed(why)| panic!("{why}"));
        let (stream, track) = movie
            .tracks
            .iter()
            .enumerate()
            .find(|(_, track)| &track.handler == b"soun")
            .unwrap();
        let entry = &movie.moov[track.sample_entry.clone().unwrap()];
        let (_, config) = mp4::esds(entry, mp4::sound_children(entry)).unwrap();
        let mut codec = Aac::new(stream, config, true).unwrap();
        let file = std::fs::File::open(path).unwrap();
        // SAFETY: the test film is only read
        let data = unsafe { memmap2::Mmap::map(&file) }.unwrap();
        let samples: Vec<std::ops::Range<usize>> = movie
            .samples(track)
            .unwrap_or_else(|mp4::Failed(why)| panic!("{why}"))
            .map(|sample| sample.offset as usize..(sample.offset + u64::from(sample.size)) as usize)
            .collect();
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
        eprintln!("{} frames in {:?}", samples.len(), started.elapsed());
        assert_eq!(said, Vec::<String>::new());
        assert_eq!(codec.frames.load(Ordering::Relaxed), 83_880);
    }
}

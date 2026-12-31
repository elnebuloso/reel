// SPDX-License-Identifier: LGPL-2.1-or-later
//
// Derived from FFmpeg 6.1.1, rewritten in Rust and changed for reel in 2026. From:
//   libavcodec/aacsbr_template.c
//
// Copyright (c) 2008-2009 Robert Swain ( rob opendot cl )
// Copyright (c) 2009-2010 Alex Converse <alex.converse@gmail.com>
// Copyright (c) 2013 MIPS Technologies, Inc., California.

//! Spectral Band Replication, the data that makes AAC HE-AAC: every payload parsed to its last
//! codeword as ffmpeg's decoder reads it, one frame after the other, because envelopes and noise
//! floors are coded as differences to the frame before. Nothing is reconstructed; the frequency
//! bands are, as they say how many codewords there are.

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::sync::OnceLock;

use super::ps::ParametricStereo;
use super::tables::{
    ENV_BAL_FREQ_1_5, ENV_BAL_FREQ_3_0, ENV_BAL_TIME_1_5, ENV_BAL_TIME_3_0, ENV_FREQ_1_5,
    ENV_FREQ_3_0, ENV_TIME_1_5, ENV_TIME_3_0, NOISE_BAL_TIME, NOISE_TIME, SBR_START_OFFSET,
};
use super::{CCE, CPE, Huffman, LFE, NAME, SCE, spent};
use crate::bitstream::Bits;
use crate::verify::request_sample;

/// What is kept of a frame behind a payload: a broken payload reads on into it.
// shortcut: one that reads further finds zeros where the frame had data, which can change the
// number in its complaint; keep more if that ever matters
const TAIL: usize = 64;

/// What a frame leaves for the SBR of its stream, in order.
pub enum Step {
    /// A channel element, by the kind and number it has in the configuration.
    Element((u32, u32)),
    Payload(Payload),
    /// The frame was parsed to its end, so ffmpeg goes on to apply SBR to its elements.
    Decoded,
}

/// One `sbr_extension_data`.
pub struct Payload {
    element: (u32, u32),
    /// The kind of channel element in front of it.
    kind: u32,
    crc: bool,
    /// The sample rate SBR works at.
    rate: u32,
    /// Whether it may carry Parametric Stereo.
    ps: bool,
    /// Its length in bytes, extension type included.
    count: usize,
    data: Box<[u8]>,
    /// Its first bit in `data`, and where the packet ends.
    at: usize,
    end: usize,
}

impl Payload {
    /// The payload of `count` bytes whose extension type `bits` has just read, behind a channel
    /// element of a kind and its place in the configuration.
    pub fn new(
        bits: &Bits,
        count: usize,
        crc: bool,
        (kind, element): (u32, (u32, u32)),
        rate: u32,
        ps: bool,
    ) -> Payload {
        let first = bits.position() / 8;
        let last = (first + count + TAIL).min(bits.data().len());
        Payload {
            element,
            kind,
            crc,
            rate,
            ps,
            count,
            data: bits.data()[first..last].into(),
            at: bits.position() % 8,
            end: bits.end() - 8 * first,
        }
    }
}

/// Parses the payloads of a stream, its frames in order with the index of their sample: every
/// complaint with that index.
pub fn check(frames: impl Iterator<Item = (usize, Vec<Step>)>) -> Vec<(usize, String)> {
    let mut complaints = Vec::new();
    let mut elements = Elements::new();
    for (index, steps) in frames {
        let mut said = Vec::new();
        for step in steps {
            match step {
                Step::Element(id) => element(&mut elements, id).present = true,
                Step::Payload(payload) => {
                    element(&mut elements, payload.element).payload(&payload, &mut said);
                }
                Step::Decoded => {
                    for (&(kind, _), element) in &mut elements {
                        if std::mem::take(&mut element.present) {
                            element.apply(kind.0, &mut said);
                        }
                    }
                }
            }
        }
        complaints.extend(said.into_iter().map(|text| (index, text)));
    }
    complaints
}

/// The channel elements by kind and number, the highest kind first: the order ffmpeg goes through
/// them in.
type Elements = BTreeMap<(Reverse<u32>, u32), Element>;

fn element(elements: &mut Elements, (kind, id): (u32, u32)) -> &mut Element {
    elements
        .entry((Reverse(kind), id))
        .or_insert_with(|| Element::new(kind))
}

/// Logs `text` as the AAC decoder does, one complaint per line.
fn say(said: &mut Vec<String>, text: &str) {
    said.extend(text.lines().map(|line| format!("{NAME}{line}")));
}

/// The codebooks of a quantity along frequency and along time, each value less its offset.
struct Pair([Huffman; 2], i32);

struct Books {
    /// By whether the envelope is a balance, then by whether its steps are 3 dB.
    envelope: [[Pair; 2]; 2],
    /// By whether the noise floor is a balance.
    noise: [Pair; 2],
}

fn books() -> &'static Books {
    static BOOKS: OnceLock<Books> = OnceLock::new();
    let pair = |frequency: &[(u32, u8)], time: &[(u32, u8)]| {
        let book = |codes| Huffman::new(codes, |symbol| symbol as u16);
        // every codebook is symmetric around no difference at all
        Pair([book(frequency), book(time)], time.len() as i32 / 2)
    };
    BOOKS.get_or_init(|| Books {
        envelope: [
            [
                pair(&ENV_FREQ_1_5, &ENV_TIME_1_5),
                pair(&ENV_FREQ_3_0, &ENV_TIME_3_0),
            ],
            [
                pair(&ENV_BAL_FREQ_1_5, &ENV_BAL_TIME_1_5),
                pair(&ENV_BAL_FREQ_3_0, &ENV_BAL_TIME_3_0),
            ],
        ],
        noise: [
            pair(&ENV_FREQ_3_0, &NOISE_TIME),
            pair(&ENV_BAL_FREQ_3_0, &NOISE_BAL_TIME),
        ],
    })
}

/// The SBR of one channel element, kept from frame to frame.
struct Element {
    /// The kind of element the last data was read for.
    kind: u32,
    rate: Option<u32>,
    /// Whether the frame at hand has the element.
    present: bool,
    /// The spectrum the last header set and the bands that make it up; `None` until a header
    /// came, and again after a violation.
    active: Option<(Spectrum, Bands)>,
    /// Whether data came since the last header or the last frame.
    ready: bool,
    coarse: bool,
    coupled: bool,
    channels: [Channel; 2],
    ps: ParametricStereo,
}

impl Element {
    fn new(kind: u32) -> Element {
        Element {
            kind,
            rate: None,
            present: false,
            active: None,
            ready: false,
            coarse: false,
            coupled: false,
            channels: Default::default(),
            ps: ParametricStereo::default(),
        }
    }

    /// `sbr_extension_data`.
    fn payload(&mut self, payload: &Payload, said: &mut Vec<String>) {
        let mut bits = Bits::new(&payload.data, payload.end);
        bits.seek(payload.at);
        let rate = *self.rate.get_or_insert(payload.rate);
        if payload.crc {
            // shortcut: the checksum is read past, as ffmpeg does; checking it finds damage
            // the syntax does not show
            bits.skip(10);
        }
        if bits.bit() {
            self.header(&mut bits, rate, said);
        }
        if let Some((_, bands)) = self.active {
            self.kind = payload.kind;
            self.ready = true;
            if let Err(why) = self.data(&mut bits, payload, bands, said) {
                say(said, &why);
                self.active = None;
            }
        }
        // the four bits of the extension type stand in front of `at`
        let read = (spent(&bits) - payload.at + 4).div_ceil(8);
        if read > payload.count {
            say(
                said,
                &format!(
                    "Expected to read {} SBR bytes actually read {read}.",
                    payload.count
                ),
            );
            self.active = None;
        }
    }

    /// `sbr_header`.
    fn header(&mut self, bits: &mut Bits, rate: u32, said: &mut Vec<String>) {
        self.ready = false;
        self.coarse = bits.bit();
        let mut spectrum = Spectrum {
            start: bits.bits(4) as usize,
            stop: bits.bits(4) as usize,
            crossover: bits.bits(3) as usize,
            scale: 2,
            alter: true,
            noise: 2,
        };
        bits.skip(2);
        let (first, second) = (bits.bit(), bits.bit());
        if first {
            spectrum.scale = bits.bits(2);
            spectrum.alter = bits.bit();
            spectrum.noise = bits.bits(2);
        }
        if second {
            // limiter, interpolation and smoothing
            bits.skip(6);
        }
        if self.active.is_some_and(|(before, _)| before == spectrum) {
            return;
        }
        self.active = match spectrum.bands(rate) {
            Ok(bands) => Some((spectrum, bands)),
            Err(why) => {
                say(said, &why);
                say(
                    said,
                    "SBR reset failed. Switching SBR to pure upsampling mode.",
                );
                None
            }
        };
    }

    /// `sbr_data`.
    fn data(
        &mut self,
        bits: &mut Bits,
        payload: &Payload,
        bands: Bands,
        said: &mut Vec<String>,
    ) -> Result<(), String> {
        let [left, right] = &mut self.channels;
        match payload.kind {
            SCE | CCE => {
                if bits.bit() {
                    bits.skip(4);
                }
                left.grid(bits, self.coarse)?;
                left.directions(bits);
                bits.skip(2 * bands.noise);
                left.envelopes(bits, &bands, false)?;
                left.noise(bits, &bands, false)?;
                harmonics(bits, &bands);
            }
            CPE => {
                if bits.bit() {
                    bits.skip(8);
                }
                self.coupled = bits.bit();
                left.grid(bits, self.coarse)?;
                if self.coupled {
                    right.take_grid(left);
                } else {
                    right.grid(bits, self.coarse)?;
                }
                left.directions(bits);
                right.directions(bits);
                // the inverse filtering of each noise band, shared between coupled channels
                bits.skip(2 * bands.noise * if self.coupled { 1 } else { 2 });
                left.envelopes(bits, &bands, false)?;
                if self.coupled {
                    left.noise(bits, &bands, false)?;
                    right.envelopes(bits, &bands, true)?;
                } else {
                    right.envelopes(bits, &bands, false)?;
                    left.noise(bits, &bands, false)?;
                }
                right.noise(bits, &bands, self.coupled)?;
                harmonics(bits, &bands);
                harmonics(bits, &bands);
            }
            kind => {
                return Err(format!(
                    "Invalid bitstream - cannot apply SBR to element type {kind}"
                ));
            }
        }
        if bits.bit() {
            self.extended(bits, payload.ps, said);
        }
        Ok(())
    }

    /// The extended data at the end of `sbr_data`, Parametric Stereo above all.
    fn extended(&mut self, bits: &mut Bits, ps: bool, said: &mut Vec<String>) {
        let mut size = bits.bits(4) as usize;
        if size == 15 {
            size += bits.bits(8) as usize;
        }
        let mut left = 8 * size;
        while left > 7 {
            left -= 2;
            match bits.bits(2) {
                2 if ps => {
                    let (used, read) = self.ps.read(bits, left);
                    left -= used;
                    if let Err(why) = read {
                        say(said, &why);
                    }
                    continue;
                }
                2 => say(
                    said,
                    "Parametric Stereo signaled to be not-present but was found in the bitstream.",
                ),
                // shortcut: enhanced SBR is legal, and decoders that do not know it pass it by;
                // reel does the same, unlike ffmpeg, which asks for a sample. Parse it when a
                // film with it turns up
                3 => {}
                // some encoders pad with zeros
                0 if left <= 16 && bits.peek() >> (64 - left) == 0 => {}
                _ => say(said, &request_sample("Reserved SBR extensions")),
            }
            bits.skip(left);
            left = 0;
        }
        bits.skip(left);
    }

    /// `ff_sbr_apply` as far as it has something to say: the frame was parsed, and its element of
    /// this `kind` gets its high band.
    fn apply(&mut self, kind: u32, said: &mut Vec<String>) {
        if kind != self.kind {
            if kind != LFE {
                say(
                    said,
                    &format!("element type mismatch {kind} != {}", self.kind),
                );
            }
            self.active = None;
        }
        if self.active.is_some() && !self.ready {
            say(said, "No quantized data read for sbr_dequant.");
            self.active = None;
        }
        let Some((_, bands)) = self.active else {
            return;
        };
        self.ready = false;
        let coupled = kind == CPE && self.coupled;
        let channels = if kind == CPE && !coupled { 2 } else { 1 };
        for channel in &self.channels[..channels] {
            for _ in 0..channel.overflows(&bands, coupled) {
                // logged by no decoder in particular
                said.push("envelope scalefactor overflow in dequant".to_string());
            }
        }
    }
}

/// `sbr_sinusoidal_coding`: whether there are sinusoids, then one bit for each band.
fn harmonics(bits: &mut Bits, bands: &Bands) {
    if bits.bit() {
        bits.skip(bands.count[1]);
    }
}

/// The most bands an envelope can have.
const MAX_BANDS: usize = 48;

/// One channel's time grid and quantised values. Index zero is what the frame before ended with.
#[derive(Clone)]
struct Channel {
    envelopes: usize,
    /// Whether each envelope has the high frequency resolution.
    fine: [bool; 6],
    /// Whether the envelopes are in steps of 3 dB instead of 1.5.
    coarse: bool,
    noises: usize,
    /// Whether each envelope and each noise floor is coded along time.
    envelope_time: [bool; 5],
    noise_time: [bool; 2],
    envelope: [[u8; MAX_BANDS]; 6],
    noise: [[u8; 5]; 3],
}

impl Default for Channel {
    fn default() -> Channel {
        Channel {
            envelopes: 0,
            fine: [false; 6],
            coarse: false,
            noises: 0,
            envelope_time: [false; 5],
            noise_time: [false; 2],
            envelope: [[0; MAX_BANDS]; 6],
            noise: [[0; 5]; 3],
        }
    }
}

impl Channel {
    /// `sbr_grid`: where the envelopes begin and end, of 16 time slots.
    fn grid(&mut self, bits: &mut Bits, coarse: bool) -> Result<(), String> {
        const TOO_MANY: &str = "Invalid bitstream, too many SBR envelopes in";
        self.fine[0] = self.fine[self.envelopes];
        self.coarse = coarse;
        let class = bits.bits(2);
        // whether the first and the last border may move
        let (moves_first, moves_last) = (class & 2 != 0, class & 1 != 0);
        if class == 0 {
            let envelopes = 1 << bits.bits(2);
            if envelopes > 4 {
                return Err(format!("{TOO_MANY} FIXFIX type SBR frame: {envelopes}"));
            }
            self.envelopes = envelopes;
            self.coarse &= envelopes > 1;
            // evenly spread, all in one resolution
            self.fine[1..=envelopes].fill(bits.bit());
        } else {
            let first = if moves_first { bits.bits(2) as i32 } else { 0 };
            let last = 16 + if moves_last { bits.bits(2) as i32 } else { 0 };
            let leading = if moves_first {
                bits.bits(2) as usize
            } else {
                0
            };
            let trailing = if moves_last { bits.bits(2) as usize } else { 0 };
            let envelopes = leading + trailing + 1;
            if envelopes > 5 {
                return Err(format!("{TOO_MANY} VARVAR type SBR frame: {envelopes}"));
            }
            self.envelopes = envelopes;
            let mut borders = [0; 6];
            borders[0] = first;
            borders[envelopes] = last;
            for at in 1..=leading {
                borders[at] = borders[at - 1] + 2 * bits.bits(2) as i32 + 2;
            }
            for at in (envelopes - trailing..envelopes).rev() {
                borders[at] = borders[at + 1] - 2 * bits.bits(2) as i32 - 2;
            }
            let pointer = bits.bits([0, 1, 2, 2, 3, 3][envelopes]) as usize;
            if moves_first {
                for fine in &mut self.fine[1..=envelopes] {
                    *fine = bits.bit();
                }
            } else {
                for fine in self.fine[1..=envelopes].iter_mut().rev() {
                    *fine = bits.bit();
                }
            }
            if pointer > envelopes + 1 {
                return Err(format!(
                    "Invalid bitstream, bs_pointer points to a middle noise border outside the \
                     time borders table: {pointer}"
                ));
            }
            if !borders[..=envelopes].is_sorted_by(|a, b| a < b) {
                return Err("Not strictly monotone time borders".to_string());
            }
        }
        self.noises = if self.envelopes > 1 { 2 } else { 1 };
        Ok(())
    }

    /// The grid of the other channel, which a coupled one shares.
    fn take_grid(&mut self, other: &Channel) {
        self.fine[0] = self.fine[self.envelopes];
        self.fine[1..].copy_from_slice(&other.fine[1..]);
        self.envelopes = other.envelopes;
        self.coarse = other.coarse;
        self.noises = other.noises;
    }

    /// `sbr_dtdf`: whether each envelope and noise floor is coded along time.
    fn directions(&mut self, bits: &mut Bits) {
        for time in &mut self.envelope_time[..self.envelopes] {
            *time = bits.bit();
        }
        for time in &mut self.noise_time[..self.noises] {
            *time = bits.bit();
        }
    }

    /// `sbr_envelope`, a balance between the channels for the second of a coupled pair.
    fn envelopes(&mut self, bits: &mut Bits, bands: &Bands, balance: bool) -> Result<(), String> {
        let Pair(books, offset) = &books().envelope[usize::from(balance)][usize::from(self.coarse)];
        let step = if balance { 2 } else { 1 };
        let width = 7 - u32::from(balance) - u32::from(self.coarse);
        let odd = bands.count[1] & 1;
        for at in 1..=self.envelopes {
            let (before, fine) = (self.fine[at - 1], self.fine[at]);
            let time = self.envelope_time[at - 1];
            let book = &books[usize::from(time)];
            for band in 0..bands.count[usize::from(fine)] {
                let base = if time {
                    // the band of the envelope before that starts where this one does, or has
                    // it inside
                    let band = match (before, fine) {
                        (false, true) => (band + odd) / 2,
                        (true, false) if band > 0 => 2 * band - odd,
                        _ => band,
                    };
                    self.envelope[at - 1][band]
                } else if band == 0 {
                    self.envelope[at][0] = (step * bits.bits(width) as i32) as u8;
                    continue;
                } else {
                    self.envelope[at][band - 1]
                };
                let value = i32::from(base) + step * (i32::from(book.read(bits)) - offset);
                // ffmpeg keeps and names the value as a byte
                let value = value as u8;
                self.envelope[at][band] = value;
                if value > 127 {
                    return Err(format!("env_facs_q {value} is invalid"));
                }
            }
        }
        self.envelope[0] = self.envelope[self.envelopes];
        Ok(())
    }

    /// `sbr_noise`, likewise.
    fn noise(&mut self, bits: &mut Bits, bands: &Bands, balance: bool) -> Result<(), String> {
        let Pair(books, offset) = &books().noise[usize::from(balance)];
        let step = if balance { 2 } else { 1 };
        for at in 1..=self.noises {
            let time = self.noise_time[at - 1];
            let book = &books[usize::from(time)];
            for band in 0..bands.noise {
                let base = if time {
                    self.noise[at - 1][band]
                } else if band == 0 {
                    self.noise[at][0] = (step * bits.bits(5) as i32) as u8;
                    continue;
                } else {
                    self.noise[at][band - 1]
                };
                let value = i32::from(base) + step * (i32::from(book.read(bits)) - offset);
                let value = value as u8;
                self.noise[at][band] = value;
                if value > 30 {
                    return Err(format!("noise_facs_q {value} is invalid"));
                }
            }
        }
        self.noise[0] = self.noise[self.noises];
        Ok(())
    }

    /// How many envelope values stand for an energy above ffmpeg's limit of 1e20.
    fn overflows(&self, bands: &Bands, coupled: bool) -> usize {
        let base = if coupled { 7 } else { 6 };
        (1..=self.envelopes)
            .flat_map(|at| &self.envelope[at][..bands.count[usize::from(self.fine[at])]])
            .filter(|&&value| {
                // the exponent of two in halves: 1e20 lies between 2^66 and 2^66.5
                let value = i32::from(value) * if self.coarse { 2 } else { 1 };
                value + 2 * base > 132
            })
            .count()
    }
}

/// The part of the header that says which frequencies are replicated.
#[derive(Clone, Copy, PartialEq)]
struct Spectrum {
    start: usize,
    stop: usize,
    crossover: usize,
    scale: u32,
    alter: bool,
    noise: u32,
}

/// How many bands the spectrum has at low and at high resolution, and for the noise floor.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Bands {
    count: [usize; 2],
    noise: usize,
}

impl Spectrum {
    /// The bands at the sample `rate` SBR works at, or why the standard does not allow them.
    fn bands(&self, rate: u32) -> Result<Bands, String> {
        let master = self.master(rate)?;
        let high = master.len() - 1 - self.crossover;
        let (first, stop) = (master[0], master[master.len() - 1]);
        let start = master[self.crossover];
        if start > 32 {
            return Err(format!("Start frequency border too high: {start}"));
        }
        let octaves = (stop as f32 / start as f32).log2();
        let noise = ((self.noise as f32 * octaves).round_ties_even() as usize).max(1);
        if noise > 5 {
            return Err(format!("Too many noise floor scale factors: {noise}"));
        }
        patches(&master, first, start, rate)?;
        Ok(Bands {
            count: [high.div_ceil(2), high],
            noise,
        })
    }

    /// The master frequency table: the borders of the bands, as QMF subbands.
    fn master(&self, rate: u32) -> Result<Vec<i32>, String> {
        let offsets = match rate {
            16000 => 0,
            22050 => 1,
            24000 => 2,
            32000 => 3,
            44100 | 48000 | 64000 => 4,
            88200 | 96000 | 128_000 | 176_400 | 192_000 => 5,
            _ => return Err(format!("Unsupported sample rate for SBR: {rate}")),
        };
        // the lowest subbands start and stop may be at, 64 subbands covering half the rate
        let lowest = match rate {
            ..32000 => 3000,
            32000..64000 => 4000,
            _ => 5000,
        };
        let subband = |frequency: u32| ((frequency * 128 + rate / 2) / rate) as i32;
        let start = subband(lowest) + SBR_START_OFFSET[offsets][self.start];
        let stop = match self.stop {
            14 => 2 * start,
            15 => 3 * start,
            steps => {
                let lowest = subband(2 * lowest);
                lowest + widths(lowest, 64, 13)[..steps].iter().sum::<i32>()
            }
        }
        .min(64);
        let most = match rate {
            ..=32000 => 48,
            44100 => 35,
            _ => 32,
        };
        if !(0..=most).contains(&(stop - start)) {
            return Err(format!(
                "Invalid bitstream, too many QMF subbands: {}",
                stop - start
            ));
        }
        let widths = if self.scale == 0 {
            self.linear(stop - start)
        } else {
            self.warped(start, stop)?
        };
        if widths.is_empty() {
            return Err("Invalid n_master: 0".to_string());
        }
        if self.crossover >= widths.len() {
            return Err(format!(
                "Invalid bitstream, crossover band index beyond array bounds: {}",
                self.crossover
            ));
        }
        let mut border = start;
        Ok(std::iter::once(start)
            .chain(widths.into_iter().map(|width| {
                border += width;
                border
            }))
            .collect())
    }

    /// The widths of an even number of bands of one or two subbands each; the first two or the
    /// last take up the difference to `subbands`.
    fn linear(&self, subbands: i32) -> Vec<i32> {
        let width = if self.alter { 2 } else { 1 };
        let count = if self.alter {
            (subbands + 2) / 4 * 2
        } else {
            subbands / 2 * 2
        };
        let mut widths = vec![width; count as usize];
        let missing = subbands - count * width;
        if missing < 0 {
            widths[0] -= 1;
            widths[1] -= i32::from(missing < -1);
        }
        if missing > 0
            && let Some(last) = widths.last_mut()
        {
            *last += 1;
        }
        widths
    }

    /// The widths of bands that grow with the frequency, wider ones above twice the start.
    fn warped(&self, start: i32, stop: i32) -> Result<Vec<i32>, String> {
        let per_octave = (7 - self.scale) as f32;
        let count = |from: i32, to: i32, warp: f32| {
            let octaves = (to as f32 / from as f32).log2();
            2 * (per_octave * warp * octaves).round_ties_even() as usize
        };
        let two = 49 * stop > 110 * start;
        let middle = if two { 2 * start } else { stop };
        let low = count(start, middle, 1.0);
        if low == 0 {
            return Err("Invalid num_bands_0: 0".to_string());
        }
        let mut all = widths(start, middle, low);
        if all[0] <= 0 {
            return Err(format!("Invalid vDk0[1]: {}", all[0]));
        }
        if two {
            let warp = if self.alter { 1.0 / 1.3 } else { 1.0 };
            let mut above = widths(middle, stop, count(middle, stop, warp));
            let (widest, last) = (all[low - 1], above.len() - 1);
            if above[0] < widest {
                // no band may be narrower than one below it
                let change = (widest - above[0]).min((above[last] - above[0]) >> 1);
                above[0] += change;
                above[last] -= change;
                above.sort_unstable();
            }
            if above[0] <= 0 {
                return Err(format!("Invalid vDk1[1]: {}", above[0]));
            }
            all.extend(above);
        }
        Ok(all)
    }
}

/// The widths of `count` bands between two borders that grow by the same factor each, rounded to
/// whole subbands, the narrowest first.
fn widths(start: i32, stop: i32, count: usize) -> Vec<i32> {
    let factor = (stop as f32 / start as f32).powf(1.0 / count as f32);
    let mut exact = start as f32;
    let mut border = start;
    let mut widths: Vec<i32> = (1..count)
        .map(|_| {
            exact *= factor;
            let next = exact.round_ties_even() as i32;
            let width = next - border;
            border = next;
            width
        })
        .collect();
    widths.push(stop - border);
    widths.sort_unstable();
    widths
}

/// Whether the band from `start` on can be patched together from what lies below it, each patch
/// a copy of the subbands under `start` that ends on a border of the `master` table.
fn patches(master: &[i32], first: i32, start: i32, rate: u32) -> Result<(), String> {
    let top = master.len() - 1;
    let stop = master[top];
    // the first patches end near 16 kHz
    let goal = ((1000 * 2048 + rate / 2) / rate) as i32;
    let mut aim = master
        .iter()
        .position(|&border| border >= goal)
        .unwrap_or(top);
    let (mut reach, mut covered) = (first, start);
    let mut count = 0;
    let mut last = None;
    loop {
        if last == Some((aim, reach)) {
            return Err("patch construction failed".to_string());
        }
        last = Some((aim, reach));
        // the highest border one copy of the subbands up to `reach` gets to
        let border = master[..=aim]
            .iter()
            .rev()
            .copied()
            .find(|border| border + (border + first) % 2 < first + reach)
            .unwrap_or(first);
        if count > 5 {
            return Err(format!("Too many patches: {count}"));
        }
        if border > covered {
            (covered, reach) = (border, border);
            count += 1;
        } else {
            reach = start;
        }
        if master[aim] - border < 3 {
            aim = top;
        }
        if border == stop {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tables::{ICC_FREQ, IID_FREQ, IID_TIME};
    use super::super::tests::Writer;
    use super::*;

    /// At 48 kHz: 8 bands at low resolution, 16 at high, 4 for the noise floor.
    const SPECTRUM: Spectrum = Spectrum {
        start: 5,
        stop: 9,
        crossover: 0,
        scale: 2,
        alter: true,
        noise: 2,
    };

    fn bands() -> Bands {
        SPECTRUM.bands(48000).unwrap()
    }

    /// The payload `write` writes behind the extension type, after an element of this kind.
    fn payload(kind: u32, ps: bool, write: &dyn Fn(&mut Writer)) -> Step {
        let mut writer = Writer::default();
        writer.put(13, 4);
        write(&mut writer);
        let bytes = writer.bytes();
        let mut bits = Bits::new(&bytes, bytes.len() * 8);
        bits.skip(4);
        let element = (kind, (kind, 0));
        Step::Payload(Payload::new(&bits, bytes.len(), false, element, 48000, ps))
    }

    /// What a stream of frames with one channel element each says.
    fn said(kind: u32, payloads: Vec<Step>) -> Vec<(usize, String)> {
        let frame = |payload| vec![Step::Element((kind, 0)), payload, Step::Decoded];
        check(payloads.into_iter().map(frame).enumerate())
    }

    /// The header of `SPECTRUM`, in steps of 1.5 dB.
    fn header(writer: &mut Writer) {
        writer.put(1, 1).put(0, 1);
        writer.put(SPECTRUM.start as u32, 4);
        writer.put(SPECTRUM.stop as u32, 4);
        writer.put(0, 3).put(0, 2).put(0, 2);
    }

    /// One channel with a single envelope at low resolution that starts at `level`, or changes
    /// by `change` along time, and a noise floor of zero.
    fn mono(writer: &mut Writer, level: Option<u32>, change: i32) {
        writer.put(0, 1).put(0, 5);
        writer.put(u32::from(level.is_none()), 1).put(0, 1);
        writer.put(0, 2 * bands().noise as u32);
        match level {
            Some(level) => {
                writer.put(level, 7);
                for _ in 1..bands().count[0] {
                    writer.code(ENV_FREQ_1_5[60]);
                }
            }
            None => {
                for _ in 0..bands().count[0] {
                    writer.code(ENV_TIME_1_5[(60 + change) as usize]);
                }
            }
        }
        writer.put(0, 5);
        for _ in 1..bands().noise {
            writer.code(ENV_FREQ_3_0[31]);
        }
        writer.put(0, 1);
    }

    fn first(level: u32) -> Step {
        payload(SCE, true, &|writer| {
            header(writer);
            mono(writer, Some(level), 0);
            writer.put(0, 1);
        })
    }

    fn later(change: i32) -> Step {
        payload(SCE, true, &|writer| {
            writer.put(0, 1);
            mono(writer, None, change);
            writer.put(0, 1);
        })
    }

    /// A frame whose extended data is what `write` writes, padded to `bytes` bytes.
    fn extended(ps: bool, bytes: u32, write: &dyn Fn(&mut Writer)) -> Vec<String> {
        let step = payload(SCE, ps, &|writer| {
            header(writer);
            mono(writer, Some(20), 0);
            writer.put(1, 1).put(bytes, 4);
            write(writer);
            writer.put(0, 32).put(0, 32);
        });
        said(SCE, vec![step])
            .into_iter()
            .map(|(_, text)| text)
            .collect()
    }

    #[test]
    fn an_envelope_builds_on_the_one_of_the_frame_before() {
        assert_eq!(
            said(SCE, vec![first(100), later(10), later(-10), later(10)]),
            []
        );
        assert_eq!(
            said(SCE, vec![first(100), later(20), later(20)]),
            [(2, "[aac] env_facs_q 140 is invalid".to_string())]
        );
        // what the frame before broke is not read on without a new header
        assert_eq!(said(SCE, vec![first(100), later(50), later(50)]).len(), 1);
        assert_eq!(
            said(SCE, vec![first(100), later(50), first(9), later(-10)]),
            [
                (1, "[aac] env_facs_q 150 is invalid".to_string()),
                (3, "[aac] env_facs_q 255 is invalid".to_string())
            ]
        );
    }

    #[test]
    fn data_without_a_header_before_it_is_passed_by() {
        assert_eq!(said(SCE, vec![later(50), later(50)]), []);
    }

    #[test]
    fn an_energy_past_the_limit_is_told_for_each_value() {
        let loud = said(SCE, vec![first(121)]);
        assert_eq!(loud.len(), bands().count[0]);
        assert_eq!(loud[0].1, "envelope scalefactor overflow in dequant");
        assert_eq!(said(SCE, vec![first(120)]), []);
    }

    #[test]
    fn a_coupled_pair_shares_its_grid_and_steps_its_balance_by_two() {
        let pair = |balance: u32| {
            payload(CPE, false, &|writer| {
                header(writer);
                // coupled, one envelope at low resolution, no coding along time
                writer.put(0, 1).put(1, 1).put(0, 5).put(0, 4);
                writer.put(0, 2 * bands().noise as u32);
                for (width, level, envelope, noise) in [
                    (7, 20, ENV_FREQ_1_5[60], ENV_FREQ_3_0[31]),
                    (6, balance, ENV_BAL_FREQ_1_5[24], ENV_BAL_FREQ_3_0[12]),
                ] {
                    writer.put(level, width);
                    for band in 1..bands().count[0] {
                        // the second band of the balance is one step higher
                        if width == 6 && band == 1 {
                            writer.code(ENV_BAL_FREQ_1_5[25]);
                        } else {
                            writer.code(envelope);
                        }
                    }
                    writer.put(0, 5);
                    for _ in 1..bands().noise {
                        writer.code(noise);
                    }
                }
                writer.put(0, 3);
            })
        };
        assert_eq!(said(CPE, vec![pair(62)]), []);
        assert_eq!(
            said(CPE, vec![pair(63)]),
            [(0, "[aac] env_facs_q 128 is invalid".to_string())]
        );
    }

    #[test]
    fn a_grid_has_borders_in_order_and_a_pointer_inside() {
        let grid = |write: &dyn Fn(&mut Writer)| {
            let mut writer = Writer::default();
            write(&mut writer);
            let bytes = writer.bytes();
            Channel::default().grid(&mut Bits::new(&bytes, bytes.len() * 8), false)
        };
        // three envelopes that end at 16, 14 and 12
        assert_eq!(
            grid(&|w| {
                w.put(1, 2).put(0, 2).put(2, 2).put(0, 4).put(0, 2);
            }),
            Ok(())
        );
        // four of them take 24 slots
        assert_eq!(
            grid(&|w| {
                w.put(1, 2).put(0, 2).put(3, 2).put(0b11_1111, 6);
            }),
            Err("Not strictly monotone time borders".to_string())
        );
        assert!(
            grid(&|w| {
                w.put(2, 2).put(0, 2).put(3, 2).put(0, 6).put(7, 3);
            })
            .unwrap_err()
            .ends_with("outside the time borders table: 7")
        );
        assert!(
            grid(&|w| {
                w.put(3, 2).put(0, 4).put(3, 2).put(2, 2);
            })
            .unwrap_err()
            .ends_with("VARVAR type SBR frame: 6")
        );
        assert!(
            grid(&|w| {
                w.put(0, 2).put(3, 2);
            })
            .unwrap_err()
            .ends_with("FIXFIX type SBR frame: 8")
        );
    }

    #[test]
    fn a_spectrum_the_standard_rules_out_has_no_bands() {
        assert_eq!(
            bands(),
            Bands {
                count: [8, 16],
                noise: 4
            }
        );
        let failed = |spectrum: Spectrum, rate| spectrum.bands(rate).unwrap_err();
        assert_eq!(
            failed(SPECTRUM, 14700),
            "Unsupported sample rate for SBR: 14700"
        );
        let beyond = Spectrum {
            crossover: 7,
            stop: 0,
            scale: 3,
            ..SPECTRUM
        };
        assert!(failed(beyond, 48000).contains("crossover band index beyond array bounds: 7"));
        let wide = Spectrum {
            start: 0,
            stop: 13,
            ..SPECTRUM
        };
        assert!(failed(wide, 48000).contains("too many QMF subbands: "));
    }

    #[test]
    fn extended_data_is_read_as_its_id_says() {
        // enhanced SBR is legal and passed by, zeros are padding, the rest is reserved
        let none = Vec::<String>::new();
        assert_eq!(
            extended(true, 2, &|w| {
                w.put(3, 2).put(0x155, 14);
            }),
            none
        );
        assert_eq!(extended(true, 2, &|_| ()), none);
        assert!(
            extended(true, 2, &|w| {
                w.put(1, 2);
            })[0]
                .starts_with("[aac] Reserved SBR extensions is not implemented.")
        );
        assert_eq!(
            extended(false, 2, &|w| {
                w.put(2, 2);
            }),
            [
                "[aac] Parametric Stereo signaled to be not-present but was found in the \
                 bitstream."
            ]
        );
    }

    #[test]
    fn parametric_stereo_is_parsed_to_its_last_value() {
        // ten bands of intensity differences and of coherence in one envelope
        let stereo = |iid: (u32, u8), icc: (u32, u8)| {
            extended(true, 8, &|w| {
                w.put(2, 2)
                    .put(1, 1)
                    .put(1, 1)
                    .put(0, 3)
                    .put(1, 1)
                    .put(0, 3)
                    .put(0, 1);
                w.put(0, 1).put(1, 2).put(0, 1).code(iid);
                for _ in 1..10 {
                    w.code(IID_FREQ[14]);
                }
                w.put(0, 1).code(icc);
                for _ in 1..10 {
                    w.code(ICC_FREQ[7]);
                }
            })
        };
        assert_eq!(stereo(IID_FREQ[21], ICC_FREQ[14]), Vec::<String>::new());
        assert_eq!(stereo(IID_FREQ[22], ICC_FREQ[7]), ["[aac] illegal iid"]);
        assert_eq!(stereo(IID_FREQ[14], ICC_FREQ[6]), ["[aac] illegal icc"]);

        // a reserved mode, and more than the six bits it has to it
        assert_eq!(
            extended(true, 1, &|w| {
                w.put(2, 2).put(0b11, 2).put(6, 3);
            }),
            ["[aac] iid_mode 6 is reserved."]
        );
        assert_eq!(
            extended(true, 1, &|w| {
                w.put(2, 2)
                    .put(0b11, 2)
                    .put(0, 3)
                    .put(0, 2)
                    .put(0, 1)
                    .put(1, 2);
                w.put(0, 1);
                for _ in 0..10 {
                    w.code(IID_FREQ[14]);
                }
            }),
            ["[aac] Expected to read 6 PS bits actually read 21."]
        );
    }

    #[test]
    fn a_stereo_envelope_coded_along_time_builds_on_the_frame_before() {
        let frame = |with_header: bool, change: usize| {
            payload(SCE, true, &move |w| {
                if with_header {
                    header(w);
                } else {
                    w.put(0, 1);
                }
                mono(w, Some(20), 0);
                w.put(1, 1)
                    .put(if with_header { 13 } else { 10 }, 4)
                    .put(2, 2);
                if with_header {
                    w.put(0b11, 2).put(0, 3).put(0, 2);
                } else {
                    w.put(0, 1);
                }
                w.put(0, 1).put(1, 2).put(1, 1);
                for _ in 0..10 {
                    w.code(IID_TIME[change]);
                }
                w.put(0, 32).put(0, 32);
            })
        };
        assert_eq!(said(SCE, vec![frame(true, 18), frame(false, 17)]), []);
        assert_eq!(
            said(SCE, vec![frame(true, 18), frame(false, 18)]),
            [(1, "[aac] illegal iid".to_string())]
        );
    }

    #[test]
    fn sbr_belongs_to_a_channel_element_that_can_have_it() {
        let low = payload(LFE, true, &header);
        assert_eq!(
            said(LFE, vec![low]),
            [(
                0,
                "[aac] Invalid bitstream - cannot apply SBR to element type 3".to_string()
            )]
        );
    }
}

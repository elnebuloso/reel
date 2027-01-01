// SPDX-License-Identifier: LGPL-2.1-or-later
//
// Derived from FFmpeg 6.1.1, rewritten in Rust and changed for reel in 2026. From:
//   libavformat/mpegts.c
//   libavformat/demux.c
//
// Copyright (c) 2002-2003 Fabrice Bellard
// Copyright (c) 2000, 2001, 2002 Fabrice Bellard

//! MPEG transport streams the way ffprobe reads them. The streams come from the PMTs and their
//! first packets at the start of the file; the length, as in ffmpeg's `estimate_timings_from_pts`,
//! from the last PES packets in the final 250 kB, so a recording is never read whole for `probe`.

use std::fs::File;
use std::ops::Range;
use std::path::Path;

use memmap2::Mmap;

use crate::mp4::{Failed, Kind, Probe, Stream, invalid, whole_seconds};
use crate::verify::{Samples, Stop};
use crate::{h264, hevc};

/// ffmpeg's default `probesize`: how many bytes of packets `avformat_find_stream_info` reads at
/// most. Packets of no stream, such as null packets, do not count.
const PROBE_SIZE: usize = 5_000_000;
/// `DURATION_DEFAULT_MAX_READ_SIZE` and `DURATION_DEFAULT_MAX_RETRY` in ffmpeg 6.1's `demux.c`.
const TAIL: usize = 250_000;
const TAIL_RETRIES: u32 = 6;
/// PTS and DTS count 33 bits of a 90 kHz clock.
const WRAP: i64 = 1 << 33;

/// Where the first packet starts and how long each packet is, if this looks like a transport
/// stream: 188 bytes, 192 with a timestamp in front as on Blu-ray, or 204 with FEC behind.
pub fn sniff(head: &[u8]) -> Option<(usize, usize)> {
    for size in [188, 192, 204] {
        for start in 0..size {
            let syncs = (0..5)
                .map(|n| start + n * size + usize::from(size == 192) * 4)
                .take_while(|&at| at < head.len())
                .collect::<Vec<_>>();
            if syncs.len() >= 2 && syncs.iter().all(|&at| head[at] == 0x47) {
                return Some((start, size));
            }
        }
    }
    None
}

#[derive(Debug)]
pub struct Track {
    pub pid: u16,
    pub stream_type: u8,
    pub kind: Kind,
    codec: Option<&'static str>,
    width: Option<u32>,
    height: Option<u32>,
    /// The first PTS, ffmpeg's `start_time` of the stream.
    start: Option<i64>,
    /// Ticks of the 90 kHz clock one packet lasts, ffmpeg's `compute_frame_duration`.
    frame: i64,
}

/// One packet of a track, as ffmpeg's demuxer hands it out before any parser: a whole PES
/// packet, except for ADTS, which comes as one packet per AAC frame.
#[cfg(test)]
#[derive(Clone, Debug, PartialEq)]
pub struct Packet {
    /// The bytes in the track's `data`.
    pub range: Range<usize>,
    /// Where the TS packet starting it sits in the file.
    pub position: u64,
    /// 90 kHz ticks as the PES header states them; an AAC frame after the first of its PES
    /// packet has none of its own.
    pub pts: Option<i64>,
    pub dts: Option<i64>,
    /// The random access indicator of the TS packet starting it.
    pub keyframe: bool,
}

/// The packets of a track with the bytes they point into: H.264 and HEVC access units in
/// Annex B, ADTS frames for AAC.
#[cfg(test)]
#[derive(Debug, Default)]
pub struct Packets {
    pub data: Vec<u8>,
    pub packets: Vec<Packet>,
}

/// A PES packet as ffmpeg's demuxer hands it out, its bytes still spread over TS packets: the
/// payloads of the track's TS packets from `first` on, `skip` bytes of PES header left off,
/// give its `size` bytes.
#[derive(Clone, Debug)]
pub struct Unit {
    first: usize,
    skip: usize,
    size: usize,
    pts: Option<i64>,
    dts: Option<i64>,
    #[cfg_attr(not(test), allow(dead_code))]
    keyframe: bool,
}

/// Where the PES packet being gathered stands, as the states of ffmpeg's `mpegts_push_data`.
#[derive(PartialEq)]
enum Stage {
    Header,
    Payload,
    /// Not a PES packet, or one complete at its stated length: the rest waits for the next.
    Skip,
}

/// The PES packet of a track being gathered.
struct Open {
    unit: Unit,
    stage: Stage,
    header: Vec<u8>,
    /// PES_packet_length, 0 where the packet runs to the next one.
    length: usize,
    /// A broken continuity counter or a transport error on the way.
    corrupt: bool,
}

/// PES stream IDs whose packets have no PES header behind the first six bytes: program stream
/// map, private stream 2, ECM, EMM, directory, DSM-CC, H.222.1 type E.
const HEADERLESS: [u8; 7] = [0xBC, 0xBF, 0xF0, 0xF1, 0xFF, 0xF2, 0xF8];

impl Open {
    fn new(position: usize, keyframe: bool) -> Open {
        Open {
            unit: Unit {
                first: position,
                skip: 0,
                size: 0,
                pts: None,
                dts: None,
                keyframe,
            },
            stage: Stage::Header,
            header: Vec::new(),
            length: 0,
            corrupt: false,
        }
    }

    /// Takes the payload of a TS packet; whether the packet is complete with it, at its stated
    /// length or beyond.
    fn feed(&mut self, mut payload: &[u8]) -> bool {
        while !payload.is_empty() {
            match self.stage {
                Stage::Header => {
                    let wanted = match self.header.len() {
                        0..6 => 6,
                        6..9 => 9,
                        _ => 9 + usize::from(self.header[8]),
                    };
                    let take = (wanted - self.header.len()).min(payload.len());
                    self.header.extend_from_slice(&payload[..take]);
                    payload = &payload[take..];
                    if self.header.len() < wanted {
                        continue;
                    }
                    if self.header.len() == 6 {
                        let header = &self.header;
                        // padding is skipped as well as anything that is no PES packet
                        if header[..3] != [0, 0, 1] || header[3] == 0xBE {
                            self.stage = Stage::Skip;
                        } else {
                            self.length = usize::from(header[4]) << 8 | usize::from(header[5]);
                            if HEADERLESS.contains(&header[3]) {
                                self.stage = Stage::Payload;
                            }
                        }
                    } else if self.header.len() > 9 || wanted == 9 && self.header[8] == 0 {
                        (self.unit.pts, self.unit.dts, _) =
                            pes_header(&self.header).unwrap_or((None, None, &[]));
                        self.stage = Stage::Payload;
                    }
                    self.unit.skip = self.header.len();
                }
                Stage::Payload => {
                    let max = if self.length > 0 && self.length + 6 > self.unit.skip {
                        self.length + 6 - self.unit.skip
                    } else {
                        usize::MAX
                    };
                    if self.unit.size > 0 && self.unit.size + payload.len() > max {
                        // shortcut: ffmpeg hands out what runs over as a packet of its own
                        // without timestamps; it is left out here
                        self.stage = Stage::Skip;
                        return true;
                    }
                    self.unit.size += payload.len().min(max);
                    if self.length > 0 && self.unit.skip + self.unit.size == self.length + 6 {
                        self.stage = Stage::Skip;
                        return true;
                    }
                    return false;
                }
                Stage::Skip => return false,
            }
        }
        false
    }

    /// The packet ffmpeg hands out from here, if any, and what it says about it.
    fn close(self, stream: usize, said: &mut Vec<String>) -> Option<Unit> {
        if self.unit.size == 0 || self.stage == Stage::Header {
            return None;
        }
        let mut corrupt = self.corrupt;
        if self.length > 0 && self.unit.skip + self.unit.size != self.length + 6 {
            said.push("[mpegts] PES packet size mismatch".to_string());
            corrupt = true;
        }
        if corrupt {
            let dts = self
                .unit
                .dts
                .map_or("NOPTS".to_string(), |dts| dts.to_string());
            said.push(format!(
                "[mpegts] Packet corrupt (stream = {stream}, dts = {dts})."
            ));
            said.push(format!(
                "[in#0/mpegts] corrupt input packet in stream {stream}"
            ));
        }
        Some(self.unit)
    }
}

thread_local! {
    /// The bytes of the PES packet a thread put together last.
    static GATHERED: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// The PES packets of one track, put together when asked for.
pub struct Units<'a> {
    stream: &'a TransportStream,
    pid: u16,
    units: Vec<Unit>,
}

impl Units<'_> {
    /// The PTS of each PES packet, 90 kHz ticks.
    pub fn pts(&self) -> impl Iterator<Item = Option<i64>> + '_ {
        self.units.iter().map(|unit| unit.pts)
    }
}

impl Samples for Units<'_> {
    fn count(&self) -> usize {
        self.units.len()
    }

    fn read(&self, index: usize, with: &mut dyn FnMut(&[u8])) {
        GATHERED.with(|gathered| {
            let gathered = &mut *gathered.borrow_mut();
            let unit = &self.units[index];
            self.stream.gather(self.pid, unit, gathered);
            with(&gathered[unit.skip..unit.skip + unit.size]);
        });
    }
}

pub struct TransportStream {
    pub data: Mmap,
    start: usize,
    size: usize,
    pub tracks: Vec<Track>,
}

pub fn probe(path: &Path) -> Result<Probe, Failed> {
    TransportStream::read(path)?.probe()
}

/// A PES packet put together from its TS packets: where it starts, its random access indicator,
/// its bytes.
type Pes = (usize, bool, Vec<u8>);

/// The PES packets of each track, gathered from TS packets in file order.
struct Assembler {
    open: Vec<Option<Pes>>,
}

impl Assembler {
    fn new(tracks: usize) -> Self {
        Assembler {
            open: vec![None; tracks],
        }
    }

    /// Takes a TS packet's payload; the PES packet it closes, if any.
    fn feed(
        &mut self,
        track: usize,
        position: usize,
        start: bool,
        random_access: bool,
        payload: &[u8],
    ) -> Option<Pes> {
        let closed = if start {
            self.open[track].replace((position, random_access, Vec::new()))
        } else {
            None
        };
        // the middle of a PES packet whose start was not seen is dropped, as ffmpeg does
        if let Some((_, _, bytes)) = &mut self.open[track] {
            bytes.extend_from_slice(payload);
        }
        closed
    }
}

/// A TS packet: (pid, payload_unit_start, random_access, payload).
fn ts_packet(packet: &[u8]) -> Option<(u16, bool, bool, &[u8])> {
    if packet.len() < 188 || packet[0] != 0x47 {
        return None;
    }
    let pid = u16::from(packet[1] & 0x1F) << 8 | u16::from(packet[2]);
    let start = packet[1] & 0x40 != 0;
    let control = packet[3] >> 4 & 3;
    let mut at = 4;
    let mut random_access = false;
    if control & 2 != 0 {
        let length = usize::from(packet[4]);
        random_access = length > 0 && packet[5] & 0x40 != 0;
        at = 5 + length;
    }
    let payload = if control & 1 != 0 && at <= 188 {
        &packet[at..188]
    } else {
        &[]
    };
    Some((pid, start, random_access, payload))
}

/// The body of the PSI section starting in this payload, CRC left off.
fn section(payload: &[u8]) -> Option<&[u8]> {
    // shortcut: a section continuing into the next TS packet is cut off; PAT and PMT fit into
    // one in every recording seen so far
    let pointer = usize::from(*payload.first()?);
    let section = payload.get(1 + pointer..)?;
    let length = usize::from(*section.get(1)? & 0x0F) << 8 | usize::from(*section.get(2)?);
    section.get(..(3 + length).checked_sub(4)?)
}

/// (pts, dts, payload) of a PES packet; `None` where it has no PES header ffmpeg would read.
fn pes_header(pes: &[u8]) -> Option<(Option<i64>, Option<i64>, &[u8])> {
    if !pes.starts_with(&[0, 0, 1]) || pes.len() < 6 {
        return None;
    }
    let length = usize::from(pes[4]) << 8 | usize::from(pes[5]);
    let pes = if length > 0 && 6 + length < pes.len() {
        &pes[..6 + length]
    } else {
        pes
    };
    // program stream map, padding, private stream 2, ECM, EMM, directory, DSM-CC, H.222.1 E
    if matches!(
        pes[3],
        0xBC | 0xBE | 0xBF | 0xF0 | 0xF1 | 0xFF | 0xF2 | 0xF8
    ) {
        return Some((None, None, &pes[6..]));
    }
    let flags = *pes.get(7)?;
    let body = 9 + usize::from(*pes.get(8)?);
    let stamp = |at: usize| -> Option<i64> {
        let b = pes.get(at..at + 5)?;
        Some(
            i64::from(b[0] >> 1 & 7) << 30
                | i64::from(b[1]) << 22
                | i64::from(b[2] >> 1) << 15
                | i64::from(b[3]) << 7
                | i64::from(b[4] >> 1),
        )
    };
    let pts = if flags & 0x80 != 0 { stamp(9) } else { None };
    let dts = if flags & 0xC0 == 0xC0 { stamp(14) } else { pts };
    Some((pts, dts, pes.get(body..)?))
}

/// Kind and codec of an elementary stream, from its type and descriptors in the PMT, as
/// ffmpeg's `mpegts_set_stream_info` settles them; `None` for what is no stream to ffprobe.
/// `bluray` says that the program is registered as `HDMV`, which gives types of its own.
// shortcut: the types of broadcast recordings and Blu-ray sound; the rarer codecs go to `Data`
// until a film shows up with them.
fn stream_kind(
    stream_type: u8,
    descriptors: &[u8],
    bluray: bool,
) -> Option<(Kind, Option<&'static str>)> {
    Some(match stream_type {
        0x80 if bluray => (Kind::Audio, Some("pcm_bluray")),
        0x82 | 0x85 | 0x86 | 0xA2 if bluray => (Kind::Audio, Some("dts")),
        0x83 if bluray => (Kind::Audio, Some("truehd")),
        0x84 | 0xA1 if bluray => (Kind::Audio, Some("eac3")),
        0x01 | 0x02 => (Kind::Video, Some("mpeg2video")),
        0x10 => (Kind::Video, Some("mpeg4")),
        0x1B | 0x20 => (Kind::Video, Some("h264")),
        0x24 => (Kind::Video, Some("hevc")),
        0x33 => (Kind::Video, Some("vvc")),
        0xEA => (Kind::Video, Some("vc1")),
        // named by its layer, once `learn` has seen the first frame
        0x03 | 0x04 => (Kind::Audio, None),
        0x0F | 0x1C => (Kind::Audio, Some("aac")),
        0x11 => (Kind::Audio, Some("aac_latm")),
        0x81 => (Kind::Audio, Some("ac3")),
        0x87 => (Kind::Audio, Some("eac3")),
        0x8A => (Kind::Audio, Some("dts")),
        0x06 => {
            let mut at = 0;
            let mut found = (Kind::Data, None);
            while let Some(&[tag, length]) = descriptors.get(at..at + 2) {
                let body = descriptors
                    .get(at + 2..at + 2 + usize::from(length))
                    .unwrap_or(&[]);
                match tag {
                    0x56 | 0x59 => found = (Kind::Subtitle, None),
                    0x6A => found = (Kind::Audio, Some("ac3")),
                    0x7A => found = (Kind::Audio, Some("eac3")),
                    0x7B => found = (Kind::Audio, Some("dts")),
                    0x05 => match body {
                        b"AC-3" => found = (Kind::Audio, Some("ac3")),
                        b"EAC3" => found = (Kind::Audio, Some("eac3")),
                        b"Opus" => found = (Kind::Audio, Some("opus")),
                        b"DTS1" | b"DTS2" | b"DTS3" => found = (Kind::Audio, Some("dts")),
                        b"HEVC" => found = (Kind::Video, Some("hevc")),
                        b"VC-1" => found = (Kind::Video, Some("vc1")),
                        _ => {}
                    },
                    _ => {}
                }
                at += 2 + usize::from(length);
            }
            found
        }
        // private sections, DSM-CC and SCTE-35 carry no PES packets
        0x05 | 0x0A..=0x0D | 0x86 => return None,
        _ => (Kind::Data, None),
    })
}

/// Width and height from the first sequence parameter set or sequence header in a payload.
fn picture_size(codec: Option<&str>, payload: &[u8]) -> Option<(u32, u32)> {
    let mut at = 0;
    while let Some(found) = payload.get(at..)?.windows(3).position(|w| w == [0, 0, 1]) {
        at += found + 3;
        let unit = payload.get(at..)?;
        let size = match codec? {
            "h264" if unit.first()? & 0x1F == 7 => h264::sps_size(unit),
            "hevc" if unit.first()? >> 1 & 0x3F == 33 => hevc::sps_size(unit),
            "mpeg2video" if *unit.first()? == 0xB3 => {
                let b = unit.get(1..4)?;
                Some((
                    u32::from(b[0]) << 4 | u32::from(b[1] >> 4),
                    u32::from(b[1] & 0x0F) << 8 | u32::from(b[2]),
                ))
            }
            _ => None,
        };
        if size.is_some() {
            return size;
        }
    }
    None
}

/// Ticks one audio frame lasts, from the header at the start of a PES payload, rounded down as
/// ffmpeg does: AAC in ADTS, MPEG audio, AC-3.
fn audio_frame(payload: &[u8]) -> i64 {
    let ticks = |samples: i64, rate: i64| if rate > 0 { samples * 90_000 / rate } else { 0 };
    match payload {
        [0xFF, b1, b2, ..] if b1 & 0xF6 == 0xF0 => {
            const RATES: [i64; 13] = [
                96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000,
                7350,
            ];
            ticks(1024, *RATES.get(usize::from(b2 >> 2 & 0x0F)).unwrap_or(&0))
        }
        [0xFF, b1, b2, ..] if b1 & 0xE0 == 0xE0 && b1 >> 1 & 3 != 0 => {
            let version = b1 >> 3 & 3;
            let layer = b1 >> 1 & 3;
            let rate = [44100, 48000, 32000, 0][usize::from(b2 >> 2 & 3)]
                >> match version {
                    3 => 0,
                    2 => 1,
                    _ => 2,
                };
            let samples = match (layer, version) {
                (3, _) => 384,
                (1, 0..=2) => 576,
                _ => 1152,
            };
            ticks(samples, rate)
        }
        [0x0B, 0x77, _, _, b4, ..] => ticks(1536, [48000, 44100, 32000, 0][usize::from(b4 >> 6)]),
        _ => 0,
    }
}

/// The codec of MPEG audio, from the layer in the header at the start of a PES payload.
fn mpeg_layer(payload: &[u8]) -> Option<&'static str> {
    match payload {
        [0xFF, b1, ..] if b1 & 0xE0 == 0xE0 => match b1 >> 1 & 3 {
            1 => Some("mp3"),
            2 => Some("mp2"),
            3 => Some("mp1"),
            _ => None,
        },
        _ => None,
    }
}

/// The ADTS frames in a PES payload, as ranges; what does not parse is one more range.
pub fn adts_frames(payload: &[u8]) -> Vec<Range<usize>> {
    let mut frames = Vec::new();
    let mut at = 0;
    while let Some(&[0xFF, b1, _, b3, b4, b5, _]) = payload.get(at..at + 7) {
        let length = usize::from(b3 & 3) << 11 | usize::from(b4) << 3 | usize::from(b5 >> 5);
        if b1 & 0xF6 != 0xF0 || length < 7 || at + length > payload.len() {
            break;
        }
        frames.push(at..at + length);
        at += length;
    }
    if at < payload.len() {
        frames.push(at..payload.len());
    }
    frames
}

impl TransportStream {
    pub fn read(path: &Path) -> Result<TransportStream, Failed> {
        let file = File::open(path).map_err(|error| Failed(error.to_string()))?;
        // SAFETY: the map is only read; a film rewritten while it is read is garbage to any reader.
        let data = unsafe { Mmap::map(&file) }.map_err(|error| Failed(error.to_string()))?;
        let (start, size) = sniff(&data[..data.len().min(1024)]).ok_or_else(invalid)?;
        let mut stream = TransportStream {
            data,
            start,
            size,
            tracks: Vec::new(),
        };
        stream.read_head();
        Ok(stream)
    }

    /// The TS packets from the one at `from` on: (position, packet), each starting at its sync
    /// byte. Where bytes are missing or garbage lies between them, it goes on at the next packet.
    fn ts_packets(&self, from: usize) -> impl Iterator<Item = (usize, &[u8])> {
        let lead = self.lead();
        let mut next = from;
        std::iter::from_fn(move || {
            if self.data.get(next + lead) != Some(&0x47) {
                next = self.sync(next)?;
            }
            let at = next;
            next += self.size;
            Some((at, self.data.get(at + lead..at + lead + 188)?))
        })
    }

    /// The bytes in front of a packet's sync byte.
    fn lead(&self) -> usize {
        if self.size == 192 { 4 } else { 0 }
    }

    /// The first packet at `from` or behind it. ffmpeg takes any sync byte for one; here another
    /// has to follow a packet further on, or the end of the file.
    fn sync(&self, from: usize) -> Option<usize> {
        let sync = |at: usize| self.data.get(at + self.lead()).map(|&byte| byte == 0x47);
        (from..self.data.len()).find(|&at| {
            let next = at + self.size;
            sync(at) == Some(true) && sync(next).unwrap_or(next == self.data.len())
        })
    }

    /// The streams of every program and what their first packets tell, as far as ffmpeg's
    /// `avformat_find_stream_info` reads by default.
    fn read_head(&mut self) {
        let mut pmts: Vec<u16> = Vec::new();
        let mut parsed: Vec<u16> = Vec::new();
        let mut tracks: Vec<Track> = Vec::new();
        let mut assembler = Assembler::new(0);
        // the last DTS of each track, for the frame duration of video
        let mut last: Vec<Option<i64>> = Vec::new();
        let mut read = 0;
        for (position, packet) in self.ts_packets(self.start) {
            if read >= PROBE_SIZE || (!tracks.is_empty() && complete(&tracks)) {
                break;
            }
            let Some((pid, start, random_access, payload)) = ts_packet(packet) else {
                continue;
            };
            if pid == 0 && start {
                if let Some(pat) = section(payload).filter(|s| s.first() == Some(&0)) {
                    for entry in pat.get(8..).unwrap_or(&[]).as_chunks::<4>().0 {
                        let program_pid = u16::from(entry[2] & 0x1F) << 8 | u16::from(entry[3]);
                        // program 0 names the network table, no program
                        if entry[..2] != [0, 0] && !pmts.contains(&program_pid) {
                            pmts.push(program_pid);
                        }
                    }
                }
                continue;
            }
            if pmts.contains(&pid) && start && !parsed.contains(&pid) {
                let Some(pmt) = section(payload).filter(|s| s.first() == Some(&2)) else {
                    continue;
                };
                parsed.push(pid);
                let info = usize::from(*pmt.get(10).unwrap_or(&0) & 0x0F) << 8
                    | usize::from(*pmt.get(11).unwrap_or(&0));
                // a registration descriptor of the program
                let bluray = pmt
                    .get(12..12 + info)
                    .is_some_and(|program| program.windows(6).any(|d| d == b"\x05\x04HDMV"));
                let mut at = 12 + info;
                while let Some(entry) = pmt.get(at..at + 5) {
                    let stream_pid = u16::from(entry[1] & 0x1F) << 8 | u16::from(entry[2]);
                    let length = usize::from(entry[3] & 0x0F) << 8 | usize::from(entry[4]);
                    let descriptors = pmt.get(at + 5..at + 5 + length).unwrap_or(&[]);
                    if let Some((kind, codec)) = stream_kind(entry[0], descriptors, bluray)
                        && !tracks.iter().any(|track| track.pid == stream_pid)
                    {
                        tracks.push(Track {
                            pid: stream_pid,
                            stream_type: entry[0],
                            kind,
                            codec,
                            width: None,
                            height: None,
                            start: None,
                            frame: 0,
                        });
                        assembler.open.push(None);
                        last.push(None);
                    }
                    at += 5 + length;
                }
                continue;
            }
            let Some(index) = tracks.iter().position(|track| track.pid == pid) else {
                continue;
            };
            if let Some((_, _, pes)) =
                assembler.feed(index, position, start, random_access, payload)
            {
                read += learn(&mut tracks[index], &mut last[index], &pes);
            }
        }
        // the end of the file hands out what is still open
        for (index, pes) in assembler.open.into_iter().enumerate() {
            if let Some((_, _, pes)) = pes {
                learn(&mut tracks[index], &mut last[index], &pes);
            }
        }
        self.tracks = tracks;
    }

    /// The length as ffmpeg's `estimate_timings_from_pts` and `update_stream_timings` take it, in
    /// microseconds.
    fn duration(&self) -> Option<u128> {
        let mut lasts: Vec<Option<i64>> = vec![None; self.tracks.len()];
        let mut found = false;
        let mut retry: u32 = 0;
        loop {
            let was_found = found;
            let offset = self.data.len().saturating_sub(TAIL << retry);
            let grid =
                self.start + offset.saturating_sub(self.start).div_ceil(self.size) * self.size;
            let first = self.sync(grid).unwrap_or(self.data.len());
            let budget = TAIL << retry.saturating_sub(1);
            let mut read = 0;
            let mut assembler = Assembler::new(self.tracks.len());
            // what a PES packet adds to the bytes read, and whether it gave a length
            let each = |index: usize, pes: Pes, lasts: &mut [Option<i64>]| -> (usize, bool) {
                let Some((pts, _, body)) = pes_header(&pes.2) else {
                    return (0, false);
                };
                let track = &self.tracks[index];
                let (Some(pts), Some(start)) = (pts, track.start) else {
                    return (body.len(), false);
                };
                // ffmpeg corrects a timestamp that wrapped around since the start
                let pts = if pts < start { pts + WRAP } else { pts };
                let duration = pts + track.frame - start;
                // shortcut: ffmpeg keeps the longest duration, but ignores one that jumps by a
                // minute or more against the packet before; a damaged clock reads longer here
                if duration > 0 && lasts[index].is_none_or(|known| known < duration) {
                    lasts[index] = Some(duration);
                }
                (body.len(), true)
            };
            for (position, packet) in self.ts_packets(first) {
                if read >= budget {
                    break;
                }
                let Some((pid, start, random_access, payload)) = ts_packet(packet) else {
                    continue;
                };
                let Some(index) = self.tracks.iter().position(|track| track.pid == pid) else {
                    continue;
                };
                if let Some(pes) = assembler.feed(index, position, start, random_access, payload) {
                    let (bytes, hit) = each(index, pes, &mut lasts);
                    read += bytes;
                    found |= hit;
                }
            }
            if read < budget {
                // the end of the file hands out what is still open
                for (index, pes) in std::mem::take(&mut assembler.open).into_iter().enumerate() {
                    if let Some(pes) = pes {
                        found |= each(index, pes, &mut lasts).1;
                    }
                }
            }
            // A second round only for streams still without a length once any had one.
            let done = was_found
                || self.tracks.iter().zip(&lasts).all(|(track, last)| {
                    !matches!(track.kind, Kind::Video | Kind::Audio) || last.is_some()
                });
            retry += 1;
            if done || offset == 0 || retry > TAIL_RETRIES {
                break;
            }
        }

        // av_rescale_q from 1/90000 to microseconds, rounded half away from zero
        let micros = |ticks: i64| (ticks * 100 + if ticks < 0 { -4 } else { 4 }) / 9;
        let mut first = i64::MAX;
        let mut end = i64::MIN;
        let mut longest = i64::MIN;
        // shortcut: subtitle and data streams, which ffmpeg weighs only within a second of the
        // others, and programs beyond the first are left out
        for (track, last) in self.tracks.iter().zip(&lasts) {
            let Some(start) = track
                .start
                .filter(|_| matches!(track.kind, Kind::Video | Kind::Audio))
            else {
                continue;
            };
            first = first.min(micros(start));
            if let Some(duration) = last {
                end = end.max(micros(start) + micros(*duration));
                longest = longest.max(micros(*duration));
            }
        }
        if first == i64::MAX || end == i64::MIN {
            // shortcut: ffmpeg then guesses from the bit rate; such a file has none to tell
            return None;
        }
        u128::try_from(longest.max(end - first))
            .ok()
            .filter(|&m| m > 0)
    }

    pub fn streams(&self) -> Vec<Stream> {
        self.tracks
            .iter()
            .enumerate()
            .map(|(index, track)| Stream {
                kind: track.kind,
                codec: track.codec,
                width: track.width,
                height: track.height,
                track: Some(index),
                attached: false,
            })
            .collect()
    }

    /// The earliest first PTS of all tracks, ffmpeg's `start_time` of the file.
    pub fn start(&self) -> Option<i64> {
        self.tracks.iter().filter_map(|track| track.start).min()
    }

    pub fn probe(&self) -> Result<Probe, Failed> {
        Probe::of(self.duration().and_then(whole_seconds), &self.streams(), 0)
    }

    /// The PES packets of every track as ffmpeg's demuxer hands them out, by track index as in
    /// `tracks`, and what it says about broken ones: a continuity counter that skips, a
    /// transport error, a length the packet does not have.
    // shortcut: ffmpeg says it again for each packet it reads twice, while it looks for the
    // streams at the start and for the length at the end; here it is said once
    pub fn units(&self, stop: &Stop) -> (Vec<Units<'_>>, Vec<String>) {
        let mut units: Vec<Units> = self
            .tracks
            .iter()
            .map(|track| Units {
                stream: self,
                pid: track.pid,
                units: Vec::new(),
            })
            .collect();
        let mut said = Vec::new();
        let mut open: Vec<Option<Open>> = self.tracks.iter().map(|_| None).collect();
        let mut last_cc: Vec<Option<u8>> = vec![None; self.tracks.len()];
        for (count, (position, packet)) in self.ts_packets(self.start).enumerate() {
            // Not at every packet: asking costs more than reading one.
            if count % 1024 == 0 && stop() {
                break;
            }
            let Some((pid, start, random_access, payload)) = ts_packet(packet) else {
                continue;
            };
            let Some(index) = self.tracks.iter().position(|track| track.pid == pid) else {
                continue;
            };
            let control = packet[3] >> 4 & 3;
            if control == 0 {
                continue;
            }
            let cc = packet[3] & 0x0F;
            let discontinuity = control & 2 != 0 && packet[4] != 0 && packet[5] & 0x80 != 0;
            let expected = last_cc[index].map(|last| {
                if control & 1 != 0 {
                    (last + 1) & 0x0F
                } else {
                    last
                }
            });
            let error = packet[1] & 0x80 != 0;
            if ((!discontinuity && expected.is_some_and(|expected| expected != cc)) || error)
                && let Some(open) = &mut open[index]
            {
                open.corrupt = true;
            }
            last_cc[index] = Some(cc);
            if payload.is_empty() {
                continue;
            }
            if start {
                let closed = open[index].replace(Open::new(position, random_access));
                if let Some(unit) = closed.and_then(|pes| pes.close(index, &mut said)) {
                    units[index].units.push(unit);
                }
            }
            if let Some(pes) = &mut open[index]
                && pes.feed(payload)
            {
                let pes = open[index].take().unwrap();
                if let Some(unit) = pes.close(index, &mut said) {
                    units[index].units.push(unit);
                }
                // what follows up to the next start is dropped, as ffmpeg skips it
                let mut skipping = Open::new(position, false);
                skipping.stage = Stage::Skip;
                open[index] = Some(skipping);
            }
        }
        for (index, pes) in open.into_iter().enumerate() {
            if let Some(unit) = pes.and_then(|pes| pes.close(index, &mut said)) {
                units[index].units.push(unit);
            }
        }
        (units, said)
    }

    /// The payloads of the TS packets a PES packet is spread over, one after the other.
    fn gather(&self, pid: u16, unit: &Unit, into: &mut Vec<u8>) {
        into.clear();
        for (_, packet) in self.ts_packets(unit.first) {
            if into.len() >= unit.skip + unit.size {
                break;
            }
            if let Some((found, _, _, payload)) = ts_packet(packet)
                && found == pid
            {
                into.extend_from_slice(payload);
            }
        }
    }

    /// Every packet of every track, by track index as in `tracks`, each in file order.
    #[cfg(test)]
    pub fn packets(&self) -> Vec<Packets> {
        let (units, _) = self.units(&|| false);
        units
            .iter()
            .enumerate()
            .map(|(index, track)| {
                let mut packets = Packets::default();
                for (n, unit) in track.units.iter().enumerate() {
                    let base = packets.data.len();
                    track.read(n, &mut |body| packets.data.extend_from_slice(body));
                    let body = &packets.data[base..];
                    let pieces = if self.tracks[index].stream_type == 0x0F {
                        adts_frames(body)
                    } else {
                        std::iter::once(0..body.len()).collect()
                    };
                    for (n, piece) in pieces.into_iter().enumerate() {
                        packets.packets.push(Packet {
                            range: base + piece.start..base + piece.end,
                            position: unit.first as u64,
                            pts: if n == 0 { unit.pts } else { None },
                            dts: if n == 0 { unit.dts } else { None },
                            keyframe: unit.keyframe,
                        });
                    }
                }
                packets
            })
            .collect()
    }
}

/// What a PES packet at the start of the file tells about its track; the bytes it adds to those
/// read. `last` is the DTS of the track's packet before.
fn learn(track: &mut Track, last: &mut Option<i64>, pes: &[u8]) -> usize {
    let Some((pts, dts, body)) = pes_header(pes) else {
        return 0;
    };
    if track.start.is_none() {
        track.start = pts;
    }
    match track.kind {
        Kind::Video => {
            if track.width.is_none()
                && let Some((width, height)) = picture_size(track.codec, body)
            {
                (track.width, track.height) = (Some(width), Some(height));
            }
            // shortcut: ffmpeg's r_frame_rate is a guess over many frames; the smallest step
            // between decoding times is the same for any constant frame rate
            if let (Some(dts), Some(before)) = (dts, *last) {
                let step = dts - before;
                if step > 0 && (track.frame == 0 || step < track.frame) {
                    track.frame = step;
                }
            }
            *last = dts.or(*last);
        }
        Kind::Audio if track.frame == 0 => {
            track.frame = audio_frame(body);
            if track.codec.is_none() {
                track.codec = mpeg_layer(body);
            }
        }
        _ => {}
    }
    body.len()
}

/// Whether the first packets told all `probe` and the length need: a start for every stream,
/// a picture size and frame duration for video, a frame duration for sound.
fn complete(tracks: &[Track]) -> bool {
    tracks.iter().all(|track| {
        track.start.is_some()
            && match track.kind {
                Kind::Video => track.width.is_some() && track.frame > 0,
                Kind::Audio => track.frame > 0,
                _ => true,
            }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const DATA: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data");
    const FIFTH: &str = "fifth-of-a-second-with-sound.ts";
    const NULL_PACKET: [u8; 4] = [0x47, 0x1F, 0xFF, 0x10];

    fn fifth() -> Vec<u8> {
        std::fs::read(format!("{DATA}/{FIFTH}")).unwrap()
    }

    fn nulls(bytes: usize) -> Vec<u8> {
        let mut packet = NULL_PACKET.to_vec();
        packet.resize(188, 0);
        packet.repeat(bytes / 188)
    }

    /// The length of a stream written to a scratch file, in microseconds.
    fn duration_of(name: &str, bytes: &[u8]) -> Option<u128> {
        let path = std::env::temp_dir().join(format!("reel-ts-{}-{name}", std::process::id()));
        std::fs::write(&path, bytes).unwrap();
        let duration = TransportStream::read(&path).unwrap().duration();
        std::fs::remove_file(&path).unwrap();
        duration
    }

    // Measured once with ffprobe 6.1.1: format duration=0.223222, the picture's end against the
    // sound's start, which is the first PES packet's PTS.
    #[test]
    fn the_test_film_probes_as_ffprobe_measured_it() {
        let path = format!("{DATA}/{FIFTH}");
        assert_eq!(
            probe(Path::new(&path)),
            Ok(Probe {
                duration: Some(0),
                picture: Some((Some("h264"), Some(128), Some(72))),
                audio: 1,
                subtitles: 0,
                chapters: 0,
            })
        );
        assert_eq!(duration_of("fifth.ts", &fifth()), Some(223_222));
    }

    // Each padded film was measured once with ffprobe: the same 0.223222 seconds after 300 kB of
    // null packets, and after 6 MB of them in front; no duration (N/A) after 17 MB, beyond the
    // last of ffmpeg's six ever longer looks at the end.
    #[test]
    fn the_length_is_looked_for_in_ever_longer_tails_as_ffmpeg_does() {
        let mut padded = fifth();
        padded.extend(nulls(300_000));
        assert_eq!(duration_of("padded.ts", &padded), Some(223_222));

        let mut front = nulls(6_000_000);
        front.extend(fifth());
        assert_eq!(duration_of("front.ts", &front), Some(223_222));

        let mut beyond = fifth();
        beyond.extend(nulls(17_000_000));
        assert_eq!(duration_of("beyond.ts", &beyond), None);
    }

    #[test]
    fn a_timestamp_that_wrapped_since_the_start_still_counts_forward() {
        let mut bytes = fifth();
        // every PTS and DTS moved close to the 33-bit end, so the last ones wrap past zero
        let shift = WRAP - 140_000;
        for at in (0..bytes.len()).step_by(188) {
            let packet = &mut bytes[at..at + 188];
            if packet[1] & 0x40 == 0 {
                continue;
            }
            let start = if packet[3] & 0x20 != 0 {
                5 + usize::from(packet[4])
            } else {
                4
            };
            let pes = &mut packet[start..];
            if !pes.starts_with(&[0, 0, 1]) || pes[3] < 0xC0 {
                continue;
            }
            let stamps = if pes[7] & 0xC0 == 0xC0 { 2 } else { 1 };
            for n in 0..stamps {
                let field = &mut pes[9 + 5 * n..14 + 5 * n];
                let old = i64::from(field[0] >> 1 & 7) << 30
                    | i64::from(field[1]) << 22
                    | i64::from(field[2] >> 1) << 15
                    | i64::from(field[3]) << 7
                    | i64::from(field[4] >> 1);
                let new = (old + shift) % WRAP;
                field[0] = field[0] & 0xF1 | ((new >> 29) as u8 & 0x0E);
                field[1] = (new >> 22) as u8;
                field[2] = ((new >> 14) as u8 & 0xFE) | 1;
                field[3] = (new >> 7) as u8;
                field[4] = ((new << 1) as u8) | 1;
            }
        }
        assert_eq!(duration_of("wrapped.ts", &bytes), Some(223_222));
    }

    #[test]
    fn packets_match_what_ffprobe_measured() {
        let stream = TransportStream::read(Path::new(&format!("{DATA}/{FIFTH}"))).unwrap();
        let tracks = stream.packets();
        // ffprobe -show_packets: (pts, dts, size, pos, keyframe)
        let video: Vec<_> = tracks[0]
            .packets
            .iter()
            .map(|p| (p.pts, p.dts, p.range.len(), p.position, p.keyframe))
            .collect();
        assert_eq!(
            video,
            [
                (Some(133_200), Some(126_000), 1806, 564, true),
                (Some(136_800), Some(129_600), 49, 2444, false),
                (Some(140_400), Some(133_200), 62, 2632, false),
                (Some(144_000), Some(136_800), 53, 3196, false),
                (Some(147_600), Some(140_400), 66, 3384, false),
            ]
        );
        // an access unit in Annex B, opened by its access unit delimiter
        let first = &tracks[0].data[tracks[0].packets[0].range.clone()];
        assert_eq!(first[..5], [0, 0, 0, 1, 0x09]);

        // ffprobe splits the one PES packet of sound into its ten ADTS frames
        let sound = &tracks[1];
        let sizes: Vec<_> = sound.packets.iter().map(|p| p.range.len()).collect();
        assert_eq!(sizes, [265, 265, 153, 193, 222, 232, 197, 187, 210, 200]);
        assert_eq!(
            (sound.packets[0].pts, sound.packets[0].position),
            (Some(131_110), 3572)
        );
        assert!(sound.packets[1..].iter().all(|p| p.pts.is_none()));
        assert!(
            sound
                .packets
                .iter()
                .all(|p| sound.data[p.range.start] == 0xFF)
        );
    }

    #[test]
    fn behind_missing_bytes_the_packets_are_found_again() {
        let path = std::env::temp_dir().join(format!("reel-ts-{}-gap.ts", std::process::id()));
        let sizes = |stream: &TransportStream| -> Vec<Vec<usize>> {
            let tracks = stream.packets();
            let sizes = |track: &Packets| track.packets.iter().map(|p| p.range.len()).collect();
            tracks.iter().map(sizes).collect()
        };
        let whole = TransportStream::read(Path::new(&format!("{DATA}/{FIFTH}"))).unwrap();
        let mut bytes = fifth();
        // inside the first picture, which lies in the TS packets from 564 to 2444
        bytes.drain(800..1800);
        std::fs::write(&path, &bytes).unwrap();
        let bent = TransportStream::read(&path).unwrap();
        std::fs::remove_file(&path).unwrap();

        let (whole, found) = (sizes(&whole), sizes(&bent));
        assert!(found[0][0] < whole[0][0]);
        assert_eq!(found[0][1..], whole[0][1..]);
        assert_eq!(found[1], whole[1]);
        assert_eq!(
            bent.units(&|| false).1,
            [
                "[mpegts] Packet corrupt (stream = 0, dts = 126000).",
                "[in#0/mpegts] corrupt input packet in stream 0"
            ]
        );
        assert_eq!(bent.duration(), Some(223_222));
    }

    #[test]
    fn audio_frames_last_as_long_as_their_header_says() {
        // AAC at 44.1 kHz, MPEG-1 layer II at 48 kHz, MPEG-2 layer III at 24 kHz, AC-3 at 48 kHz
        assert_eq!(audio_frame(&[0xFF, 0xF1, 0x50, 0x80]), 2089);
        assert_eq!(audio_frame(&[0xFF, 0xFD, 0x04, 0x00]), 2160);
        assert_eq!(audio_frame(&[0xFF, 0xF3, 0x04, 0x00]), 2160);
        assert_eq!(audio_frame(&[0x0B, 0x77, 0, 0, 0x00]), 2880);
        assert_eq!(audio_frame(&[1, 2, 3]), 0);
    }

    #[test]
    fn sound_is_named_by_its_type_its_descriptor_or_its_layer() {
        // AC-3 and DTS as DVB describes them, and AC-3 by its registration
        let audio = |codec| Some((Kind::Audio, Some(codec)));
        assert_eq!(stream_kind(0x06, &[0x6A, 1, 0], false), audio("ac3"));
        assert_eq!(stream_kind(0x06, &[0x7B, 1, 0], false), audio("dts"));
        assert_eq!(stream_kind(0x06, b"\x05\x04AC-3", false), audio("ac3"));
        // only a program registered as Blu-ray means DTS by type 0x82
        assert_eq!(stream_kind(0x82, &[], true), audio("dts"));
        assert_eq!(stream_kind(0x82, &[], false), Some((Kind::Data, None)));

        assert_eq!(mpeg_layer(&[0xFF, 0xFD, 0x04, 0x00]), Some("mp2"));
        assert_eq!(mpeg_layer(&[0xFF, 0xF3, 0x04, 0x00]), Some("mp3"));
        // AAC in ADTS under the type of MPEG audio
        assert_eq!(mpeg_layer(&[0xFF, 0xF1, 0x50, 0x80]), None);
        assert_eq!(mpeg_layer(&[]), None);
    }

    #[test]
    fn picture_sizes_come_from_the_codec_headers() {
        // an MPEG-2 sequence header of 176x100
        let header = [0, 0, 1, 0xB3, 0x0B, 0x00, 0x64, 0x13];
        assert_eq!(picture_size(Some("mpeg2video"), &header), Some((176, 100)));
        assert_eq!(picture_size(Some("mpeg2video"), &header[..5]), None);

        // the HEVC SPS in the hvcC of the matroska film, 320x180 cropped from 320x184
        let film =
            crate::mkv::Matroska::read(Path::new(&format!("{DATA}/one-second-of-motion.mkv")))
                .unwrap();
        let hvcc = &film.data[film.tracks[0].codec_private.clone()];
        let mut at = 23;
        let mut sps = None;
        for _ in 0..hvcc[22] {
            let kind = hvcc[at] & 0x3F;
            let length = usize::from(u16::from_be_bytes([hvcc[at + 3], hvcc[at + 4]]));
            if kind == 33 {
                sps = Some(&hvcc[at + 5..at + 5 + length]);
            }
            at += 5 + length;
        }
        assert_eq!(crate::hevc::sps_size(sps.unwrap()), Some((320, 180)));
    }

    #[test]
    fn sniffing_finds_each_packet_size_and_nothing_in_other_bytes() {
        let packets = |size: usize, lead: usize| -> Vec<u8> {
            let mut packet = vec![0u8; size];
            packet[lead] = 0x47;
            packet.repeat(5)
        };
        assert_eq!(sniff(&packets(188, 0)), Some((0, 188)));
        assert_eq!(sniff(&packets(192, 4)), Some((0, 192)));
        assert_eq!(sniff(&packets(204, 0)), Some((0, 204)));
        assert_eq!(sniff(&fifth()[100..1100]), Some((88, 188)));
        assert_eq!(sniff(b"hello"), None);
        assert_eq!(sniff(&[0x47; 1]), None);
    }
}

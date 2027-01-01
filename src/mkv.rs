// SPDX-License-Identifier: LGPL-2.1-or-later
//
// Derived from FFmpeg 6.1.1, rewritten in Rust and changed for reel in 2026. From:
//   libavformat/matroskadec.c
//
// Copyright (c) 2003-2008 The FFmpeg Project

//! Matroska the way ffprobe reads it: the elements of the segment up to the first cluster, and
//! whatever the seek head points to beyond it. The clusters are only walked for the frames.

use std::fs::File;
use std::ops::Range;
use std::path::Path;

use memmap2::Mmap;

use crate::chapters::Chapter;
use crate::copies::Piece;
use crate::mp4::{Failed, Kind, Probe, Stream, invalid, whole_seconds};
use crate::undo::Change;
use crate::verify::Stop;

const SEGMENT: u32 = 0x1853_8067;
const SEEK_HEAD: u32 = 0x114D_9B74;
const SEEK: u32 = 0x4DBB;
const SEEK_ID: u32 = 0x53AB;
const SEEK_POSITION: u32 = 0x53AC;
const INFO: u32 = 0x1549_A966;
const TIMESTAMP_SCALE: u32 = 0x2A_D7B1;
const DURATION: u32 = 0x4489;
const TRACKS: u32 = 0x1654_AE6B;
const TRACK_ENTRY: u32 = 0xAE;
const TRACK_NUMBER: u32 = 0xD7;
const TRACK_TYPE: u32 = 0x83;
const CODEC_ID: u32 = 0x86;
const CODEC_PRIVATE: u32 = 0x63A2;
const DEFAULT_DURATION: u32 = 0x23_E383;
const CONTENT_ENCODINGS: u32 = 0x6D80;
const VIDEO: u32 = 0xE0;
const PIXEL_WIDTH: u32 = 0xB0;
const PIXEL_HEIGHT: u32 = 0xBA;
const CHAPTERS: u32 = 0x1043_A770;
const EDITION_ENTRY: u32 = 0x45B9;
const CHAPTER_ATOM: u32 = 0xB6;
const CHAPTER_UID: u32 = 0x73C4;
const CHAPTER_TIME_START: u32 = 0x91;
const CLUSTER: u32 = 0x1F43_B675;

/// Whether the file starts with an EBML header, which is what ffmpeg's matroska probe looks at.
pub fn sniff(head: &[u8]) -> bool {
    head.starts_with(&[0x1A, 0x45, 0xDF, 0xA3])
}

#[derive(Debug, Default)]
pub struct Track {
    pub number: u64,
    /// 1 video, 2 audio, 0x11 subtitle; ffmpeg skips the other types.
    pub kind: u64,
    pub codec_id: String,
    /// The bytes of `CodecPrivate` in the file: `avcC` for H.264, `hvcC` for HEVC, the
    /// AudioSpecificConfig for AAC.
    pub codec_private: Range<usize>,
    /// Nanoseconds per frame, where the track states it.
    pub default_duration: Option<u64>,
    /// Whether its frames are compressed or have their headers stripped, which reel leaves as is.
    pub encoded: bool,
    width: Option<u32>,
    height: Option<u32>,
}

/// One frame of a track: where its bytes sit in the file and when it plays.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Frame {
    pub offset: u64,
    pub size: u32,
    /// Presentation time in units of `timestamp_scale`; `None` for a frame laced behind the first
    /// of its block when the track states no frame duration, as in ffmpeg.
    pub pts: Option<i64>,
    pub keyframe: bool,
}

pub struct Matroska {
    pub data: Mmap,
    /// Nanoseconds per timestamp tick.
    pub timestamp_scale: u64,
    duration: Option<f64>,
    pub tracks: Vec<Track>,
    /// Top-level chapter atoms of every edition: (uid, start).
    chapters: Vec<(u64, Option<u64>)>,
    /// The same atoms as start in milliseconds and the first title.
    pub marks: Vec<(u64, String)>,
    /// The segment's payload, which seek positions count from.
    segment: Range<usize>,
    /// Where the segment ends by its size, which may lie beyond the file; `None` for unknown.
    segment_end: Option<u64>,
}

pub fn probe(path: &Path) -> Result<Probe, Failed> {
    Matroska::read(path)?.probe()
}

/// An element at `at` inside `within`: its ID and body. A segment or cluster of unknown size, or
/// one cut short by the end of the file, reaches to the end of `within`; any other element that
/// does not fit is damage.
fn element(data: &[u8], at: usize, within: &Range<usize>) -> Result<(u32, Range<usize>), Failed> {
    let id_length = data
        .get(at)
        .filter(|&&b| b >= 0x10)
        .ok_or_else(invalid)?
        .leading_zeros() as usize
        + 1;
    let id = data
        .get(at..at + id_length)
        .ok_or_else(invalid)?
        .iter()
        .fold(0u32, |id, &byte| id << 8 | u32::from(byte));
    let (size, size_length) = vint(data, at + id_length).ok_or_else(invalid)?;
    let start = at + id_length + size_length;
    let unknown = size == (1u64 << (7 * size_length)) - 1;
    let end = start as u64 + size;
    let body = if matches!(id, SEGMENT | CLUSTER) && (unknown || end > within.end as u64) {
        start..within.end
    } else if end <= within.end as u64 {
        start..end as usize
    } else {
        return Err(invalid());
    };
    Ok((id, body))
}

/// A variable-size integer with its length marker removed, and its length in bytes.
fn vint(data: &[u8], at: usize) -> Option<(u64, usize)> {
    let first = *data.get(at)?;
    if first == 0 {
        return None;
    }
    let length = first.leading_zeros() as usize + 1;
    let value = data
        .get(at + 1..at + length)?
        .iter()
        .fold(u64::from(first) & (0xFF >> length), |value, &byte| {
            value << 8 | u64::from(byte)
        });
    Some((value, length))
}

fn uint(body: &[u8]) -> u64 {
    body.iter()
        .take(8)
        .fold(0, |value, &byte| value << 8 | u64::from(byte))
}

/// The children of an element body, in order, until the first that does not parse.
fn children(data: &[u8], body: Range<usize>) -> impl Iterator<Item = (u32, Range<usize>)> + '_ {
    let mut at = body.start;
    std::iter::from_fn(move || {
        if at >= body.end {
            return None;
        }
        let (id, child) = element(data, at, &body).ok()?;
        at = child.end;
        Some((id, child))
    })
}

// shortcut: the audio codecs a home collection carries; extend from ffmpeg's
// `ff_mkv_codec_tags` when a film shows up with an empty codec.
fn audio_codec(track: &Track) -> Option<&'static str> {
    const TAGS: [(&str, &str); 10] = [
        ("A_AAC", "aac"),
        ("A_AC3", "ac3"),
        ("A_EAC3", "eac3"),
        ("A_DTS", "dts"),
        ("A_TRUEHD", "truehd"),
        ("A_OPUS", "opus"),
        ("A_VORBIS", "vorbis"),
        ("A_FLAC", "flac"),
        ("A_MPEG/L3", "mp3"),
        ("A_MPEG/L2", "mp2"),
    ];
    TAGS.iter()
        .find(|(tag, _)| track.codec_id.starts_with(tag))
        .map(|&(_, codec)| codec)
}

impl Matroska {
    pub fn read(path: &Path) -> Result<Matroska, Failed> {
        let file = File::open(path).map_err(|error| Failed(error.to_string()))?;
        // SAFETY: the map is only read; a film rewritten while it is read is garbage to any reader.
        let data = unsafe { Mmap::map(&file) }.map_err(|error| Failed(error.to_string()))?;
        let all = 0..data.len();
        let (_, ebml) = element(&data, 0, &all)?;
        let (id, segment) = element(&data, ebml.end, &all)?;
        if id != SEGMENT {
            return Err(invalid());
        }
        let (_, _, size) = header(&data, ebml.end).map_err(|_| invalid())?;
        let mut film = Matroska {
            data,
            timestamp_scale: 1_000_000,
            duration: None,
            tracks: Vec::new(),
            chapters: Vec::new(),
            marks: Vec::new(),
            segment_end: size.map(|size| segment.start as u64 + size),
            segment,
        };
        film.read_head()?;
        Ok(film)
    }

    /// The elements before the first cluster, then those the seek head names that were not there.
    fn read_head(&mut self) -> Result<(), Failed> {
        let data = &self.data[..];
        let mut seen = Vec::new();
        let mut seeks = Vec::new();
        let mut at = self.segment.start;
        while at < self.segment.end {
            let (id, body) = element(data, at, &self.segment)?;
            if id == CLUSTER {
                break;
            }
            if id == SEEK_HEAD {
                seeks.extend(
                    children(data, body.clone())
                        .filter(|(id, _)| *id == SEEK)
                        .map(|(_, seek)| {
                            let mut target = (0, 0);
                            for (id, field) in children(data, seek) {
                                match id {
                                    SEEK_ID => target.0 = uint(&data[field]) as u32,
                                    SEEK_POSITION => target.1 = uint(&data[field]),
                                    _ => {}
                                }
                            }
                            target
                        }),
                );
            }
            seen.push((id, body.clone()));
            at = body.end;
        }
        for (id, position) in seeks {
            if !matches!(id, INFO | TRACKS | CHAPTERS) || seen.iter().any(|(known, _)| *known == id)
            {
                continue;
            }
            let at = usize::try_from(position).map_err(|_| invalid())? + self.segment.start;
            // a seek head pointing nowhere is ignored by ffmpeg too
            if let Ok((found, body)) = element(data, at, &self.segment)
                && found == id
            {
                seen.push((id, body));
            }
        }
        for (id, body) in seen {
            match id {
                INFO => self.info(body),
                TRACKS => self.tracks(body),
                CHAPTERS => self.chapters(body),
                _ => {}
            }
        }
        Ok(())
    }

    fn info(&mut self, body: Range<usize>) {
        for (id, field) in children(&self.data, body) {
            let bytes = &self.data[field];
            match id {
                TIMESTAMP_SCALE => self.timestamp_scale = uint(bytes),
                DURATION => {
                    self.duration = match bytes.len() {
                        4 => Some(f32::from_be_bytes(bytes.try_into().unwrap()).into()),
                        8 => Some(f64::from_be_bytes(bytes.try_into().unwrap())),
                        _ => None,
                    }
                }
                _ => {}
            }
        }
    }

    fn tracks(&mut self, body: Range<usize>) {
        let data = &self.data[..];
        for (_, entry) in children(data, body).filter(|(id, _)| *id == TRACK_ENTRY) {
            let mut track = Track::default();
            for (id, field) in children(data, entry) {
                match id {
                    TRACK_NUMBER => track.number = uint(&data[field]),
                    TRACK_TYPE => track.kind = uint(&data[field]),
                    CODEC_ID => {
                        let name = String::from_utf8_lossy(&data[field]);
                        track.codec_id = name.trim_end_matches('\0').to_string();
                    }
                    CODEC_PRIVATE => track.codec_private = field,
                    DEFAULT_DURATION => track.default_duration = Some(uint(&data[field])),
                    CONTENT_ENCODINGS => track.encoded = true,
                    VIDEO => {
                        for (id, field) in children(data, field) {
                            match id {
                                PIXEL_WIDTH => track.width = Some(uint(&data[field]) as u32),
                                PIXEL_HEIGHT => track.height = Some(uint(&data[field]) as u32),
                                _ => {}
                            }
                        }
                    }
                    _ => {}
                }
            }
            self.tracks.push(track);
        }
    }

    fn chapters(&mut self, body: Range<usize>) {
        let data = &self.data[..];
        for (_, edition) in children(data, body).filter(|(id, _)| *id == EDITION_ENTRY) {
            for (_, atom) in children(data, edition).filter(|(id, _)| *id == CHAPTER_ATOM) {
                let mut chapter = (0, None);
                let mut title = None;
                for (id, field) in children(data, atom) {
                    match id {
                        CHAPTER_UID => chapter.0 = uint(&data[field]),
                        CHAPTER_TIME_START => chapter.1 = Some(uint(&data[field])),
                        CHAPTER_DISPLAY => {
                            let mut strings =
                                children(data, field).filter(|(id, _)| *id == CHAP_STRING);
                            title = title.or_else(|| strings.next().map(|(_, text)| text));
                        }
                        _ => {}
                    }
                }
                let title = title.map(|text| String::from_utf8_lossy(&data[text]).into_owned());
                self.marks.push((
                    chapter.1.unwrap_or(0) / 1_000_000,
                    title.unwrap_or_default(),
                ));
                self.chapters.push(chapter);
            }
        }
    }

    /// The streams ffprobe lists, one per track of a type it reads.
    pub fn streams(&self) -> Vec<Stream> {
        self.tracks
            .iter()
            .enumerate()
            .filter_map(|(index, track)| {
                let kind = match track.kind {
                    1 => Kind::Video,
                    2 => Kind::Audio,
                    0x11 => Kind::Subtitle,
                    _ => return None,
                };
                // shortcut: width and height come from the track header, not from decoding the
                // codec's own header as ffprobe does; they differ only for a lying muxer.
                // shortcut: an attached cover picture, which ffmpeg turns into a video stream
                // after the tracks, is left out; it changes no field while a video track exists.
                Some(Stream {
                    kind,
                    codec: match kind {
                        Kind::Video => self.video_codec(track),
                        Kind::Audio => audio_codec(track),
                        _ => None,
                    },
                    width: track.width.filter(|_| kind == Kind::Video),
                    height: track.height.filter(|_| kind == Kind::Video),
                    track: Some(index),
                    attached: false,
                })
            })
            .collect()
    }

    // shortcut: the video codecs a home collection carries; extend from ffmpeg's
    // `ff_mkv_codec_tags` when a film shows up with an empty codec.
    fn video_codec(&self, track: &Track) -> Option<&'static str> {
        const TAGS: [(&str, &str); 13] = [
            ("V_MPEG4/ISO/AVC", "h264"),
            ("V_MPEGH/ISO/HEVC", "hevc"),
            ("V_AV1", "av1"),
            ("V_VP8", "vp8"),
            ("V_VP9", "vp9"),
            ("V_MPEG4/ISO/ASP", "mpeg4"),
            ("V_MPEG4/ISO/SP", "mpeg4"),
            ("V_MPEG4/ISO/AP", "mpeg4"),
            ("V_MPEG4/MS/V3", "msmpeg4v3"),
            ("V_MPEG2", "mpeg2video"),
            ("V_MPEG1", "mpeg1video"),
            ("V_MJPEG", "mjpeg"),
            ("V_THEORA", "theora"),
        ];
        if track.codec_id == "V_MS/VFW/FOURCC" {
            // BITMAPINFOHEADER: the compression fourcc sits at byte 16
            let private = &self.data[track.codec_private.clone()];
            return match private.get(16..20)? {
                b"XVID" | b"xvid" | b"DIVX" | b"divx" | b"DX50" | b"FMP4" | b"MP4V" => {
                    Some("mpeg4")
                }
                b"H264" | b"h264" | b"AVC1" | b"avc1" | b"X264" | b"x264" => Some("h264"),
                b"DIV3" | b"div3" | b"MP43" => Some("msmpeg4v3"),
                _ => None,
            };
        }
        // ffmpeg compares only as many characters as its tag has
        TAGS.iter()
            .find(|(tag, _)| track.codec_id.starts_with(tag))
            .map(|&(_, codec)| codec)
    }

    /// The chapters ffmpeg makes: atoms with a start and a UID, each starting after the last one
    /// taken, unless that one started at zero.
    fn chapter_count(&self) -> usize {
        let mut last = 0;
        let mut count = 0;
        for &(uid, start) in &self.chapters {
            let Some(start) = start else { continue };
            if uid != 0 && (last == 0 || start > last) {
                count += 1;
                last = start;
            }
        }
        count
    }

    pub fn probe(&self) -> Result<Probe, Failed> {
        // ffmpeg's `duration * time_scale * 1000 / AV_TIME_BASE` in doubles, cut to whole
        // microseconds; a duration of zero counts as none
        let micros = self
            .duration
            .filter(|&duration| duration > 0.0)
            .map(|duration| {
                (duration * self.timestamp_scale as f64 * 1000.0 / 1_000_000.0) as u128
            });
        Probe::of(
            micros.and_then(whole_seconds),
            &self.streams(),
            self.chapter_count(),
        )
    }
}

/// Cues, tags and attachments besides the elements read here: the top-level elements, which end
/// a cluster of unknown size and which ffmpeg looks for to find its way again after damage.
const LEVEL_1: [u32; 8] = [
    SEEK_HEAD,
    INFO,
    TRACKS,
    CHAPTERS,
    CLUSTER,
    0x1C53_BB6B,
    0x1254_C367,
    0x1941_A469,
];

/// How ffmpeg's matroska demuxer names itself in front of a complaint, its address dropped.
const DEMUXER: &str = "[matroska,webm] ";

/// Why the walk through the clusters stopped: what ffmpeg says there, if anything.
type Broken = Option<String>;

fn said(text: String) -> Broken {
    Some(format!("{DEMUXER}{text}"))
}

/// The ID, where the body starts and the size of the element at `at`, as ffmpeg's
/// `ebml_read_num` reads them; `None` for a size of all ones, which means unknown.
fn header(data: &[u8], at: usize) -> Result<(u32, usize, Option<u64>), Broken> {
    let mut at = at;
    let mut number = |max: usize| -> Result<(u64, usize), Broken> {
        let first = *data
            .get(at)
            .ok_or_else(|| said("File ended prematurely".to_string()))?;
        let length = first.leading_zeros() as usize + 1;
        if first == 0 {
            return Err(said(format!(
                "0x00 at pos {at} (0x{at:x}) invalid as first byte of an EBML number"
            )));
        }
        if length > max {
            return Err(said(format!(
                "Length {length} indicated by an EBML number's first byte 0x{first:02x} at pos \
                 {at} (0x{at:x}) exceeds max length {max}."
            )));
        }
        let bytes = data
            .get(at..at + length)
            .ok_or_else(|| said("File ended prematurely".to_string()))?;
        let value = bytes
            .iter()
            .fold(0, |value, &byte| value << 8 | u64::from(byte));
        at += length;
        Ok((value, length))
    };
    let (id, _) = number(4)?;
    let (size, length) = number(8)?;
    let size = size & ((1 << (7 * length)) - 1);
    let unknown = size == (1 << (7 * length)) - 1;
    Ok((id as u32, at, (!unknown).then_some(size)))
}

impl Matroska {
    /// Every frame of every track, by track index as in `tracks`, each in file order, and what
    /// ffmpeg's demuxer says where the clusters are broken. Past a break it reads on from the next
    /// top-level element, as ffmpeg's `matroska_resync` finds it.
    pub fn frames(&self, stop: &Stop) -> (Vec<Vec<Frame>>, Vec<String>) {
        let data = &self.data[..];
        let mut frames: Vec<Vec<Frame>> = self.tracks.iter().map(|_| Vec::new()).collect();
        let mut complaints = Vec::new();
        let mut segment_end = self.segment_end;
        let mut at = self.segment.start;
        // ffmpeg looks again from the last element that passed its checks, so an element that
        // failed only for its parent is read once more inside a segment of unknown size
        let mut good = at;
        let mut failed = None;
        while !stop() {
            let walked = match segment_end {
                _ if at >= data.len() => match segment_end {
                    Some(end) if end > data.len() as u64 => Err(said(format!(
                        "File ended prematurely at pos. {at} (0x{at:x})"
                    ))),
                    _ => break,
                },
                Some(end) if at as u64 >= end => {
                    Err(said("File extends beyond end of segment.".to_string()))
                }
                _ => self.top_level(at, segment_end, &mut good, &mut frames),
            };
            match walked {
                Ok(next) => at = next,
                Err(broken) => {
                    complaints.extend(broken);
                    // ffmpeg treats the segment as of unknown size from here
                    segment_end = None;
                    let from = if failed == Some(at) { at + 1 } else { good + 1 };
                    failed = Some(at);
                    let found = data
                        .get(from..)
                        .unwrap_or_default()
                        .windows(4)
                        .enumerate()
                        .position(|(count, id)| {
                            LEVEL_1.contains(&u32::from_be_bytes(id.try_into().unwrap()))
                                || (count % (1 << 20) == 0 && stop())
                        });
                    match found {
                        Some(found) => at = from + found,
                        None => break,
                    }
                }
            }
        }
        (frames, complaints)
    }

    /// Reads the top-level element at `at`, the frames of a cluster; where the next one starts.
    fn top_level(
        &self,
        at: usize,
        segment_end: Option<u64>,
        good: &mut usize,
        frames: &mut [Vec<Frame>],
    ) -> Result<usize, Broken> {
        let (id, body, end) = self.child(at, segment_end)?;
        *good = at;
        if id == CLUSTER {
            return self.cluster(body, end, frames);
        }
        let Some(end) = end else {
            // shortcut: only a cluster is read to the next top-level element; ffmpeg tries any
            return Err(None);
        };
        let size = end - body as u64;
        if end > self.data.len() as u64 {
            // ffmpeg's `ffio_limit` says this without naming the demuxer
            let left = self.data.len() - body;
            return Err(Some(format!(
                "Truncating packet of size {size} to {}",
                left.max(1)
            )));
        }
        Ok(end as usize)
    }

    /// The element at `at` inside a parent ending at `parent_end` (`None` for unknown): its ID,
    /// where its body starts and where it ends, if known. A child running past its parent is
    /// damage, as is one of unknown size in a parent that has one.
    fn child(
        &self,
        at: usize,
        parent_end: Option<u64>,
    ) -> Result<(u32, usize, Option<u64>), Broken> {
        let (id, body, size) = header(&self.data, at)?;
        let end = size.map(|size| body as u64 + size);
        match (end, parent_end) {
            (Some(end), Some(parent_end)) if end > parent_end => Err(said(format!(
                "Element at 0x{at:x} ending at 0x{end:x} exceeds containing master element \
                 ending at 0x{parent_end:x}"
            ))),
            (None, Some(_)) => Err(said(format!(
                "Unknown-sized element at 0x{at:x} inside parent with finite size"
            ))),
            _ => Ok((id, body, end)),
        }
    }

    /// The frames of the cluster whose body starts at `at` and ends at `end`, if known; where
    /// the next top-level element starts.
    fn cluster(
        &self,
        mut at: usize,
        end: Option<u64>,
        frames: &mut [Vec<Frame>],
    ) -> Result<usize, Broken> {
        const TIMESTAMP: u32 = 0xE7;
        const SIMPLE_BLOCK: u32 = 0xA3;
        const BLOCK_GROUP: u32 = 0xA0;
        const BLOCK: u32 = 0xA1;
        const REFERENCE_BLOCK: u32 = 0xFB;
        let data = &self.data[..];
        let mut time = 0i64;
        loop {
            if end == Some(at as u64) {
                return Ok(at);
            }
            if at >= data.len() {
                return match end {
                    Some(_) => Err(said(format!(
                        "File ended prematurely at pos. {at} (0x{at:x})"
                    ))),
                    None => Ok(at),
                };
            }
            let (id, body, child_end) = self.child(at, end)?;
            // a cluster of unknown size ends where the next top-level element begins
            if end.is_none() && LEVEL_1.contains(&id) {
                return Ok(at);
            }
            let Some(child_end) = child_end else {
                return Err(said(format!(
                    "Element with ID 0x{id:X} at pos. 0x{at:x} has unknown length, yet the \
                     length of an element of its type must be known."
                )));
            };
            if child_end > data.len() as u64 {
                return Err(said("File ended prematurely".to_string()));
            }
            let child = body..child_end as usize;
            match id {
                TIMESTAMP => time = uint(&data[child.clone()]) as i64,
                SIMPLE_BLOCK => self.block(child.clone(), time, None, frames)?,
                BLOCK_GROUP => {
                    let mut block = None;
                    let mut referenced = false;
                    let mut inner = child.start;
                    while inner < child.end {
                        let (id, field, field_end) = self.child(inner, Some(child.end as u64))?;
                        // a size in bounds of its group is known
                        let field_end = field_end.unwrap_or_default() as usize;
                        match id {
                            BLOCK => block = Some(field..field_end),
                            REFERENCE_BLOCK => referenced = true,
                            _ => {}
                        }
                        inner = field_end;
                    }
                    if let Some(block) = block {
                        self.block(block, time, Some(!referenced), frames)?;
                    }
                }
                _ => {}
            }
            at = child.end;
        }
    }

    /// The frames of a block; `keyframe` is `None` for a SimpleBlock, which says so in its flags.
    fn block(
        &self,
        body: Range<usize>,
        cluster_time: i64,
        keyframe: Option<bool>,
        frames: &mut [Vec<Frame>],
    ) -> Result<(), Broken> {
        let data = &self.data[..];
        let (number, length) = vint(data, body.start)
            .filter(|(_, length)| body.start + length <= body.end)
            .ok_or(None)?;
        let at = body.start + length;
        let header = data
            .get(at..at + 3)
            .filter(|_| at + 3 <= body.end)
            .ok_or(None)?;
        let time = cluster_time + i64::from(i16::from_be_bytes([header[0], header[1]]));
        let flags = header[2];
        let keyframe = keyframe.unwrap_or(flags & 0x80 != 0);
        let Some(index) = self.tracks.iter().position(|track| track.number == number) else {
            return Err(said(format!("Invalid track number {number}")));
        };
        let sizes = laces(data, at + 3..body.end, flags).map_err(|_| None)?;
        let step = self.tracks[index]
            .default_duration
            .filter(|_| self.timestamp_scale > 0)
            .map(|nanos| (nanos / self.timestamp_scale) as i64);
        let mut offset = (body.end - sizes.iter().sum::<usize>()) as u64;
        for (lace, &size) in sizes.iter().enumerate() {
            let pts = match (lace, step) {
                (0, _) => Some(time),
                (_, Some(step)) => Some(time + step * lace as i64),
                _ => None,
            };
            frames[index].push(Frame {
                offset,
                size: size as u32,
                pts,
                keyframe,
            });
            offset += size as u64;
        }
        Ok(())
    }
}

/// The sizes of the frames laced into a block, from the lacing bits of its flags; `body` starts
/// after the flags.
fn laces(data: &[u8], body: Range<usize>, flags: u8) -> Result<Vec<usize>, Failed> {
    let lacing = flags >> 1 & 3;
    if lacing == 0 {
        return Ok(vec![body.len()]);
    }
    let count = usize::from(
        *data
            .get(body.start)
            .filter(|_| !body.is_empty())
            .ok_or_else(invalid)?,
    ) + 1;
    let mut at = body.start + 1;
    let mut sizes = Vec::with_capacity(count);
    match lacing {
        // Xiph: each size as a run of 255s and the byte that ends it
        1 => {
            for _ in 1..count {
                let mut size = 0;
                loop {
                    let byte = *data.get(at).filter(|_| at < body.end).ok_or_else(invalid)?;
                    at += 1;
                    size += usize::from(byte);
                    if byte != 255 {
                        break;
                    }
                }
                sizes.push(size);
            }
        }
        // fixed: all frames alike
        2 => {
            let size = (body.end - at) / count;
            if size * count != body.end - at {
                return Err(invalid());
            }
            return Ok(vec![size; count]);
        }
        // EBML: the first size, then signed differences to the one before
        _ => {
            let (first, length) = vint(data, at).ok_or_else(invalid)?;
            at += length;
            let mut size = first as i64;
            sizes.push(first as usize);
            for _ in 2..count {
                let (raw, length) = vint(data, at).ok_or_else(invalid)?;
                at += length;
                size += raw as i64 - ((1i64 << (7 * length - 1)) - 1);
                sizes.push(usize::try_from(size).map_err(|_| invalid())?);
            }
        }
    }
    let laced: usize = sizes.iter().sum();
    let last = (body.end.checked_sub(at))
        .and_then(|rest| rest.checked_sub(laced))
        .ok_or_else(invalid)?;
    sizes.push(last);
    Ok(sizes)
}

const CRC_32: u32 = 0xBF;
const VOID: u32 = 0xEC;
const EDITION_FLAG_DEFAULT: u32 = 0x45DB;
const CHAPTER_TIME_END: u32 = 0x92;
const CHAPTER_DISPLAY: u32 = 0x80;
const CHAP_STRING: u32 = 0x85;
const CHAP_LANGUAGE: u32 = 0x437C;

/// The most a size of this many bytes holds; all ones means unknown.
fn largest(width: usize) -> u64 {
    (1u64 << (7 * width)) - 2
}

/// A size as a variable-size integer this many bytes wide.
fn sized(size: u64, width: usize) -> Vec<u8> {
    let marked = size | 1u64 << (7 * width);
    marked.to_be_bytes()[8 - width..].to_vec()
}

/// An element in the shortest form: its ID as written, the body's size, the body.
fn ebml(id: u32, body: &[u8]) -> Vec<u8> {
    let width = (1..=8)
        .find(|&w| body.len() as u64 <= largest(w))
        .unwrap_or(8);
    let mut out: Vec<u8> = id
        .to_be_bytes()
        .into_iter()
        .skip_while(|&b| b == 0)
        .collect();
    out.extend(sized(body.len() as u64, width));
    out.extend(body);
    out
}

/// An unsigned integer in as few bytes as it takes, one at least.
fn unsigned(value: u64) -> Vec<u8> {
    let bytes = value.to_be_bytes();
    let skip = (value.leading_zeros() as usize / 8).min(7);
    bytes[skip..].to_vec()
}

/// The `Chapters` element as ffmpeg's matroska muxer writes it, times in nanoseconds.
fn chapters_element(chapters: &[Chapter]) -> Vec<u8> {
    let mut edition = ebml(EDITION_FLAG_DEFAULT, &[1]);
    for (index, chapter) in chapters.iter().enumerate() {
        let display = [
            ebml(CHAP_STRING, chapter.title.as_bytes()),
            ebml(CHAP_LANGUAGE, b"und"),
        ]
        .concat();
        let atom = [
            ebml(CHAPTER_UID, &unsigned(index as u64 + 1)),
            ebml(CHAPTER_TIME_START, &unsigned(chapter.start * 1_000_000)),
            ebml(CHAPTER_TIME_END, &unsigned(chapter.end * 1_000_000)),
            ebml(CHAPTER_DISPLAY, &display),
        ]
        .concat();
        edition.extend(ebml(CHAPTER_ATOM, &atom));
    }
    ebml(CHAPTERS, &ebml(EDITION_ENTRY, &edition))
}

/// What a film gets told when its seek head has no room for one more entry.
const NO_ROOM: &str = "no room in the seek head for the chapters";

/// The copy of this film with these chapters: the `Chapters` element goes behind the last
/// element of the segment, where nothing moves for it, and the seek head names it in the room
/// the `Void` behind it keeps free, as ffmpeg and mkvmerge both leave it.
pub fn chaptered(path: &Path, chapters: &[Chapter]) -> Result<Vec<Piece>, Failed> {
    let film = Matroska::read(path)?;
    let data = &film.data[..];
    let segment = film.segment.clone();
    let (_, header) = element(data, 0, &(0..data.len()))?;
    let size_at = header.end + 4;
    let (size, size_width) = vint(data, size_at).ok_or_else(invalid)?;

    let mut at = segment.start;
    let seek_head = loop {
        if at >= segment.end {
            return Err(Failed(NO_ROOM.into()));
        }
        let (id, body) = element(data, at, &segment)?;
        match id {
            SEEK_HEAD => break (at, body),
            CLUSTER => return Err(Failed(NO_ROOM.into())),
            _ => at = body.end,
        }
    };
    let (void, void_body) = element(data, seek_head.1.end, &segment)?;
    if void != VOID {
        return Err(Failed(NO_ROOM.into()));
    }
    let room = void_body.end - seek_head.0;

    // A CRC would no longer match, and ffmpeg checks none unless asked; an old entry for the
    // chapters would point at none.
    let mut entries = Vec::new();
    for (id, body) in children(data, seek_head.1.clone()) {
        let names_chapters = children(data, body.clone())
            .any(|(field, value)| field == SEEK_ID && uint(&data[value]) == u64::from(CHAPTERS));
        if id != CRC_32 && !(id == SEEK && names_chapters) {
            entries.extend(ebml(id, &data[body]));
        }
    }
    let position = (segment.end - segment.start) as u64;
    let seek = [
        ebml(SEEK_ID, &CHAPTERS.to_be_bytes()),
        ebml(SEEK_POSITION, &unsigned(position)),
    ]
    .concat();
    entries.extend(ebml(SEEK, &seek));
    let mut width = (1..=8)
        .find(|&w| entries.len() as u64 <= largest(w))
        .unwrap_or(8);
    let mut used = 4 + width + entries.len();
    // A Void takes two bytes at least: one byte left over goes into a wider size instead.
    if room == used + 1 {
        width += 1;
        used += 1;
    }
    if used > room || width > 8 {
        return Err(Failed(NO_ROOM.into()));
    }
    let left = room - used;
    let mut head = data[..size_at].to_vec();
    let added = chapters_element(chapters);
    if size == (1u64 << (7 * size_width)) - 1 {
        head.extend(&data[size_at..segment.start]);
    } else {
        let grown = size + added.len() as u64;
        if grown > largest(size_width) {
            return Err(Failed(
                "the segment size cannot grow by the chapters".into(),
            ));
        }
        head.extend(sized(grown, size_width));
    }
    head.extend(&data[segment.start..seek_head.0]);
    head.extend(SEEK_HEAD.to_be_bytes());
    head.extend(sized(entries.len() as u64, width));
    head.extend(entries);
    match left {
        0 => {}
        2..=128 => head.extend([0xEC, 0x80 | (left - 2) as u8]),
        _ => head.extend([&[0xEC][..], &sized(left as u64 - 9, 8)].concat()),
    }
    // the rest of the Void, so everything behind it stays where it was
    head.resize(void_body.end, 0);
    let end = data.len() as u64;
    Ok(vec![
        Piece::Bytes(head),
        Piece::Copy(void_body.end as u64..segment.end as u64),
        Piece::Bytes(added),
        Piece::Copy(segment.end as u64..end),
    ])
}

/// The same chapters in the film itself, as steps a reader can be stopped between. ffmpeg 6.1
/// warns about bytes behind a segment of known size (`File extends beyond end of segment`,
/// `matroska_parse_cluster` in `libavformat/matroskadec.c`) and about a segment reaching past
/// the end of the file (`File ended prematurely`). So the segment first has its size marked
/// unknown, which reaches to the end of the file; then the `Chapters` element is appended; then
/// the bytes from the segment size to the end of the `Void` are written over in one go, the
/// grown size and the seek head entry. The segment must end with the file.
pub fn chaptered_in_place(path: &Path, chapters: &[Chapter]) -> Result<Change, Failed> {
    let pieces = chaptered(path, chapters)?;
    let length = std::fs::metadata(path)
        .map_err(|error| Failed(error.to_string()))?
        .len();
    let [
        Piece::Bytes(head),
        Piece::Copy(_),
        Piece::Bytes(added),
        Piece::Copy(rest),
    ] = &pieces[..]
    else {
        return Err(invalid());
    };
    if !rest.is_empty() {
        return Err(Failed("something follows the segment".into()));
    }
    let film = Matroska::read(path)?;
    let data = &film.data[..];
    let old = &data[..head.len()];
    let mut steps = Vec::new();
    let (_, header) = element(data, 0, &(0..data.len()))?;
    let size_at = header.end + 4;
    let (size, width) = vint(data, size_at).ok_or_else(invalid)?;
    let unknown = (1u64 << (7 * width)) - 1;
    if size != unknown {
        steps.push((size_at as u64, sized(unknown, width)));
    }
    steps.push((length, added.clone()));
    // the write starts at the size at the latest, which no longer reads as it did
    let first = head.iter().zip(old).position(|(new, was)| new != was);
    let first = first.map(|first| {
        if size == unknown {
            first
        } else {
            first.min(size_at)
        }
    });
    let last = head.iter().zip(old).rposition(|(new, was)| new != was);
    if let (Some(first), Some(last)) = (first, last) {
        steps.push((first as u64, head[first..=last].to_vec()));
    }
    Ok(Change { length, steps })
}

#[cfg(test)]
mod tests {
    use super::*;

    const DATA: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data");
    const CHAPTERED: &str = "one-second-with-chapters.mkv";

    fn film(name: &str) -> std::path::PathBuf {
        Path::new(DATA).join(name)
    }

    fn written(name: &str, bytes: &[u8]) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!("reel-mkv-{}-{name}", std::process::id()));
        std::fs::write(&path, bytes).unwrap();
        path
    }

    fn find(bytes: &[u8], wanted: &[u8]) -> usize {
        bytes
            .windows(wanted.len())
            .position(|w| w == wanted)
            .unwrap()
    }

    fn probed(name: &str, bytes: &[u8]) -> Result<Probe, Failed> {
        let path = written(name, bytes);
        let outcome = probe(&path);
        std::fs::remove_file(&path).unwrap();
        outcome
    }

    /// The chaptered film with the starts of its two chapters, one byte and four, set anew.
    fn with_starts(first: u8, second: u32) -> Vec<u8> {
        let mut bytes = std::fs::read(film(CHAPTERED)).unwrap();
        let one = find(&bytes, &[0x73, 0xC4, 0x81, 0x01, 0x91, 0x81]) + 6;
        bytes[one] = first;
        let two = find(&bytes, &[0x73, 0xC4, 0x81, 0x02, 0x91, 0x84]) + 6;
        bytes[two..two + 4].copy_from_slice(&second.to_be_bytes());
        bytes
    }

    // Measured once with ffprobe 6.1.1 (`-show_format -show_streams -show_chapters`).
    #[test]
    fn the_test_films_probe_as_ffprobe_measured_them() {
        assert_eq!(
            probe(&film("one-second-of-motion.mkv")),
            Ok(Probe {
                duration: Some(1),
                picture: Some((Some("hevc"), Some(320), Some(180))),
                audio: 0,
                subtitles: 0,
                chapters: 0,
            })
        );
        // ffprobe: duration=1.021000
        assert_eq!(
            probe(&film(CHAPTERED)),
            Ok(Probe {
                duration: Some(1),
                picture: Some((Some("h264"), Some(128), Some(72))),
                audio: 1,
                subtitles: 1,
                chapters: 2,
            })
        );
    }

    // Each edited film was measured once with `ffprobe -show_chapters`.
    #[test]
    fn chapters_count_as_ffmpeg_takes_them() {
        let chapters = |bytes: &[u8]| probed("chapters.mkv", bytes).unwrap().chapters;
        // both at zero: the one before started at zero, so the next one counts
        assert_eq!(chapters(&with_starts(0, 0)), 2);
        // a chapter starting before the one taken last, or with it, is dropped
        assert_eq!(chapters(&with_starts(5, 0)), 1);
        assert_eq!(chapters(&with_starts(5, 5)), 1);
        assert_eq!(chapters(&with_starts(5, 6)), 2);

        let original = std::fs::read(film(CHAPTERED)).unwrap();
        let first = find(&original, &[0x73, 0xC4, 0x81, 0x01, 0x91]);
        let mut without_uid = original.clone();
        without_uid[first + 3] = 0;
        assert_eq!(chapters(&without_uid), 1);
        let mut without_start = original.clone();
        // ChapterTimeStart renamed to Void
        without_start[first + 4] = 0xEC;
        assert_eq!(chapters(&without_start), 1);
    }

    #[test]
    fn chapters_behind_the_clusters_are_found_through_the_seek_head() {
        let mut bytes = std::fs::read(film(CHAPTERED)).unwrap();
        // the seek head names the chapters first; the element itself is the last mention
        let at = bytes
            .windows(4)
            .rposition(|w| w == CHAPTERS.to_be_bytes())
            .unwrap();
        let (_, body) = element(&bytes, at, &(0..bytes.len())).unwrap();
        let chapters = bytes[at..body.end].to_vec();
        // a Void element of the same length takes the place of the chapters
        bytes[at] = 0xEC;
        bytes[at + 1] = 0x80 | (chapters.len() - 2) as u8;
        bytes[at + 2..body.end].fill(0);
        // the segment's payload starts after its 8-byte size at 44
        let position = (bytes.len() - 52) as u16;
        let seek = find(&bytes, &[0x10, 0x43, 0xA7, 0x70, 0x53, 0xAC, 0x82]) + 7;
        bytes[seek..seek + 2].copy_from_slice(&position.to_be_bytes());
        let size = u64::from_be_bytes(bytes[44..52].try_into().unwrap()) + chapters.len() as u64;
        bytes[44..52].copy_from_slice(&size.to_be_bytes());
        bytes[44] = 0x01;
        bytes.extend_from_slice(&chapters);
        // measured once with ffprobe: 2 chapters
        assert_eq!(probed("moved.mkv", &bytes).unwrap().chapters, 2);
    }

    #[test]
    fn a_file_that_is_no_matroska_fails_with_the_ffprobe_message() {
        let whole = std::fs::read(film(CHAPTERED)).unwrap();
        for (name, bytes) in [("header-only.mkv", &whole[..40]), ("cut.mkv", &whole[..60])] {
            assert_eq!(probed(name, bytes), Err(invalid()), "{name}");
        }
        // cut inside the first cluster, the head is all there
        assert!(probed("cut-late.mkv", &whole[..2000]).is_ok());
    }

    // Measured once with `ffprobe -show_packets`: (pts, size, pos, keyframe); pos is where the
    // block starts, four bytes before its frame.
    const VIDEO_PACKETS: [(i64, u32, u64, bool); 25] = [
        (21, 1615, 1014, true),
        (181, 267, 2636, false),
        (101, 118, 3136, false),
        (61, 95, 3881, false),
        (141, 72, 4471, false),
        (341, 307, 5079, false),
        (261, 142, 5925, false),
        (221, 79, 6547, false),
        (301, 79, 7212, false),
        (501, 405, 7828, false),
        (421, 100, 8487, false),
        (381, 90, 9074, false),
        (461, 138, 9779, false),
        (661, 431, 10400, false),
        (581, 152, 11379, false),
        (541, 78, 12024, false),
        (621, 101, 12632, false),
        (821, 403, 13368, false),
        (741, 174, 14013, false),
        (701, 141, 14714, false),
        (781, 113, 15372, false),
        (981, 399, 16055, false),
        (901, 200, 16948, false),
        (861, 169, 17691, false),
        (941, 138, 18466, false),
    ];

    #[test]
    fn frames_match_the_packets_ffprobe_measured() {
        let film = Matroska::read(&film(CHAPTERED)).unwrap();
        let frames = film.frames(&|| false).0;
        let video: Vec<_> = VIDEO_PACKETS
            .iter()
            .map(|&(pts, size, position, keyframe)| Frame {
                offset: position + 4,
                size,
                pts: Some(pts),
                keyframe,
            })
            .collect();
        assert_eq!(frames[0], video);
        assert_eq!((frames[1].len(), frames[2].len()), (48, 1));
        assert_eq!(film.timestamp_scale, 1_000_000);
        assert_eq!(film.tracks[0].codec_id, "V_MPEG4/ISO/AVC");
        // the avcC record starts with its version, then profile 100 of x264's default
        assert_eq!(
            film.data[film.tracks[0].codec_private.clone()][..2],
            [1, 100]
        );
    }

    #[test]
    fn a_cluster_of_unknown_size_ends_at_the_next_top_level_element() {
        let mut bytes = std::fs::read(film(CHAPTERED)).unwrap();
        let cluster = find(&bytes, &CLUSTER.to_be_bytes());
        // its three-byte size, all ones
        bytes[cluster + 4..cluster + 7].copy_from_slice(&[0x3F, 0xFF, 0xFF]);
        let path = written("unknown.mkv", &bytes);
        let frames = Matroska::read(&path).unwrap().frames(&|| false).0;
        std::fs::remove_file(&path).unwrap();
        // measured once with ffprobe: the same 25, 48 and 1 packets
        let counts: Vec<_> = frames.iter().map(Vec::len).collect();
        assert_eq!(counts, [25, 48, 1]);
    }

    #[test]
    fn laced_frames_are_split_by_each_kind_of_lacing() {
        // Xiph: three frames of 300, 2 and the rest
        let xiph = [2, 255, 45, 2];
        let mut body = xiph.to_vec();
        body.extend(std::iter::repeat_n(0, 300 + 2 + 4));
        assert_eq!(laces(&body, 0..body.len(), 0x02).unwrap(), [300, 2, 4]);
        // fixed: two frames sharing six bytes
        let fixed = [1, 0, 0, 0, 0, 0, 0];
        assert_eq!(laces(&fixed, 0..fixed.len(), 0x04).unwrap(), [3, 3]);
        // EBML: 5, then 5 - 2, then the rest
        let mut ebml = vec![2, 0x85, 0xBF - 2];
        ebml.extend([0; 5 + 3 + 1]);
        assert_eq!(laces(&ebml, 0..ebml.len(), 0x06).unwrap(), [5, 3, 1]);
        // sizes longer than the block
        assert_eq!(laces(&[1, 9, 0], 0..3, 0x02), Err(invalid()));
    }

    fn two_chapters() -> Vec<Chapter> {
        (0..2)
            .map(|index| Chapter {
                start: index * 500,
                end: index * 500 + 500,
                title: format!("Chapter {}", index + 1),
            })
            .collect()
    }

    /// The bytes of every frame, track by track.
    fn frame_bytes(path: &Path) -> Vec<Vec<Vec<u8>>> {
        let film = Matroska::read(path).unwrap();
        film.frames(&|| false)
            .0
            .iter()
            .map(|frames| {
                frames
                    .iter()
                    .map(|frame| {
                        let at = frame.offset as usize;
                        film.data[at..at + frame.size as usize].to_vec()
                    })
                    .collect()
            })
            .collect()
    }

    fn copied(name: &str, bytes: &[u8]) -> Result<std::path::PathBuf, Failed> {
        let original = written(name, bytes);
        let copy = original.with_extension("copy.mkv");
        let pieces = chaptered(&original, &two_chapters());
        if let Ok(pieces) = &pieces {
            crate::copies::write_pieces(&original, &copy, pieces).unwrap();
        }
        std::fs::remove_file(&original).unwrap();
        pieces.map(|_| copy)
    }

    // The copy was read once with ffprobe 6.1.1: two chapters 0-0.5 s and 0.5-1 s titled
    // `Chapter 1` and `Chapter 2`, the hevc stream and its duration as in the film.
    #[test]
    fn the_chapters_go_behind_the_segment_and_the_seek_head_names_them() {
        let original = film("one-second-of-motion.mkv");
        let copy = copied("motion.mkv", &std::fs::read(&original).unwrap()).unwrap();

        let probed = probe(&copy).unwrap();
        assert_eq!(probed.chapters, 2);
        assert_eq!(probed.duration, probe(&original).unwrap().duration);
        assert_eq!(frame_bytes(&copy), frame_bytes(&original));
        let added = chapters_element(&two_chapters());
        let bytes = std::fs::read(&copy).unwrap();
        assert!(bytes.ends_with(&added));
        // nothing before the chapters moved
        let length = std::fs::metadata(&original).unwrap().len() as usize;
        assert_eq!(bytes.len(), length + added.len());
        std::fs::remove_file(&copy).unwrap();
    }

    #[test]
    fn a_seek_head_without_a_void_behind_it_has_no_room() {
        let mut bytes = std::fs::read(film("one-second-of-motion.mkv")).unwrap();
        // the Void behind the seek head at 121 becomes an element nobody knows
        assert_eq!(bytes[121], 0xEC);
        bytes[121] = 0xEA;
        assert_eq!(copied("no-void.mkv", &bytes), Err(Failed(NO_ROOM.into())));
    }

    #[test]
    fn one_byte_left_over_goes_into_a_wider_seek_head_size() {
        let mut bytes = std::fs::read(film("one-second-of-motion.mkv")).unwrap();
        // The seek head at 52 takes 4 + 1 + 58 bytes without its CRC, the new entry 15: a Void
        // of 10 leaves one byte, the rest of the old Void stays a Void of its own.
        bytes[121..131].copy_from_slice(&[0xEC, 0x88, 0, 0, 0, 0, 0, 0, 0, 0]);
        bytes[131..133].copy_from_slice(&[0xEC, 0x80 | 80]);
        let copy = copied("one-left.mkv", &bytes).unwrap();
        let written = std::fs::read(&copy).unwrap();
        assert_eq!(&written[52..58], &[0x11, 0x4D, 0x9B, 0x74, 0x40, 73]);
        assert_eq!(&written[131..133], &[0xEC, 0x80 | 80]);
        assert_eq!(probe(&copy).unwrap().chapters, 2);
        std::fs::remove_file(&copy).unwrap();
    }
}

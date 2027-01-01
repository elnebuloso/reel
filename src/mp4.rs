// SPDX-License-Identifier: LGPL-2.1-or-later
//
// Derived from FFmpeg 6.1.1, rewritten in Rust and changed for reel in 2026. From:
//   libavformat/mov.c
//
// Copyright (c) 2001 Fabrice Bellard
// Copyright (c) 2009 Baptiste Coudurier <baptiste dot coudurier at gmail dot com>

//! MP4 the way ffprobe reads it, from nothing but the `moov` box.
//!
//! The top level is walked by box headers alone, so the media data is never touched; `moov` is
//! read in one piece and kept as it is. Tracks remember where their boxes sit inside it, which
//! leaves the sample tables for whoever iterates the samples.

use std::fs::File;
use std::ops::Range;
use std::os::unix::fs::FileExt;
use std::path::Path;

use crate::chapters::Chapter;
use crate::copies::Piece;
use crate::undo::Change;
use crate::yaml::Value;

/// The version of the `facts` measurement.
pub const VERSION: i64 = 1;

/// What ffprobe says, after its file name prefix, for anything its mov demuxer cannot open.
const INVALID: &str = "Invalid data found when processing input";

/// The file did not answer: a finding about the video, carried into the `facts` entry as `error`.
#[derive(Debug, PartialEq)]
pub struct Failed(pub String);

pub fn invalid() -> Failed {
    Failed(INVALID.to_string())
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    Video,
    Audio,
    Subtitle,
    Data,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Video => "video",
            Kind::Audio => "audio",
            Kind::Subtitle => "subtitle",
            Kind::Data => "data",
        }
    }
}

/// One stream as ffprobe lists it: a track, or a cover picture from the iTunes metadata.
#[derive(Debug, PartialEq)]
pub struct Stream {
    pub kind: Kind,
    /// ffprobe's `codec_name`; `None` where ffprobe has none either.
    pub codec: Option<&'static str>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    /// The track behind the stream; a cover has none.
    pub track: Option<usize>,
    /// Pictures beside the film, not the film: a cover, or the pictures of a chapter list.
    pub attached: bool,
}

#[derive(Debug, Default)]
pub struct Track {
    pub id: u32,
    pub handler: [u8; 4],
    pub timescale: u32,
    /// Track IDs this track names as its chapter list in `tref`/`chap`.
    chapter_tracks: Vec<u32>,
    /// The first sample entry in `stsd`, header included: fourcc, then `avcC`/`hvcC`/`esds` inside.
    pub sample_entry: Option<Range<usize>>,
    stts: Option<Range<usize>>,
    ctts: Option<Range<usize>>,
    stss: Option<Range<usize>>,
    stsz: Option<Range<usize>>,
    stsc: Option<Range<usize>>,
    stco: Option<Range<usize>>,
    co64: Option<Range<usize>>,
}

#[derive(Debug)]
pub struct Movie {
    /// Where `moov` starts in the file, header included.
    pub moov_offset: u64,
    /// The whole `moov` box, header included; all ranges point into it.
    pub moov: Vec<u8>,
    timescale: u32,
    duration: u64,
    pub tracks: Vec<Track>,
    pub streams: Vec<Stream>,
    /// The Nero chapters: start in milliseconds and title.
    chpl: Marks,
}

/// Chapters as a reader finds them: start in milliseconds and title.
pub type Marks = Vec<(u64, String)>;

/// Where each sample of a track lies in the film and how big it is.
pub type Placed = Vec<(u64, u32)>;

/// The `facts` of a film.
#[derive(Debug, PartialEq)]
pub struct Probe {
    pub duration: Option<i64>,
    /// Codec, width and height of the first video stream.
    pub picture: Option<(Option<&'static str>, Option<u32>, Option<u32>)>,
    pub audio: usize,
    pub subtitles: usize,
    pub chapters: usize,
}

impl Probe {
    /// The facts as sidecar pairs, in the order they are written.
    pub fn fields(&self) -> Vec<(Value, Value)> {
        let key = |name: &str| Value::Str(name.to_string());
        let number = |value: Option<u32>| value.map_or(Value::Null, |v| Value::Int(v.into()));
        let mut pairs = Vec::new();
        if let Some(seconds) = self.duration {
            pairs.push((key("duration"), Value::Int(seconds)));
        }
        if let Some((codec, width, height)) = self.picture {
            let codec = codec.map_or(Value::Null, |name| Value::Str(name.to_string()));
            pairs.push((key("codec"), codec));
            pairs.push((key("width"), number(width)));
            pairs.push((key("height"), number(height)));
        }
        for (name, count) in [
            ("audio", self.audio),
            ("subtitles", self.subtitles),
            ("chapters", self.chapters),
        ] {
            pairs.push((key(name), Value::Int(count as i64)));
        }
        pairs
    }

    /// The facts of a film with these streams.
    pub fn of(duration: Option<i64>, streams: &[Stream], chapters: usize) -> Result<Probe, Failed> {
        if streams.is_empty() {
            return Err(Failed("no streams at all".to_string()));
        }
        let count = |kind| streams.iter().filter(|s| s.kind == kind).count();
        Ok(Probe {
            duration,
            picture: streams
                .iter()
                .find(|stream| stream.kind == Kind::Video)
                .map(|stream| (stream.codec, stream.width, stream.height)),
            audio: count(Kind::Audio),
            subtitles: count(Kind::Subtitle),
            chapters,
        })
    }
}

pub fn probe(path: &Path) -> Result<Probe, Failed> {
    Movie::read(path)?.probe()
}

fn u16_at(data: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(data.get(at..at + 2)?.try_into().ok()?))
}

fn u32_at(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(data.get(at..at + 4)?.try_into().ok()?))
}

fn u64_at(data: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_be_bytes(data.get(at..at + 8)?.try_into().ok()?))
}

/// Children of a box body: (fourcc, body range). A child reaching past its parent is damage.
pub fn boxes(data: &[u8], within: Range<usize>) -> Boxes<'_> {
    Boxes {
        data,
        at: within.start,
        end: within.end,
    }
}

pub struct Boxes<'a> {
    data: &'a [u8],
    at: usize,
    end: usize,
}

impl Iterator for Boxes<'_> {
    type Item = Result<([u8; 4], Range<usize>), Failed>;

    fn next(&mut self) -> Option<Self::Item> {
        // Fewer than 8 bytes left is padding some muxers leave behind, as ffmpeg treats it.
        if self.end - self.at < 8 {
            return None;
        }
        let parsed = (|| {
            let size = u32_at(self.data, self.at)? as usize;
            let fourcc: [u8; 4] = self.data[self.at + 4..self.at + 8].try_into().ok()?;
            let (header, size) = match size {
                0 => (8, self.end - self.at),
                1 => (16, usize::try_from(u64_at(self.data, self.at + 8)?).ok()?),
                _ => (8, size),
            };
            (size >= header && size <= self.end - self.at).then_some((fourcc, header, size))
        })();
        let Some((fourcc, header, size)) = parsed else {
            self.at = self.end;
            return Some(Err(invalid()));
        };
        let body = self.at + header..self.at + size;
        self.at += size;
        Some(Ok((fourcc, body)))
    }
}

impl Movie {
    pub fn read(path: &Path) -> Result<Movie, Failed> {
        let file = File::open(path).map_err(|error| Failed(error.to_string()))?;
        let length = file
            .metadata()
            .map_err(|error| Failed(error.to_string()))?
            .len();
        let mut at = 0u64;
        while length - at >= 8 {
            let mut header = [0u8; 16];
            let wanted = if length - at >= 16 { 16 } else { 8 };
            file.read_exact_at(&mut header[..wanted], at)
                .map_err(|error| Failed(error.to_string()))?;
            let size = match u32_at(&header, 0).unwrap_or(0) {
                0 => length - at,
                1 if wanted == 16 => u64_at(&header, 8).unwrap_or(0),
                size => size.into(),
            };
            if size < 8 || size > length - at {
                break;
            }
            if &header[4..8] == b"moov" {
                let mut moov = vec![0u8; usize::try_from(size).map_err(|_| invalid())?];
                file.read_exact_at(&mut moov, at)
                    .map_err(|error| Failed(error.to_string()))?;
                return Movie::parse(moov, at);
            }
            at += size;
        }
        Err(invalid())
    }

    fn parse(moov: Vec<u8>, moov_offset: u64) -> Result<Movie, Failed> {
        let mut movie = Movie {
            moov_offset,
            moov,
            timescale: 0,
            duration: 0,
            tracks: Vec::new(),
            streams: Vec::new(),
            chpl: Vec::new(),
        };
        let data = std::mem::take(&mut movie.moov);
        let header = if u32_at(&data, 0) == Some(1) { 16 } else { 8 };
        for child in boxes(&data, header..data.len()) {
            let (fourcc, body) = child?;
            match &fourcc {
                b"mvhd" => (movie.timescale, movie.duration) = mvhd(&data[body]),
                b"trak" => {
                    let track = trak(&data, body)?;
                    movie
                        .streams
                        .push(track_stream(&data, &track, movie.tracks.len()));
                    movie.tracks.push(track);
                }
                b"udta" => movie.udta(&data, body)?,
                b"meta" => movie.meta(&data, body)?,
                _ => {}
            }
        }
        // ffmpeg turns a text track that serves as chapter list into data; a picture track
        // there stays video and becomes thumbnails instead of chapters.
        let chapter_ids: Vec<u32> = movie
            .tracks
            .iter()
            .flat_map(|track| track.chapter_tracks.iter().copied())
            .collect();
        for stream in &mut movie.streams {
            let Some(index) = stream.track else { continue };
            if !chapter_ids.contains(&movie.tracks[index].id) {
                continue;
            }
            if stream.kind == Kind::Video {
                stream.attached = true;
            } else {
                stream.kind = Kind::Data;
                stream.codec = Some("bin_data");
            }
        }
        movie.moov = data;
        Ok(movie)
    }

    fn udta(&mut self, data: &[u8], body: Range<usize>) -> Result<(), Failed> {
        for child in boxes(data, body) {
            let (fourcc, body) = child?;
            match &fourcc {
                b"chpl" => self.chpl = chpl(&data[body]),
                b"meta" => self.meta(data, body)?,
                _ => {}
            }
        }
        Ok(())
    }

    fn meta(&mut self, data: &[u8], body: Range<usize>) -> Result<(), Failed> {
        // MP4 `meta` is a full box, QuickTime's is not; a QuickTime child never starts with size 0.
        let start = if u32_at(data, body.start) == Some(0) {
            body.start + 4
        } else {
            body.start
        };
        for child in boxes(data, start..body.end) {
            let (fourcc, body) = child?;
            if &fourcc != b"ilst" {
                continue;
            }
            for item in boxes(data, body) {
                let (fourcc, body) = item?;
                if &fourcc != b"covr" {
                    continue;
                }
                for cover in boxes(data, body) {
                    let (fourcc, body) = cover?;
                    if &fourcc == b"data" && body.len() >= 8 {
                        let kind = u32_at(data, body.start).unwrap_or(0);
                        if let Some(stream) = cover_stream(kind, &data[body.start + 8..body.end]) {
                            self.streams.push(stream);
                        }
                    }
                }
            }
        }
        Ok(())
    }

    pub fn probe(&self) -> Result<Probe, Failed> {
        let chapters_from_tracks = self
            .streams
            .iter()
            .filter(|stream| stream.codec == Some("bin_data"))
            .filter_map(|stream| stream.track)
            .map(|index| self.sample_count(&self.tracks[index]))
            .max()
            .unwrap_or(0);
        Probe::of(
            seconds(self.duration, self.timescale),
            &self.streams,
            // ffmpeg numbers the chapters from both sources alike, so the same index is one chapter.
            self.chpl.len().max(chapters_from_tracks),
        )
    }

    /// The chapters as both of ffmpeg's sources hold them, start in milliseconds and title: the
    /// text tracks named in `tref`/`chap`, read from the film, then the Nero chapters.
    pub fn chapter_marks(&self, path: &Path) -> Result<(Marks, Marks), Failed> {
        let file = File::open(path).map_err(|error| Failed(error.to_string()))?;
        let mut marks = Vec::new();
        for stream in self.streams.iter().filter(|s| s.codec == Some("bin_data")) {
            let Some(track) = stream.track.map(|index| &self.tracks[index]) else {
                continue;
            };
            for sample in self.samples(track)? {
                let mut text = vec![0u8; sample.size as usize];
                file.read_exact_at(&mut text, sample.offset)
                    .map_err(|error| Failed(error.to_string()))?;
                let length = u16_at(&text, 0).ok_or_else(invalid)? as usize;
                let title = text.get(2..2 + length).ok_or_else(invalid)?;
                let start = u64::try_from(sample.dts).map_err(|_| invalid())? * 1000
                    / u64::from(track.timescale.max(1));
                marks.push((start, String::from_utf8_lossy(title).into_owned()));
            }
        }
        Ok((marks, self.chpl.clone()))
    }

    fn sample_count(&self, track: &Track) -> usize {
        track
            .stsz
            .as_ref()
            .and_then(|stsz| u32_at(&self.moov, stsz.start + 8))
            .map_or(0, |count| count as usize)
    }

    /// Every sample of a track in file order, from its sample tables.
    pub fn samples(&self, track: &Track) -> Result<Samples<'_>, Failed> {
        let data = &self.moov;
        let table = |range: &Option<Range<usize>>, header: usize, entry: usize| match range {
            None => Ok(None),
            Some(range) => {
                let count = u32_at(data, range.start + header - 4).ok_or_else(invalid)? as usize;
                let start = range.start + header;
                let end = count
                    .checked_mul(entry)
                    .and_then(|bytes| start.checked_add(bytes))
                    .filter(|&end| end <= range.end)
                    .ok_or_else(invalid)?;
                Ok(Some(Table {
                    data: &data[start..end],
                    entry,
                }))
            }
        };
        // shortcut: compact sizes in `stz2` read as a track without samples; add them once a film has one.
        let stsz = track.stsz.as_ref().ok_or_else(invalid)?;
        let constant = u32_at(data, stsz.start + 4).ok_or_else(invalid)?;
        let count = u32_at(data, stsz.start + 8).ok_or_else(invalid)? as usize;
        let sizes = if constant == 0 {
            table(&track.stsz, 12, 4)?
        } else {
            None
        };
        let (chunks, wide) = match &track.co64 {
            Some(_) => (table(&track.co64, 8, 8)?, true),
            None => (table(&track.stco, 8, 4)?, false),
        };
        let empty = Table {
            data: &[],
            entry: 4,
        };
        Ok(Samples {
            count,
            constant,
            sizes: sizes.unwrap_or(empty),
            chunks: chunks.ok_or_else(invalid)?,
            wide,
            stsc: table(&track.stsc, 8, 12)?.ok_or_else(invalid)?,
            stts: table(&track.stts, 8, 8)?.ok_or_else(invalid)?,
            ctts: table(&track.ctts, 8, 8)?,
            stss: table(&track.stss, 8, 4)?,
            index: 0,
            chunk: 0,
            stsc_entry: 0,
            left_in_chunk: 0,
            offset: 0,
            stts_entry: 0,
            stts_left: 0,
            dts: 0,
            ctts_entry: 0,
            ctts_left: 0,
            stss_entry: 0,
        })
    }
}

/// Timescale and duration; zeros where the box is too short to say.
fn mvhd(body: &[u8]) -> (u32, u64) {
    if body.first() == Some(&1) {
        (u32_at(body, 20).unwrap_or(0), u64_at(body, 24).unwrap_or(0))
    } else {
        (
            u32_at(body, 12).unwrap_or(0),
            u32_at(body, 16).unwrap_or(0).into(),
        )
    }
}

/// Whole seconds as `round(float(format.duration))` gives them: ffprobe rounds to microseconds
/// half away from zero, Python then rounds half to even.
fn seconds(duration: u64, timescale: u32) -> Option<i64> {
    // shortcut: a fragmented file states no length in `mvhd`; read `mvex`/`sidx` once one turns up.
    if timescale == 0 || duration == 0 {
        return None;
    }
    let scale = u128::from(timescale);
    whole_seconds((u128::from(duration) * 1_000_000 + scale / 2) / scale)
}

/// Whole seconds from ffprobe's microseconds, as Python's `round` takes them: half to even.
pub fn whole_seconds(micros: u128) -> Option<i64> {
    let (whole, rest) = (micros / 1_000_000, micros % 1_000_000);
    let up = rest > 500_000 || (rest == 500_000 && whole % 2 == 1);
    i64::try_from(whole + u128::from(up)).ok()
}

/// Nero chapters, as far as ffmpeg's reader gets before the box runs out.
fn chpl(body: &[u8]) -> Marks {
    let mut at = if body.first().is_some_and(|&version| version > 0) {
        8
    } else {
        4
    };
    let Some(&count) = body.get(at) else {
        return Vec::new();
    };
    at += 1;
    let mut found = Vec::new();
    while found.len() < usize::from(count) {
        let Some(&length) = body.get(at + 8) else {
            break;
        };
        let start = u64_at(body, at).unwrap_or(0) / 10_000;
        let Some(title) = body.get(at + 9..at + 9 + usize::from(length)) else {
            break;
        };
        found.push((start, String::from_utf8_lossy(title).into_owned()));
        at += 9 + usize::from(length);
    }
    found
}

fn trak(data: &[u8], body: Range<usize>) -> Result<Track, Failed> {
    let mut track = Track::default();
    for child in boxes(data, body) {
        let (fourcc, body) = child?;
        match &fourcc {
            b"tkhd" => {
                let at = if data.get(body.start) == Some(&1) {
                    20
                } else {
                    12
                };
                track.id = u32_at(data, body.start + at).unwrap_or(0);
            }
            b"tref" => {
                for reference in boxes(data, body) {
                    let (fourcc, body) = reference?;
                    if &fourcc == b"chap" {
                        track.chapter_tracks.extend(
                            data[body]
                                .as_chunks::<4>()
                                .0
                                .iter()
                                .map(|id| u32::from_be_bytes(*id)),
                        );
                    }
                }
            }
            b"mdia" => mdia(data, body, &mut track)?,
            _ => {}
        }
    }
    Ok(track)
}

fn mdia(data: &[u8], body: Range<usize>, track: &mut Track) -> Result<(), Failed> {
    for child in boxes(data, body) {
        let (fourcc, body) = child?;
        match &fourcc {
            b"mdhd" => {
                let at = if data.get(body.start) == Some(&1) {
                    20
                } else {
                    12
                };
                track.timescale = u32_at(data, body.start + at).unwrap_or(0);
            }
            b"hdlr" => {
                if let Some(handler) = data.get(body.start + 8..body.start + 12) {
                    track.handler.copy_from_slice(handler);
                }
            }
            b"minf" => {
                for child in boxes(data, body) {
                    let (fourcc, body) = child?;
                    if &fourcc == b"stbl" {
                        stbl(data, body, track)?;
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn stbl(data: &[u8], body: Range<usize>, track: &mut Track) -> Result<(), Failed> {
    for child in boxes(data, body) {
        let (fourcc, body) = child?;
        let slot = match &fourcc {
            b"stsd" => {
                // full box header and entry count, then the first entry as a box of its own
                track.sample_entry = boxes(data, (body.start + 8).min(body.end)..body.end)
                    .next()
                    .transpose()?
                    .map(|(_, entry)| entry.start - 8..entry.end);
                continue;
            }
            b"stts" => &mut track.stts,
            b"ctts" => &mut track.ctts,
            b"stss" => &mut track.stss,
            b"stsz" => &mut track.stsz,
            b"stsc" => &mut track.stsc,
            b"stco" => &mut track.stco,
            b"co64" => &mut track.co64,
            _ => continue,
        };
        *slot = Some(body);
    }
    Ok(())
}

/// Kind and codec as ffmpeg's `mov_codec_id` settles them: the handler sets the default, the
/// sample entry's fourcc decides.
fn track_stream(data: &[u8], track: &Track, index: usize) -> Stream {
    let mut kind = match &track.handler {
        b"vide" => Kind::Video,
        b"soun" => Kind::Audio,
        b"subp" | b"clcp" => Kind::Subtitle,
        _ => Kind::Data,
    };
    let mut stream = Stream {
        kind,
        codec: None,
        width: None,
        height: None,
        track: Some(index),
        attached: false,
    };
    let Some(entry) = track.sample_entry.clone() else {
        return stream;
    };
    let entry = &data[entry];
    let fourcc: [u8; 4] = entry[4..8].try_into().unwrap_or_default();

    if let Some(codec) = audio_codec(&fourcc).filter(|_| kind != Kind::Video) {
        kind = Kind::Audio;
        stream.codec = Some(codec);
    } else if kind != Kind::Audio {
        if let Some(codec) = video_codec(&fourcc) {
            kind = Kind::Video;
            stream.codec = Some(codec);
        } else if let Some(codec) = subtitle_codec(&fourcc).filter(|_| kind != Kind::Video) {
            kind = Kind::Subtitle;
            stream.codec = Some(codec);
        }
    }
    stream.kind = kind;

    match kind {
        Kind::Video => {
            stream.width = u16_at(entry, 32).map(u32::from);
            stream.height = u16_at(entry, 34).map(u32::from);
            // visual sample entry: 8 header + 78 fields, then the child boxes
            if &fourcc == b"mp4v" {
                stream.codec = esds_codec(entry, 86).or(stream.codec);
            }
        }
        Kind::Audio if &fourcc == b"mp4a" => {
            stream.codec = esds_codec(entry, sound_children(entry)).or(stream.codec);
        }
        _ => {}
    }
    stream
}

// shortcut: the codecs a home collection carries; extend from ffmpeg's `isom_tags.c` when a
// film shows up with an empty codec.
fn video_codec(fourcc: &[u8; 4]) -> Option<&'static str> {
    Some(match fourcc {
        b"avc1" | b"avc2" | b"avc3" | b"avc4" => "h264",
        b"hvc1" | b"hev1" | b"dvh1" | b"dvhe" => "hevc",
        b"av01" => "av1",
        b"vp08" => "vp8",
        b"vp09" => "vp9",
        b"mp4v" => "mpeg4",
        b"jpeg" | b"mjpa" | b"mjpb" => "mjpeg",
        b"png " => "png",
        b"apcn" | b"apch" | b"apcs" | b"apco" | b"ap4h" | b"ap4x" => "prores",
        b"s263" | b"h263" => "h263",
        _ => return None,
    })
}

fn audio_codec(fourcc: &[u8; 4]) -> Option<&'static str> {
    Some(match fourcc {
        b"mp4a" => "aac",
        b"ac-3" => "ac3",
        b"ec-3" => "eac3",
        b"Opus" => "opus",
        b"fLaC" => "flac",
        b"alac" => "alac",
        b".mp3" => "mp3",
        b"samr" => "amr_nb",
        b"sowt" => "pcm_s16le",
        b"twos" => "pcm_s16be",
        b"dtsc" => "dts",
        _ => return None,
    })
}

fn subtitle_codec(fourcc: &[u8; 4]) -> Option<&'static str> {
    Some(match fourcc {
        b"tx3g" | b"text" => "mov_text",
        b"c608" => "eia_608",
        b"wvtt" => "webvtt",
        b"stpp" => "ttml",
        _ => return None,
    })
}

/// Where the child boxes of an audio sample entry start: QuickTime sound description version 1
/// and 2 grow the 28-byte entry.
pub fn sound_children(entry: &[u8]) -> usize {
    match u16_at(entry, 16) {
        Some(1) => 44,
        Some(2) => 64,
        _ => 36,
    }
}

/// The codec behind `mp4a`/`mp4v`, from the object type in the decoder config of `esds`.
fn esds_codec(entry: &[u8], children: usize) -> Option<&'static str> {
    Some(match esds(entry, children)?.0 {
        0x20 => "mpeg4",
        0x21 => "h264",
        0x23 => "hevc",
        0x40 | 0x66 | 0x67 | 0x68 => "aac",
        0x60..=0x65 => "mpeg2video",
        0x69 | 0x6B => "mp3",
        0x6A => "mpeg1video",
        0x6C => "mjpeg",
        0xA5 => "ac3",
        0xA6 => "eac3",
        0xA9..=0xAC => "dts",
        0xAD => "opus",
        0xDD => "vorbis",
        _ => return None,
    })
}

/// The object type of the decoder config in the `esds` among the child boxes from `children` on,
/// and its decoder specific info, empty where there is none.
pub fn esds(entry: &[u8], children: usize) -> Option<(u8, &[u8])> {
    let (_, body) = boxes(entry, children.min(entry.len())..entry.len())
        .filter_map(Result::ok)
        .find(|(fourcc, _)| fourcc == b"esds")?;
    let esds = &entry[body];
    let mut at = 4;
    // descriptor tag, then a length of up to four 7-bit groups
    let descriptor = |at: &mut usize| -> Option<(u8, usize)> {
        let tag = *esds.get(*at)?;
        *at += 1;
        let mut length = 0;
        for _ in 0..4 {
            let byte = *esds.get(*at)?;
            *at += 1;
            length = length << 7 | usize::from(byte & 0x7F);
            if byte & 0x80 == 0 {
                break;
            }
        }
        Some((tag, length))
    };
    if descriptor(&mut at)?.0 == 0x03 {
        let flags = *esds.get(at + 2)?;
        at += 3;
        if flags & 0x80 != 0 {
            at += 2;
        }
        if flags & 0x40 != 0 {
            at += 1 + usize::from(*esds.get(at)?);
        }
        if flags & 0x20 != 0 {
            at += 2;
        }
    } else {
        return None;
    }
    if descriptor(&mut at)?.0 != 0x04 {
        return None;
    }
    let object_type = *esds.get(at)?;
    // object type, stream type, buffer size and two bit rates come before the specific info
    at += 13;
    let info = match descriptor(&mut at) {
        Some((0x05, length)) => esds
            .get(at..at + length)
            .unwrap_or(&esds[at.min(esds.len())..]),
        _ => &[],
    };
    Some((object_type, info))
}

/// A cover picture becomes a video stream in ffmpeg, sized by decoding it.
fn cover_stream(kind: u32, picture: &[u8]) -> Option<Stream> {
    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n";
    let codec = match kind {
        _ if picture.starts_with(PNG) => "png",
        13 => "mjpeg",
        14 => "png",
        27 => "bmp",
        _ => return None,
    };
    let size = match codec {
        "png" => u32_at(picture, 16).zip(u32_at(picture, 20)),
        "mjpeg" => jpeg_size(picture),
        _ => None,
    };
    Some(Stream {
        kind: Kind::Video,
        codec: Some(codec),
        width: size.map(|(width, _)| width),
        height: size.map(|(_, height)| height),
        track: None,
        attached: true,
    })
}

/// Width and height from the first start-of-frame marker.
fn jpeg_size(picture: &[u8]) -> Option<(u32, u32)> {
    let mut at = 2;
    loop {
        if *picture.get(at)? != 0xFF {
            return None;
        }
        let marker = *picture.get(at + 1)?;
        if matches!(marker, 0xC0..=0xCF) && !matches!(marker, 0xC4 | 0xC8 | 0xCC) {
            let height = u16_at(picture, at + 5)?;
            let width = u16_at(picture, at + 7)?;
            return Some((width.into(), height.into()));
        }
        at += 2 + usize::from(u16_at(picture, at + 2)?);
    }
}

/// A sample table checked once against its box, so iterating needs no checks.
struct Table<'a> {
    data: &'a [u8],
    entry: usize,
}

impl Table<'_> {
    fn len(&self) -> usize {
        self.data.len() / self.entry
    }

    fn u32(&self, index: usize, field: usize) -> u32 {
        let at = index * self.entry + field * 4;
        u32::from_be_bytes(self.data[at..at + 4].try_into().unwrap())
    }

    fn u64(&self, index: usize) -> u64 {
        let at = index * self.entry;
        u64::from_be_bytes(self.data[at..at + 8].try_into().unwrap())
    }
}

/// One sample: where it sits in the file, how big it is, and when it plays.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Sample {
    pub offset: u64,
    pub size: u32,
    /// Decode and presentation time in the track's timescale, before any edit list.
    pub dts: i64,
    pub pts: i64,
    pub keyframe: bool,
}

pub struct Samples<'a> {
    count: usize,
    constant: u32,
    sizes: Table<'a>,
    chunks: Table<'a>,
    wide: bool,
    stsc: Table<'a>,
    stts: Table<'a>,
    ctts: Option<Table<'a>>,
    stss: Option<Table<'a>>,
    index: usize,
    chunk: usize,
    stsc_entry: usize,
    left_in_chunk: u32,
    offset: u64,
    stts_entry: usize,
    stts_left: u32,
    dts: i64,
    ctts_entry: usize,
    ctts_left: u32,
    stss_entry: usize,
}

impl Iterator for Samples<'_> {
    type Item = Sample;

    fn next(&mut self) -> Option<Sample> {
        if self.index >= self.count {
            return None;
        }
        while self.left_in_chunk == 0 {
            if self.chunk >= self.chunks.len() {
                return None;
            }
            // chunk numbers in `stsc` count from 1
            let number = self.chunk as u32 + 1;
            while self.stsc_entry + 1 < self.stsc.len()
                && self.stsc.u32(self.stsc_entry + 1, 0) <= number
            {
                self.stsc_entry += 1;
            }
            self.left_in_chunk = if self.stsc.len() > 0 {
                self.stsc.u32(self.stsc_entry, 1)
            } else {
                0
            };
            self.offset = if self.wide {
                self.chunks.u64(self.chunk)
            } else {
                self.chunks.u32(self.chunk, 0).into()
            };
            self.chunk += 1;
        }
        let size = if self.constant != 0 {
            self.constant
        } else {
            self.sizes.u32(self.index, 0)
        };

        while self.stts_left == 0 && self.stts_entry < self.stts.len() {
            self.stts_left = self.stts.u32(self.stts_entry, 0);
            self.stts_entry += 1;
        }
        let dts = self.dts;
        if self.stts_left > 0 {
            self.stts_left -= 1;
            self.dts += i64::from(self.stts.u32(self.stts_entry - 1, 1));
        }

        let mut shift = 0;
        if let Some(ctts) = &self.ctts {
            while self.ctts_left == 0 && self.ctts_entry < ctts.len() {
                self.ctts_left = ctts.u32(self.ctts_entry, 0);
                self.ctts_entry += 1;
            }
            if self.ctts_left > 0 {
                self.ctts_left -= 1;
                // version 0 says unsigned, but writers put negative offsets there too; ffmpeg reads signed
                shift = i64::from(ctts.u32(self.ctts_entry - 1, 1) as i32);
            }
        }

        let number = self.index as u32 + 1;
        let keyframe = match &self.stss {
            None => true,
            Some(stss) => {
                while self.stss_entry < stss.len() && stss.u32(self.stss_entry, 0) < number {
                    self.stss_entry += 1;
                }
                self.stss_entry < stss.len() && stss.u32(self.stss_entry, 0) == number
            }
        };

        let sample = Sample {
            offset: self.offset,
            size,
            dts,
            pts: dts + shift,
            keyframe,
        };
        self.offset += u64::from(size);
        self.left_in_chunk -= 1;
        self.index += 1;
        Some(sample)
    }
}

/// A box around this body; a 64-bit size where 32 bits do not reach.
fn boxed(fourcc: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len() + 16);
    match u32::try_from(body.len() + 8) {
        Ok(size) => out.extend(size.to_be_bytes()),
        Err(_) => {
            out.extend(1u32.to_be_bytes());
            out.extend(fourcc);
            out.extend((body.len() as u64 + 16).to_be_bytes());
            out.extend(body);
            return out;
        }
    }
    out.extend(fourcc);
    out.extend(body);
    out
}

/// The boxes of ffmpeg's chapter track that do not depend on the chapters, as its mov muxer
/// writes them: a text handler, the generic media header and a text sample entry with a font.
const TEXT_HANDLER: &[u8] = b"\0\0\0\0\0\0\0\0text\0\0\0\0\0\0\0\0\0\0\0\0SubtitleHandler\0";
const TEXT_MEDIA_HEADER: &[u8] = &[
    0, 0, 0, 0x4C, b'g', b'm', b'h', b'd', 0, 0, 0, 0x18, b'g', b'm', b'i', b'n', 0, 0, 0, 0, 0,
    0x40, 0x80, 0, 0x80, 0, 0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0x2C, b't', b'e', b'x', b't', 0, 1, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x40, 0, 0,
    0,
];
const DATA_REFERENCE: &[u8] = &[
    0, 0, 0, 0x24, b'd', b'i', b'n', b'f', 0, 0, 0, 0x1C, b'd', b'r', b'e', b'f', 0, 0, 0, 0, 0, 0,
    0, 1, 0, 0, 0, 0x0C, b'u', b'r', b'l', b' ', 0, 0, 0, 1,
];
const TEXT_SAMPLE_ENTRY: &[u8] = &[
    0, 0, 0, 0x3B, b't', b'e', b'x', b't', 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x0D, b'f', b't',
    b'a', b'b', 0, 1, 0, 1, 0,
];
/// Behind every chapter title, as ffmpeg writes it: the text is UTF-8.
const ENCODING: &[u8] = &[0, 0, 0, 0x0C, b'e', b'n', b'c', b'd', 0, 0, 1, 0];
/// ffmpeg keeps the chapter track out of playback: in the movie, not enabled.
const IN_MOVIE: u8 = 2;

/// The samples of the chapter track: each title with its length in front.
fn chapter_samples(chapters: &[Chapter]) -> Vec<Vec<u8>> {
    chapters
        .iter()
        .map(|chapter| {
            let title = chapter.title.as_bytes();
            let mut sample = (title.len() as u16).to_be_bytes().to_vec();
            sample.extend(title);
            sample.extend(ENCODING);
            sample
        })
        .collect()
}

/// Nero chapters in `udta`, the second source ffmpeg writes and reads: start in 100 ns and the
/// title. Its count is a single byte.
fn chpl_box(chapters: &[Chapter]) -> Vec<u8> {
    let kept = &chapters[..chapters.len().min(255)];
    let mut body = vec![1, 0, 0, 0, 0, 0, 0, 0, kept.len() as u8];
    for chapter in kept {
        let title = &chapter.title.as_bytes()[..chapter.title.len().min(255)];
        body.extend((chapter.start * 10_000).to_be_bytes());
        body.push(title.len() as u8);
        body.extend(title);
    }
    boxed(b"chpl", &body)
}

/// The text track ffmpeg names as chapter list in `tref`/`chap`. It ends with the film at the
/// latest, so the film does not grow longer by a rounded-up last chapter.
fn chapter_trak(movie: &Movie, id: u32, chapters: &[Chapter], sizes: &[u32], at: u64) -> Vec<u8> {
    // a film stating no length is not clamped
    let film = (movie.duration.saturating_mul(1000))
        .checked_div(u64::from(movie.timescale))
        .filter(|&length| length > 0)
        .unwrap_or(u64::MAX);
    let total = chapters.last().map_or(0, |last| last.end.min(film));
    let durations: Vec<u64> = chapters
        .iter()
        .enumerate()
        .map(|(index, chapter)| {
            let end = chapters
                .get(index + 1)
                .map_or(total, |next| next.start.min(total));
            end.saturating_sub(chapter.start.min(total))
        })
        .collect();
    let mut runs: Vec<(u32, u32)> = Vec::new();
    for &duration in &durations {
        match runs.last_mut() {
            Some((count, last)) if u64::from(*last) == duration => *count += 1,
            _ => runs.push((1, duration as u32)),
        }
    }
    let full = |version_flags: u32, fields: &[u32]| {
        let mut body = version_flags.to_be_bytes().to_vec();
        for field in fields {
            body.extend(field.to_be_bytes());
        }
        body
    };
    let in_movie_time = (total * u64::from(movie.timescale) / 1000) as u32;
    let mut tkhd = full(
        u32::from(IN_MOVIE),
        &[0, 0, id, 0, in_movie_time, 0, 0, 0, 0],
    );
    tkhd.extend(full(0, &[0x10000, 0, 0, 0, 0x10000, 0, 0, 0, 0x4000_0000, 0, 0])[4..].iter());
    let mdhd = full(0, &[0, 0, 1000, total as u32, 0]);
    let count = chapters.len() as u32;
    let mut stts = full(0, &[runs.len() as u32]);
    for (count, duration) in runs {
        stts.extend(count.to_be_bytes());
        stts.extend(duration.to_be_bytes());
    }
    let mut stsz = full(0, &[0, count]);
    for size in sizes {
        stsz.extend(size.to_be_bytes());
    }
    let mut stsd = full(0, &[1]);
    stsd.extend(TEXT_SAMPLE_ENTRY);
    let stbl = [
        boxed(b"stsd", &stsd),
        boxed(b"stts", &stts),
        boxed(b"stsc", &full(0, &[1, 1, count, 1])),
        boxed(b"stsz", &stsz),
        match u32::try_from(at) {
            Ok(at) => boxed(b"stco", &full(0, &[1, at])),
            Err(_) => boxed(
                b"co64",
                &[full(0, &[1]), at.to_be_bytes().to_vec()].concat(),
            ),
        },
    ]
    .concat();
    let minf = [TEXT_MEDIA_HEADER, DATA_REFERENCE, &boxed(b"stbl", &stbl)].concat();
    let mdia = [
        boxed(b"mdhd", &mdhd),
        boxed(b"hdlr", TEXT_HANDLER),
        boxed(b"minf", &minf),
    ]
    .concat();
    boxed(
        b"trak",
        &[boxed(b"tkhd", &tkhd), boxed(b"mdia", &mdia)].concat(),
    )
}

impl Movie {
    /// Whether this track is one ffmpeg's `-map -0:d` leaves behind, a timecode track for one.
    fn is_data(&self, index: usize) -> bool {
        self.streams
            .iter()
            .any(|stream| stream.track == Some(index) && stream.kind == Kind::Data)
    }

    /// Where every sample of every track a chaptered copy keeps lies: what must not change when
    /// the chapters go in.
    pub fn media(&self) -> Result<Vec<Placed>, Failed> {
        let mut media = Vec::new();
        for (index, track) in self.tracks.iter().enumerate() {
            if !self.is_data(index) {
                media.push(self.samples(track)?.map(|s| (s.offset, s.size)).collect());
            }
        }
        Ok(media)
    }

    /// `moov` with the chapters in it, data tracks left out and every chunk offset moved where
    /// `moved` says its chunk lies in the copy.
    fn chaptered_moov(
        &self,
        chapters: &[Chapter],
        moved: &dyn Fn(u64) -> Option<u64>,
        samples_at: u64,
    ) -> Result<Vec<u8>, Failed> {
        let data = &self.moov[..];
        let id = self.tracks.iter().map(|track| track.id).max().unwrap_or(0) + 1;
        let mut reference = boxed(b"chap", &id.to_be_bytes());
        reference = boxed(b"tref", &reference);
        let sizes: Vec<u32> = chapter_samples(chapters)
            .iter()
            .map(|sample| sample.len() as u32)
            .collect();
        let header = if u32_at(data, 0) == Some(1) { 16 } else { 8 };
        let mut children: Vec<Vec<u8>> = Vec::new();
        let mut after_tracks = 0;
        let mut with_chpl = false;
        let mut track = 0;
        for child in boxes(data, header..data.len()) {
            let (fourcc, body) = child?;
            match &fourcc {
                b"mvhd" => {
                    let mut mvhd = data[body].to_vec();
                    let at = if mvhd.first() == Some(&1) { 108 } else { 96 };
                    let next = mvhd.get_mut(at..at + 4).ok_or_else(invalid)?;
                    next.copy_from_slice(&(id + 1).to_be_bytes());
                    children.push(boxed(b"mvhd", &mvhd));
                }
                b"trak" => {
                    track += 1;
                    if !self.is_data(track - 1) {
                        let how = Rebuild {
                            moved,
                            reference: Some(&reference),
                            edit_list: None,
                            sizes: None,
                        };
                        children.push(boxed(b"trak", &rebuilt(data, body, &how)?));
                    }
                    after_tracks = children.len();
                }
                b"udta" => {
                    let mut udta = Vec::new();
                    for inner in boxes(data, body) {
                        let (fourcc, body) = inner?;
                        if &fourcc != b"chpl" {
                            udta.extend(boxed(&fourcc, &data[body]));
                        }
                    }
                    udta.extend(chpl_box(chapters));
                    with_chpl = true;
                    children.push(boxed(b"udta", &udta));
                }
                _ => children.push(boxed(&fourcc, &data[body])),
            }
        }
        children.insert(
            after_tracks,
            chapter_trak(self, id, chapters, &sizes, samples_at),
        );
        if !with_chpl {
            children.push(boxed(b"udta", &chpl_box(chapters)));
        }
        Ok(boxed(b"moov", &children.concat()))
    }
}

/// What changes in a track on its way into a copy.
struct Rebuild<'a> {
    /// Where a chunk at this offset in the film lies in the copy.
    moved: &'a dyn Fn(u64) -> Option<u64>,
    /// The chapter reference that takes the place of any `tref`; `None` keeps the track's own.
    reference: Option<&'a [u8]>,
    /// The `edts` that takes the place of the track's own; `None` keeps it.
    edit_list: Option<&'a [u8]>,
    /// The sizes of the samples, where they changed.
    sizes: Option<&'a [u32]>,
}

/// A track box, or one of the boxes inside it down to the sample table, changed as `how` says.
fn rebuilt(data: &[u8], body: Range<usize>, how: &Rebuild) -> Result<Vec<u8>, Failed> {
    let mut out = Vec::new();
    for child in boxes(data, body) {
        let (fourcc, body) = child?;
        match &fourcc {
            // ffmpeg writes its own references too; the old ones may name a dropped track.
            b"tref" if how.reference.is_some() => {}
            b"edts" if how.edit_list.is_some() => out.extend(how.edit_list.unwrap_or_default()),
            b"mdia" | b"minf" | b"stbl" => {
                if &fourcc == b"mdia"
                    && let Some(reference) = how.reference
                {
                    out.extend(reference);
                }
                out.extend(boxed(&fourcc, &rebuilt(data, body, how)?));
            }
            b"stsz" if how.sizes.is_some() => {
                let sizes = how.sizes.unwrap_or_default();
                let mut table = vec![0u8; 8];
                table.extend((sizes.len() as u32).to_be_bytes());
                for size in sizes {
                    table.extend(size.to_be_bytes());
                }
                out.extend(boxed(b"stsz", &table));
            }
            b"stco" | b"co64" => {
                let wide = &fourcc == b"co64";
                let width = if wide { 8 } else { 4 };
                let count = u32_at(data, body.start + 4).ok_or_else(invalid)? as usize;
                if body.len() < 8 + count * width {
                    return Err(invalid());
                }
                let mut table = data[body.start..body.start + 8].to_vec();
                for entry in 0..count {
                    let at = body.start + 8 + entry * width;
                    let old = if wide {
                        u64_at(data, at)
                    } else {
                        u32_at(data, at).map(u64::from)
                    };
                    let new = old
                        .and_then(how.moved)
                        .ok_or_else(|| Failed("a chunk lies outside the media data".to_string()))?;
                    if wide {
                        table.extend(new.to_be_bytes());
                    } else {
                        // shortcut: a film just under 4 GB whose offsets grow past 32 bits is
                        // refused; widen `stco` to `co64` once one turns up.
                        let narrow = u32::try_from(new).map_err(|_| {
                            Failed("the copy would need 64-bit chunk offsets".to_string())
                        })?;
                        table.extend(narrow.to_be_bytes());
                    }
                }
                out.extend(boxed(&fourcc, &table));
            }
            _ => out.extend(boxed(&fourcc, &data[body])),
        }
    }
    Ok(out)
}

/// The `ftyp` box at the start of the film, or nothing where it has none.
fn ftyp(file: &File, movie: &Movie) -> Result<Vec<u8>, Failed> {
    let mut ftyp = vec![0u8; 8];
    file.read_exact_at(&mut ftyp, 0)
        .map_err(|error| Failed(error.to_string()))?;
    let size = u64::from(u32_at(&ftyp, 0).unwrap_or(0));
    if &ftyp[4..8] != b"ftyp" || size < 8 || size > movie.moov_offset {
        return Ok(Vec::new());
    }
    let mut whole = vec![0u8; size as usize];
    file.read_exact_at(&mut whole, 0)
        .map_err(|error| Failed(error.to_string()))?;
    Ok(whole)
}

/// The copy of this film with these chapters: `ftyp`, the new `moov`, the chapter titles in a
/// small `mdat` of their own, then everything else of the film as it lies, data first.
pub fn chaptered(path: &Path, chapters: &[Chapter]) -> Result<Vec<Piece>, Failed> {
    let movie = Movie::read(path)?;
    let file = File::open(path).map_err(|error| Failed(error.to_string()))?;
    let length = file
        .metadata()
        .map_err(|error| Failed(error.to_string()))?
        .len();
    let ftyp = ftyp(&file, &movie)?;
    let before = ftyp.len() as u64..movie.moov_offset;
    let after = movie.moov_offset + movie.moov.len() as u64..length;

    let samples = chapter_samples(chapters).concat();
    let mapped = |data_at: u64| {
        let (before, after) = (before.clone(), after.clone());
        move |offset: u64| {
            if before.contains(&offset) {
                Some(offset - before.start + data_at)
            } else if after.contains(&offset) {
                Some(offset - after.start + data_at + (before.end - before.start))
            } else {
                None
            }
        }
    };
    // The size of `moov` does not depend on the offsets in it: a first build measures it.
    let size = movie.chaptered_moov(chapters, &mapped(0), 0)?.len();
    let samples_at = ftyp.len() + size + 8;
    let data_at = (samples_at + samples.len()) as u64;
    let moov = movie.chaptered_moov(chapters, &mapped(data_at), samples_at as u64)?;
    debug_assert_eq!(moov.len(), size);
    let head = [ftyp, moov, boxed(b"mdat", &samples)].concat();
    Ok(
        [Piece::Bytes(head), Piece::Copy(before), Piece::Copy(after)]
            .into_iter()
            .filter(|piece| !matches!(piece, Piece::Copy(range) if range.is_empty()))
            .collect(),
    )
}

/// The same chapters in the film itself, as steps a reader can be stopped between: the titles
/// and the new `moov` go behind the end, the old `moov` becomes `free`. The media data and every
/// chunk offset pointing into it stay where they are.
///
/// ffmpeg 6.1 (`mov_read_moov` in `libavformat/mov.c`) warns `Found duplicated MOOV Atom` for a
/// second `moov` it walks into, and with none at all hunts for one in a `free` box with an error.
/// So no step shows two or none: the new `moov` rides at the end inside an `mdat` that also
/// holds the titles, then the old `moov` becomes a `free` box reaching just to the new `moov`,
/// then that `mdat` shrinks to the titles, and the `free` box to the old `moov`. Each step is
/// a single write of at most 16 bytes.
pub fn chaptered_in_place(path: &Path, chapters: &[Chapter]) -> Result<Change, Failed> {
    let movie = Movie::read(path)?;
    let file = File::open(path).map_err(|error| Failed(error.to_string()))?;
    let length = file
        .metadata()
        .map_err(|error| Failed(error.to_string()))?
        .len();
    let old = movie.moov_offset..movie.moov_offset + movie.moov.len() as u64;
    if u32_at(&movie.moov, 0) == Some(0) {
        // a `moov` reaching to the end of the file would swallow what is appended
        return Err(Failed("the movie box has no size of its own".into()));
    }
    let samples = chapter_samples(chapters).concat();
    let titles = 8 + samples.len() as u64;
    let unmoved = |offset: u64| (offset < length && !old.contains(&offset)).then_some(offset);
    let moov = movie.chaptered_moov(chapters, &unmoved, length + 8)?;
    let wrapped = u32::try_from(titles + moov.len() as u64).map_err(|_| invalid())?;
    let tail = [&wrapped.to_be_bytes()[..], b"mdat", &samples, &moov].concat();
    let mut reaching = 1u32.to_be_bytes().to_vec();
    reaching.extend(b"free");
    reaching.extend((length + titles - old.start).to_be_bytes());
    let mut hidden = movie.moov[..16].to_vec();
    hidden[4..8].copy_from_slice(b"free");
    let shrunk = u32::try_from(titles).map_err(|_| invalid())?;
    Ok(Change {
        length,
        steps: vec![
            (length, tail),
            (old.start, reaching),
            (length, shrunk.to_be_bytes().to_vec()),
            (old.start, hidden),
        ],
    })
}

impl Samples<'_> {
    /// Where each chunk of the track starts in the film, as its chunk offset table says.
    fn chunk_offsets(&self) -> Vec<u64> {
        (0..self.chunks.len())
            .map(|chunk| {
                if self.wide {
                    self.chunks.u64(chunk)
                } else {
                    self.chunks.u32(chunk, 0).into()
                }
            })
            .collect()
    }
}

impl Movie {
    /// The length field size of an H.264 track's samples, from its `avcC`; `None` for any other.
    fn avc_length_size(&self, track: &Track) -> Option<usize> {
        let entry = &self.moov[track.sample_entry.clone()?];
        if !matches!(entry.get(4..8)?, b"avc1" | b"avc2" | b"avc3" | b"avc4") {
            return None;
        }
        // visual sample entry: 8 header + 78 fields, then the child boxes
        let (_, body) = boxes(entry, 86.min(entry.len())..entry.len())
            .filter_map(Result::ok)
            .find(|(fourcc, _)| fourcc == b"avcC")?;
        match entry[body] {
            [1, _, _, _, size, ..] => Some(usize::from(size & 3) + 1),
            _ => None,
        }
    }

    /// `moov` as `reel repair` writes it: chunk offsets moved, and per track the sample sizes
    /// and the edit list where they changed; the cover is always left behind.
    fn repaired_moov(
        &self,
        moved: &dyn Fn(u64) -> Option<u64>,
        changed: &[Changed],
    ) -> Result<Vec<u8>, Failed> {
        let data = &self.moov[..];
        let header = if u32_at(data, 0) == Some(1) { 16 } else { 8 };
        let mut children: Vec<Vec<u8>> = Vec::new();
        let mut track = 0;
        for child in boxes(data, header..data.len()) {
            let (fourcc, body) = child?;
            match &fourcc {
                b"trak" => {
                    let how = Rebuild {
                        moved,
                        reference: None,
                        edit_list: changed.get(track).and_then(|c| c.edit_list.as_deref()),
                        sizes: changed.get(track).and_then(|c| c.sizes.as_deref()),
                    };
                    track += 1;
                    children.push(boxed(b"trak", &rebuilt(data, body, &how)?));
                }
                b"udta" | b"meta" => children.push(without_cover(data, &fourcc, body)?),
                _ => children.push(boxed(&fourcc, &data[body])),
            }
        }
        Ok(boxed(b"moov", &children.concat()))
    }
}

/// A `udta`, `meta` or `ilst` box without the cover picture in it, which ffmpeg reads as a
/// stream of its own and decodes.
fn without_cover(data: &[u8], fourcc: &[u8; 4], body: Range<usize>) -> Result<Vec<u8>, Failed> {
    let mut out = Vec::new();
    let mut start = body.start;
    // MP4 `meta` is a full box, QuickTime's is not; a QuickTime child never starts with size 0.
    if fourcc == b"meta" && u32_at(data, start) == Some(0) {
        out.extend(&data[start..start + 4]);
        start += 4;
    }
    for child in boxes(data, start..body.end) {
        let (inner, body) = child?;
        match (fourcc, &inner) {
            (b"ilst", b"covr") => {}
            (b"udta" | b"meta", b"meta" | b"ilst") => {
                out.extend(without_cover(data, &inner, body)?)
            }
            _ => out.extend(boxed(&inner, &data[body])),
        }
    }
    Ok(boxed(fourcc, &out))
}

/// The parts of an H.264 sample to keep once the NAL units of these types are gone, and those
/// whose header has the forbidden bit set: ffmpeg's split skips them before any filter sees
/// them. `None` where nothing goes, or where the sample does not split.
fn kept_nals(sample: &[u8], length_size: usize, types: &[u8]) -> Option<Vec<Range<usize>>> {
    let mut nals = Vec::new();
    crate::h264::split(sample, length_size, &mut nals).ok()?;
    let (mut kept, mut at, mut dropped) = (Vec::new(), 0, false);
    for nal in nals {
        let header = sample[nal.start];
        if header & 0x80 == 0 && !types.contains(&(header & 0x1F)) {
            continue;
        }
        dropped = true;
        let start = nal.start - length_size;
        if start > at {
            kept.push(at..start);
        }
        at = nal.end;
    }
    if !dropped {
        return None;
    }
    if at < sample.len() {
        kept.push(at..sample.len());
    }
    Some(kept)
}

/// What changes in one track of a repaired copy.
#[derive(Default)]
struct Changed {
    sizes: Option<Vec<u32>>,
    edit_list: Option<Vec<u8>>,
}

/// An edit list as ffmpeg's mov muxer writes one for a track read without its own: the whole
/// track, from its first picture on. `duration` is in the movie's timescale.
fn fresh_edit_list(duration: u64, media_time: i64) -> Vec<u8> {
    let mut elst = Vec::new();
    match (u32::try_from(duration), i32::try_from(media_time)) {
        (Ok(duration), Ok(media_time)) => {
            elst.extend([0, 0, 0, 0, 0, 0, 0, 1]);
            elst.extend(duration.to_be_bytes());
            elst.extend(media_time.to_be_bytes());
        }
        _ => {
            elst.extend([1, 0, 0, 0, 0, 0, 0, 1]);
            elst.extend(duration.to_be_bytes());
            elst.extend(media_time.to_be_bytes());
        }
    }
    elst.extend(0x0001_0000u32.to_be_bytes());
    boxed(b"edts", &boxed(b"elst", &elst))
}

/// The copy of this film as `reel repair` writes it: `ftyp`, the new `moov`, then one `mdat`
/// with every chunk of every track in the order the film has them. The cover is left behind;
/// with `new_edit_lists` each edit list gives way to a fresh one, as `-ignore_editlist 1` and
/// the muxer have it; in H.264 tracks the NAL units of `nal_types` go, and those with a broken
/// header. What is left of a sample is copied as it lies.
pub fn repaired(path: &Path, new_edit_lists: bool, nal_types: &[u8]) -> Result<Vec<Piece>, Failed> {
    let failed = |error: std::io::Error| Failed(error.to_string());
    let movie = Movie::read(path)?;
    let file = File::open(path).map_err(failed)?;
    let length = file.metadata().map_err(failed)?.len();
    let ftyp = ftyp(&file, &movie)?;

    // every chunk of every track: where it starts in the film, and the stretches it keeps
    let mut chunks: Vec<(u64, Vec<Range<u64>>)> = Vec::new();
    let mut changes: Vec<Changed> = Vec::new();
    let mut sample = Vec::new();
    for track in &movie.tracks {
        let length_size = movie
            .avc_length_size(track)
            .filter(|_| !nal_types.is_empty());
        let mut samples = movie.samples(track)?;
        let first = chunks.len();
        chunks.extend(
            samples
                .chunk_offsets()
                .into_iter()
                .map(|at| (at, Vec::new())),
        );
        let (mut new_sizes, mut changed) = (Vec::new(), false);
        let mut first_shown = i64::MAX;
        while let Some(found) = samples.next() {
            first_shown = first_shown.min(found.pts);
            let end = found.offset + u64::from(found.size);
            if end > length {
                return Err(Failed("a chunk lies outside the media data".to_string()));
            }
            let mut less = None;
            if let Some(length_size) = length_size {
                sample.resize(found.size as usize, 0);
                file.read_exact_at(&mut sample, found.offset)
                    .map_err(failed)?;
                less = kept_nals(&sample, length_size, nal_types);
            }
            changed |= less.is_some();
            let kept = less.unwrap_or_else(|| std::iter::once(0..found.size as usize).collect());
            let stretches = &mut chunks[first + samples.chunk - 1].1;
            let mut size = 0;
            for part in kept {
                size += part.len() as u32;
                let part = found.offset + part.start as u64..found.offset + part.end as u64;
                match stretches.last_mut() {
                    Some(last) if last.end == part.start => last.end = part.end,
                    _ => stretches.push(part),
                }
            }
            new_sizes.push(size);
        }
        // `samples.dts` has run through every sample: the length of the track
        let duration = u128::from(samples.dts.max(0) as u64) * u128::from(movie.timescale)
            / u128::from(track.timescale.max(1));
        changes.push(Changed {
            sizes: changed.then_some(new_sizes),
            edit_list: new_edit_lists
                .then(|| fresh_edit_list(duration as u64, first_shown.clamp(0, i64::MAX - 1))),
        });
    }
    chunks.sort_by_key(|(at, _)| *at);
    let total: u64 = chunks
        .iter()
        .flat_map(|(_, stretches)| stretches)
        .map(|part| part.end - part.start)
        .sum();
    let mdat = match u32::try_from(total + 8) {
        Ok(size) => [&size.to_be_bytes()[..], b"mdat"].concat(),
        Err(_) => [
            &1u32.to_be_bytes()[..],
            b"mdat",
            &(total + 16).to_be_bytes(),
        ]
        .concat(),
    };

    // The size of `moov` does not depend on the offsets in it: a first build measures it.
    let size = movie.repaired_moov(&|_| Some(0), &changes)?.len();
    let mut at = (ftyp.len() + size + mdat.len()) as u64;
    let mut moved = std::collections::HashMap::new();
    let mut pieces: Vec<Piece> = Vec::new();
    for (old, stretches) in chunks {
        moved.entry(old).or_insert(at);
        for part in stretches {
            at += part.end - part.start;
            match pieces.last_mut() {
                Some(Piece::Copy(last)) if last.end == part.start => last.end = part.end,
                _ => pieces.push(Piece::Copy(part)),
            }
        }
    }
    let moov = movie.repaired_moov(&|old| moved.get(&old).copied(), &changes)?;
    debug_assert_eq!(moov.len(), size);
    pieces.insert(0, Piece::Bytes([ftyp, moov, mdat].concat()));
    Ok(pieces)
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    const DATA: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data");

    fn film(name: &str) -> String {
        format!("{DATA}/{name}")
    }

    fn written(name: &str, bytes: &[u8]) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!("reel-mp4-{}-{name}", std::process::id()));
        std::fs::write(&path, bytes).unwrap();
        path
    }

    /// Renames the first box of the given type, so ffmpeg and reel both skip it.
    fn without(name: &str, fourcc: &[u8; 4]) -> Vec<u8> {
        let mut bytes = std::fs::read(film(name)).unwrap();
        let at = bytes
            .windows(4)
            .position(|window| window == fourcc)
            .unwrap();
        bytes[at..at + 4].copy_from_slice(b"free");
        bytes
    }

    fn expected(
        duration: i64,
        picture: (&'static str, u32, u32),
        audio: usize,
        subtitles: usize,
        chapters: usize,
    ) -> Probe {
        Probe {
            duration: Some(duration),
            picture: Some((Some(picture.0), Some(picture.1), Some(picture.2))),
            audio,
            subtitles,
            chapters,
        }
    }

    // Measured once with ffprobe 6.1.1 (`-show_format -show_streams -show_chapters`).
    #[test]
    fn every_test_film_probes_as_ffprobe_measured_it() {
        let cases = [
            ("one-second.mp4", expected(1, ("h264", 128, 72), 0, 0, 0)),
            (
                "one-second-of-motion.mp4",
                expected(1, ("h264", 320, 180), 0, 0, 0),
            ),
            (
                "one-second-with-subtitles.mp4",
                expected(1, ("h264", 128, 72), 0, 1, 0),
            ),
            (
                "one-second-with-timecode.mp4",
                expected(1, ("h264", 128, 72), 0, 0, 0),
            ),
            (
                "one-second-with-cover.mp4",
                expected(1, ("h264", 128, 72), 0, 0, 0),
            ),
            (
                "one-second-with-chapters.mp4",
                expected(1, ("h264", 128, 72), 0, 0, 2),
            ),
        ];
        for (name, facts) in cases {
            assert_eq!(probe(Path::new(&film(name))), Ok(facts), "{name}");
        }
    }

    #[test]
    fn streams_carry_ffprobe_codec_names_and_kinds() {
        let kinds = |name: &str| -> Vec<(Kind, Option<&'static str>)> {
            let movie = Movie::read(Path::new(&film(name))).unwrap();
            movie.streams.iter().map(|s| (s.kind, s.codec)).collect()
        };
        assert_eq!(
            kinds("one-second-with-subtitles.mp4"),
            [
                (Kind::Video, Some("h264")),
                (Kind::Subtitle, Some("mov_text"))
            ]
        );
        assert_eq!(
            kinds("one-second-with-timecode.mp4"),
            [(Kind::Video, Some("h264")), (Kind::Data, None)]
        );
        assert_eq!(
            kinds("one-second-with-cover.mp4"),
            [(Kind::Video, Some("h264")), (Kind::Video, Some("mjpeg"))]
        );
        let cover = Movie::read(Path::new(&film("one-second-with-cover.mp4"))).unwrap();
        assert_eq!(
            (cover.streams[1].width, cover.streams[1].height),
            (Some(32), Some(32))
        );
    }

    #[test]
    fn chapters_come_from_the_chapter_track_alone() {
        let path = written(
            "nochpl.mp4",
            &without("one-second-with-chapters.mp4", b"chpl"),
        );
        let facts = probe(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!((facts.chapters, facts.subtitles), (2, 0));
    }

    #[test]
    fn chapters_come_from_chpl_alone_and_the_text_track_turns_subtitle() {
        // Without `tref`, ffprobe sees a plain `mov_text` track and the Nero chapters only.
        let path = written(
            "notref.mp4",
            &without("one-second-with-chapters.mp4", b"tref"),
        );
        let facts = probe(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!((facts.chapters, facts.subtitles), (2, 1));
    }

    #[test]
    fn a_file_that_is_no_mp4_fails_with_the_ffprobe_message() {
        let whole = std::fs::read(film("one-second.mp4")).unwrap();
        for (name, bytes) in [
            ("empty.mp4", &b""[..]),
            ("text.mp4", &b"hello\n"[..]),
            ("truncated.mp4", &whole[..1000]),
        ] {
            let path = written(name, bytes);
            let outcome = probe(&path);
            std::fs::remove_file(&path).unwrap();
            assert_eq!(outcome, Err(Failed(INVALID.to_string())), "{name}");
        }
    }

    #[test]
    fn a_moov_with_a_broken_child_fails_instead_of_panicking() {
        let mut bytes = std::fs::read(film("one-second.mp4")).unwrap();
        let at = bytes
            .windows(4)
            .position(|window| window == b"trak")
            .unwrap()
            - 4;
        bytes[at..at + 4].copy_from_slice(&u32::MAX.to_be_bytes());
        let path = written("broken-trak.mp4", &bytes);
        let outcome = probe(&path);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(outcome, Err(Failed(INVALID.to_string())));
    }

    #[test]
    fn a_missing_file_fails_with_the_system_message() {
        let outcome = probe(Path::new("/nonexistent/film.mp4"));
        assert!(matches!(outcome, Err(Failed(message)) if message.contains("No such file")));
    }

    #[test]
    fn durations_round_like_python_after_ffprobe() {
        assert_eq!(seconds(419_642_880, 90_000), Some(4663));
        assert_eq!(seconds(1_500, 1_000), Some(2));
        assert_eq!(seconds(2_500, 1_000), Some(2));
        assert_eq!(seconds(2_501, 1_000), Some(3));
        // 0.4999995 s becomes 0.500000 at ffprobe's precision, and then rounds to even
        assert_eq!(seconds(4_999_995, 10_000_000), Some(0));
        assert_eq!(seconds(0, 1_000), None);
        assert_eq!(seconds(1_000, 0), None);
    }

    #[test]
    fn nero_chapters_stop_where_the_box_runs_out() {
        let two = b"\x01\x00\x00\x00\x00\x00\x00\x00\x02\
            \x00\x00\x00\x00\x00\x00\x00\x00\x03One\
            \x00\x00\x00\x00\x00\x4c\x4b\x40\x03Two";
        assert_eq!(chpl(two).len(), 2);
        assert_eq!(chpl(&two[..two.len() - 1]).len(), 1);
        assert_eq!(chpl(b"").len(), 0);
    }

    #[test]
    fn fields_follow_the_sidecar_order_and_skip_what_is_unknown() {
        let facts = Probe {
            duration: None,
            picture: None,
            audio: 1,
            subtitles: 0,
            chapters: 3,
        };
        let names: Vec<_> = facts.fields().into_iter().map(|(key, _)| key).collect();
        let keys = ["audio", "subtitles", "chapters"].map(|k| Value::Str(k.into()));
        assert_eq!(names, keys);

        let full = expected(4663, ("h264", 1280, 720), 1, 0, 0).fields();
        assert_eq!(
            Value::Map(full),
            crate::yaml::load(
                "duration: 4663\ncodec: h264\nwidth: 1280\nheight: 720\naudio: 1\nsubtitles: 0\nchapters: 0\n"
            )
            .unwrap()
        );
    }

    // Measured once with `ffprobe -show_packets`: (pts, dts, size, pos, keyframe). ffmpeg shifts
    // both times by the edit list's 1024 ticks, the tables do not.
    const MOTION_PACKETS: [(i64, i64, u32, u64, bool); 25] = [
        (0, -1024, 3065, 48, true),
        (2048, -512, 934, 3113, false),
        (1024, 0, 449, 4047, false),
        (512, 512, 303, 4496, false),
        (1536, 1024, 445, 4799, false),
        (4096, 1536, 1212, 5244, false),
        (3072, 2048, 444, 6456, false),
        (2560, 2560, 302, 6900, false),
        (3584, 3072, 330, 7202, false),
        (6144, 3584, 1122, 7532, false),
        (5120, 4096, 418, 8654, false),
        (4608, 4608, 331, 9072, false),
        (5632, 5120, 432, 9403, false),
        (8192, 5632, 1293, 9835, false),
        (7168, 6144, 446, 11128, false),
        (6656, 6656, 297, 11574, false),
        (7680, 7168, 478, 11871, false),
        (9728, 7680, 1198, 12349, false),
        (8704, 8192, 544, 13547, false),
        (9216, 8704, 614, 14091, false),
        (11776, 9216, 1263, 14705, false),
        (10752, 9728, 685, 15968, false),
        (10240, 10240, 439, 16653, false),
        (11264, 10752, 547, 17092, false),
        (12288, 11264, 808, 17639, false),
    ];

    #[test]
    fn samples_match_the_packets_ffprobe_measured() {
        let movie = Movie::read(Path::new(&film("one-second-of-motion.mp4"))).unwrap();
        let samples: Vec<_> = movie.samples(&movie.tracks[0]).unwrap().collect();
        let packets: Vec<_> = MOTION_PACKETS
            .iter()
            .map(|&(pts, dts, size, offset, keyframe)| Sample {
                offset,
                size,
                dts: dts + 1024,
                pts: pts + 1024,
                keyframe,
            })
            .collect();
        assert_eq!(samples, packets);
    }

    #[test]
    fn sample_entries_keep_the_codec_configuration_reachable() {
        let movie = Movie::read(Path::new(&film("one-second.mp4"))).unwrap();
        let entry = movie.tracks[0].sample_entry.clone().unwrap();
        let children = entry.start + 86..entry.end;
        let found: Vec<_> = boxes(&movie.moov, children).map(|b| b.unwrap().0).collect();
        assert!(found.contains(b"avcC"));
    }

    const TESTFILE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/.tmp/bbb/h264.mp4");

    // The film `make bench` fetches; run with
    // `cargo test --release --locked -- --ignored testfile`.
    #[test]
    #[ignore]
    fn testfile_probes_as_ffprobe_measured_it_within_the_time_budget() {
        let path = Path::new(TESTFILE);
        assert_eq!(
            probe(path),
            Ok(expected(1789, ("h264", 1280, 720), 1, 0, 0))
        );

        let mut times: Vec<_> = (0..50)
            .map(|_| {
                let started = Instant::now();
                probe(path).unwrap();
                started.elapsed()
            })
            .collect();
        times.sort();
        let median = times[times.len() / 2];
        println!(
            "probe of the video file: median {median:?}, best {:?}",
            times[0]
        );
        assert!(median.as_micros() <= 1_600, "median {median:?}");

        let movie = Movie::read(path).unwrap();
        let counts: Vec<_> = movie
            .tracks
            .iter()
            .map(|t| movie.samples(t).unwrap().count())
            .collect();
        assert_eq!(counts, [42_945, 83_880]);
    }

    fn two_chapters() -> Vec<Chapter> {
        ["Chapter 1", "Chapter 2"]
            .iter()
            .enumerate()
            .map(|(index, title)| Chapter {
                start: index as u64 * 500,
                end: index as u64 * 500 + 500,
                title: title.to_string(),
            })
            .collect()
    }

    /// The bytes of every sample of every track that is not data, track by track.
    fn sample_bytes(path: &Path) -> Vec<Vec<Vec<u8>>> {
        let movie = Movie::read(path).unwrap();
        let file = std::fs::read(path).unwrap();
        (0..movie.tracks.len())
            .filter(|&index| !movie.is_data(index))
            .map(|index| {
                movie
                    .samples(&movie.tracks[index])
                    .unwrap()
                    .map(|sample| {
                        let at = sample.offset as usize;
                        file[at..at + sample.size as usize].to_vec()
                    })
                    .collect()
            })
            .collect()
    }

    // Each copy was read once with ffprobe 6.1.1: two chapters 0-0.5 s and 0.5-1 s titled
    // `Chapter 1` and `Chapter 2`, a `bin_data` stream for the chapter track, the timecode track
    // gone, the duration and every packet of picture and sound as in the film.
    #[test]
    fn the_copy_carries_the_chapters_and_every_sample_of_picture_sound_and_subtitles() {
        for (name, streams) in [
            ("one-second.mp4", vec![Kind::Video]),
            ("one-second-with-timecode.mp4", vec![Kind::Video]),
            ("one-second-with-sound.mp4", vec![Kind::Video, Kind::Audio]),
            (
                "one-second-with-subtitles.mp4",
                vec![Kind::Video, Kind::Subtitle],
            ),
            ("one-second-with-cover.mp4", vec![Kind::Video, Kind::Video]),
        ] {
            let original = Path::new(DATA).join(name);
            let copy =
                std::env::temp_dir().join(format!("reel-mp4-{}-copy-{name}", std::process::id()));
            let pieces = chaptered(&original, &two_chapters()).unwrap();
            crate::copies::write_pieces(&original, &copy, &pieces).unwrap();

            let movie = Movie::read(&copy).unwrap();
            let kinds: Vec<Kind> = movie
                .streams
                .iter()
                .map(|stream| stream.kind)
                .filter(|kind| *kind != Kind::Data)
                .collect();
            assert_eq!(kinds, streams, "{name}");
            let probed = movie.probe().unwrap();
            assert_eq!(probed.chapters, 2, "{name}");
            assert_eq!(
                probed.duration,
                probe(&original).unwrap().duration,
                "{name}"
            );
            assert_eq!(movie.chpl.len(), 2, "{name}");
            assert_eq!(sample_bytes(&copy), sample_bytes(&original), "{name}");
            std::fs::remove_file(&copy).unwrap();
        }
    }

    #[test]
    fn chapters_past_the_end_of_the_film_do_not_make_it_longer() {
        let original = Path::new(DATA).join("one-second.mp4");
        let long = [Chapter {
            start: 0,
            end: 600_000,
            title: "Chapter 1".into(),
        }];
        let copy = std::env::temp_dir().join(format!("reel-mp4-{}-long.mp4", std::process::id()));
        crate::copies::write_pieces(&original, &copy, &chaptered(&original, &long).unwrap())
            .unwrap();
        let movie = Movie::read(&copy).unwrap();
        let chapters = movie.tracks.last().unwrap();
        let stts = chapters.stts.clone().unwrap();
        // one run: a single sample lasting until the film ends after 1000 ms
        assert_eq!(
            &movie.moov[stts.start + 4..stts.end],
            [0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 3, 0xE8]
        );
        std::fs::remove_file(&copy).unwrap();
    }
}

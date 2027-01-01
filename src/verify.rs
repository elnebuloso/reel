//! `verify` without a decoder: every sample of every track is taken out of the file and handed to
//! the checker of its codec, in parallel over all cores. What a checker says is worded as ffmpeg
//! says it, so an entry reads the same whichever tool wrote it.

use std::collections::HashMap;
use std::fs::File;
use std::ops::Range;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use memmap2::Mmap;
use rayon::prelude::*;

use crate::aac::Aac;
use crate::h264::H264;
use crate::hevc::Hevc;
use crate::mkv::{self, Matroska};
use crate::mp4::{self, Kind, Movie, Stream, Track};
use crate::probe;
use crate::ts::{self, TransportStream};

/// The version of the check, not of a tool. Raised when a check finds more than before, so the
/// films an older one passed are checked again. 3: bytes missing in a transport stream, slices
/// running into the next.
pub const VERSION: i64 = 3;

/// A damaged film repeats a handful of complaints; the eleventh kind has never been needed.
const KEPT_MESSAGES: usize = 10;

/// How ffmpeg's mov demuxer names itself in front of a complaint, its address already dropped.
const DEMUXER: &str = "[mov,mp4,m4a,3gp,3g2,mj2] ";

/// The samples of one track in decoding order, each handed out as one run of bytes. In MP4 and
/// Matroska a sample lies whole in the file; in a transport stream it is put together first.
pub trait Samples: Send + Sync {
    fn count(&self) -> usize;

    /// Calls `with` on the bytes of the sample with this index.
    fn read(&self, index: usize, with: &mut dyn FnMut(&[u8]));
}

/// Samples lying whole in the mapped file.
pub struct Ranges<'a> {
    pub data: &'a [u8],
    pub ranges: &'a [Range<usize>],
}

impl Samples for Ranges<'_> {
    fn count(&self) -> usize {
        self.ranges.len()
    }

    fn read(&self, index: usize, with: &mut dyn FnMut(&[u8])) {
        with(&self.data[self.ranges[index].clone()]);
    }
}

/// The samples of a track until `stop` says so; from then on none is read any more.
struct Until<'a> {
    samples: &'a dyn Samples,
    stop: &'a Stop,
}

impl Samples for Until<'_> {
    fn count(&self) -> usize {
        self.samples.count()
    }

    fn read(&self, index: usize, with: &mut dyn FnMut(&[u8])) {
        if !(self.stop)() {
            self.samples.read(index, with);
        }
    }
}

/// Checks the samples of one track. A codec plugs in here; the samples arrive in parallel, so
/// one sample is all a checker sees, after `prepare` has seen all of them in order.
pub trait Codec: Send + Sync {
    /// Takes in what one sample leaves for the next, such as parameter sets sent in the stream.
    fn prepare(&mut self, _samples: &dyn Samples) {}

    /// Adds every complaint about the sample with this index, in ffmpeg's words with its
    /// `[name] ` in front.
    fn check(&self, index: usize, sample: &[u8], complaints: &mut Vec<String>);

    /// What only shows once every sample was checked, because one builds on the one before it:
    /// each complaint with the index of its sample, in order.
    fn finish(&self) -> Vec<(usize, String)> {
        Vec::new()
    }
}

/// Whether the slices of a picture cover each of its `expected` blocks once, in whatever order
/// they came. One with a bent bit can run on into the next and still parse.
pub fn tiled(covered: &mut [Range<usize>], expected: usize) -> bool {
    covered.sort_unstable_by_key(|slice| slice.start);
    let mut next = 0;
    let gapless = covered.iter().all(|slice| {
        let fits = slice.start == next;
        next = slice.end;
        fits
    });
    gapless && next == expected
}

/// ffmpeg's wording for a feature it does not decode, which it asks a sample for.
pub fn request_sample(what: &str) -> String {
    format!(
        "{} is not implemented. Update your FFmpeg version to the newest one from Git. If the \
         problem still occurs, it means that your file has a feature which has not been \
         implemented.\nIf you want to help, upload a sample of this file to \
         https://streams.videolan.org/upload/ and contact the ffmpeg-devel mailing list. \
         (ffmpeg-devel@ffmpeg.org)",
        what
    )
}

/// ffmpeg's wording for a feature it does not decode, without asking for a sample.
pub fn missing_feature(what: &str) -> String {
    let asked = request_sample(what);
    asked.split('\n').next().unwrap_or_default().to_string()
}

/// What `verify` found in a film: the first complaint as headline, and each kind with its count.
#[derive(Debug, PartialEq)]
pub struct Finding {
    pub error: String,
    pub messages: Vec<(usize, String)>,
}

#[derive(Debug, PartialEq)]
pub enum Verdict {
    Clean,
    Found(Finding),
}

/// One complaint and where it came from: the stream, as ffmpeg numbers it, and the presentation
/// time of the sample it was made in, in seconds from the start of the film. What the container
/// says about itself has neither, and a cover picture has no time.
#[derive(Debug, PartialEq)]
pub struct Said {
    pub stream: Option<usize>,
    pub at: Option<f64>,
    pub text: String,
}

impl Said {
    fn container(text: String) -> Said {
        Said {
            stream: None,
            at: None,
            text,
        }
    }
}

/// Everything `verify` says about a film: its streams, which of them reel has a checker for,
/// and each complaint in the order it was made.
#[derive(Debug, Default)]
pub struct Look {
    /// The container, where reel cannot read it and so knows nothing of what is inside.
    pub unread: Option<&'static str>,
    pub streams: Vec<Stream>,
    pub checked: Vec<usize>,
    pub said: Vec<Said>,
}

/// What of a film reel could not check.
#[derive(Debug, PartialEq)]
pub enum Unchecked {
    /// All of it: reel cannot read the container.
    Container(&'static str),
    /// A picture or sound track reel has no checker for, by ffmpeg's number for the stream.
    Track {
        stream: usize,
        kind: Kind,
        codec: Option<&'static str>,
    },
}

impl Look {
    /// The container reel cannot read, or the tracks a full decode would have looked at and reel
    /// did not. Subtitles, timecodes and attached pictures are none of them.
    pub fn unchecked(&self) -> Vec<Unchecked> {
        if let Some(container) = self.unread {
            return vec![Unchecked::Container(container)];
        }
        self.streams
            .iter()
            .enumerate()
            .filter(|(index, stream)| {
                matches!(stream.kind, Kind::Video | Kind::Audio)
                    && !stream.attached
                    && !self.checked.contains(index)
            })
            .map(|(stream, found)| Unchecked::Track {
                stream,
                kind: found.kind,
                codec: found.codec,
            })
            .collect()
    }

    fn failed(why: String) -> Look {
        Look {
            said: vec![Said::container(why)],
            ..Look::default()
        }
    }
}

/// Checks the film at `path`, read as the container its first bytes name. Without `deep` the
/// picture and sound data behind each slice header and each first ics_info is left unread: the
/// entropy decoding there is what takes a minute.
#[cfg(test)]
pub fn check(path: &Path, deep: bool) -> Verdict {
    check_until(path, deep, &|| false, &AtomicU64::new(0))
        .expect("never stopped")
        .0
}

/// `check` with what it could not check, given up as soon as `stop` says so, between two samples: `None` then. Adds the bytes
/// of each sample looked at to `read`, for a display to tell how far the check got.
pub fn check_until(
    path: &Path,
    deep: bool,
    stop: &Stop,
    read: &AtomicU64,
) -> Option<(Verdict, Vec<Unchecked>)> {
    let look = look_until(path, deep, stop, read);
    // Once true, `stop` stays true: a sample left unread shows here.
    (!stop()).then(|| {
        let unchecked = look.unchecked();
        let said = look.said.into_iter().map(|said| said.text).collect();
        (verdict(said), unchecked)
    })
}

/// Whether a check is to be given up: the run was interrupted, or its budget has ended.
pub type Stop = dyn Fn() -> bool + Sync;

/// What `check` finds, each complaint kept with its stream and time.
pub fn look(path: &Path, deep: bool) -> Look {
    look_until(path, deep, &|| false, &AtomicU64::new(0))
}

fn look_until(path: &Path, deep: bool, stop: &Stop, read: &AtomicU64) -> Look {
    match probe::container(path) {
        Some(name @ ("avi" | "asf")) => Look {
            unread: Some(name),
            ..Look::default()
        },
        Some("matroska") => matroska(path, deep, stop, read),
        Some("mpegts") => transport_stream(path, deep, stop, read),
        _ => movie(path, deep, stop, read),
    }
}

fn movie(path: &Path, deep: bool, stop: &Stop, read: &AtomicU64) -> Look {
    let movie = match Movie::read(path) {
        Ok(movie) => movie,
        Err(mp4::Failed(why)) => return Look::failed(why),
    };
    let mapped = File::open(path).and_then(|file| {
        // SAFETY: the map is only read, and only while this call runs; a film rewritten under a
        // running check is undefined here as it is garbage for any decoder.
        unsafe { Mmap::map(&file) }
    });
    let (checked, said) = match mapped {
        Ok(data) => complaints(&movie, &data, deep, stop, read),
        Err(error) => (Vec::new(), vec![Said::container(error.to_string())]),
    };
    Look {
        streams: movie.streams,
        checked,
        said,
        ..Look::default()
    }
}

/// A track's checker, its samples, and the presentation time of each sample in seconds from the
/// start of the film, where it has one.
struct Job<'a> {
    stream: usize,
    codec: Box<dyn Codec>,
    samples: Box<dyn Samples + 'a>,
    times: Vec<Option<f64>>,
}

/// A track's checker, or what the track says about itself instead.
type Checker = Result<Box<dyn Codec>, String>;

/// The streams checked and every complaint about the film, track by track, in sample order
/// within a track.
fn complaints(
    movie: &Movie,
    data: &[u8],
    deep: bool,
    stop: &Stop,
    read: &AtomicU64,
) -> (Vec<usize>, Vec<Said>) {
    let end = data.len() as u64;
    // per track, its checker or what it says about itself, and the ranges and times of its samples
    let mut codecs: Vec<(usize, Checker)> = Vec::new();
    let mut ranges: Vec<Vec<Range<usize>>> = Vec::new();
    let mut times: Vec<Vec<Option<f64>>> = Vec::new();
    // ffmpeg stops reading at the first sample that starts past the end of the file.
    let mut missing: Option<(u64, usize)> = None;
    for (index, track) in movie.tracks.iter().enumerate() {
        let samples = match movie.samples(track) {
            Ok(samples) => samples,
            Err(mp4::Failed(why)) => {
                codecs.push((index, Err(why)));
                ranges.push(Vec::new());
                times.push(Vec::new());
                continue;
            }
        };
        let codec = codec_for(movie, track, index, deep);
        let mut present = Vec::new();
        let mut played = Vec::new();
        for sample in samples {
            if sample.offset >= end {
                if missing.is_none_or(|(offset, _)| sample.offset < offset) {
                    missing = Some((sample.offset, index));
                }
            } else if codec.is_some() {
                // A sample running past the end reaches the decoder cut short, as from ffmpeg.
                let stop = (sample.offset + u64::from(sample.size)).min(end);
                present.push(sample.offset as usize..stop as usize);
                // before any edit list, so up to a few frames later than ffmpeg plays it
                played.push(
                    (track.timescale > 0).then(|| sample.pts as f64 / f64::from(track.timescale)),
                );
            }
        }
        if let Some(codec) = codec {
            codecs.push((index, Ok(codec)));
            ranges.push(present);
            times.push(played);
        }
    }
    let checked = codecs.iter().map(|(stream, _)| *stream).collect();
    let jobs = codecs
        .into_iter()
        .zip(&ranges)
        .zip(times)
        .map(|(((stream, codec), ranges), times)| match codec {
            Ok(codec) => Ok(Job {
                stream,
                codec,
                samples: Box::new(Ranges { data, ranges }),
                times,
            }),
            Err(why) => Err(Said {
                stream: Some(stream),
                at: None,
                text: why,
            }),
        })
        .collect();
    // ffmpeg 6.1 says both of every cover picture in an MP4, measured on a jpeg and a png
    // cover, whole ones too, and names stream 0 whichever stream the cover is
    let covers: Vec<_> = movie
        .streams
        .iter()
        .enumerate()
        .filter(|(_, stream)| stream.track.is_none())
        .collect();
    let mut said: Vec<Said> = covers
        .iter()
        .map(|_| Said::container(format!("{DEMUXER}stream 0, timescale not set")))
        .collect();
    said.extend(run(jobs, stop, read));
    for (stream, cover) in covers {
        if cover.codec == Some("mjpeg") {
            said.push(Said {
                stream: Some(stream),
                at: None,
                text: "[mjpeg] EOI missing, emulating".to_string(),
            });
        }
    }
    if let Some((offset, index)) = missing {
        said.push(Said::container(format!(
            "{DEMUXER}stream {index}, offset 0x{offset:x}: partial file"
        )));
    }
    (checked, said)
}

/// Checks every track's samples, the tracks side by side, so sound is checked while the
/// picture still is.
fn run(jobs: Vec<Result<Job, Said>>, stop: &Stop, read: &AtomicU64) -> Vec<Said> {
    jobs.into_par_iter()
        .map(|job| match job {
            Err(said) => vec![said],
            Ok(mut job) => {
                job.codec.prepare(&Until {
                    samples: &*job.samples,
                    stop,
                });
                let job = &job;
                let found: Vec<(usize, String)> = (0..job.samples.count())
                    .into_par_iter()
                    .flat_map_iter(|index| {
                        let mut found = Vec::new();
                        if !stop() {
                            job.samples.read(index, &mut |sample| {
                                job.codec.check(index, sample, &mut found);
                                read.fetch_add(sample.len() as u64, Ordering::Relaxed);
                            });
                        }
                        found.into_iter().map(move |text| (index, text))
                    })
                    .collect();
                let mut all = if stop() {
                    Vec::new()
                } else {
                    job.codec.finish()
                };
                // the stable sort keeps what `finish` says in front of a frame's own failure,
                // which came after it
                all.extend(found);
                all.sort_by_key(|&(index, _)| index);
                all.into_iter()
                    .map(|(index, text)| Said {
                        stream: Some(job.stream),
                        at: job.times[index],
                        text,
                    })
                    .collect()
            }
        })
        .collect::<Vec<Vec<Said>>>()
        .into_iter()
        .flatten()
        .collect()
}

fn matroska(path: &Path, deep: bool, stop: &Stop, read: &AtomicU64) -> Look {
    let film = match Matroska::read(path) {
        Ok(film) => film,
        Err(mp4::Failed(why)) => return Look::failed(why),
    };
    let (frames, container) = film.frames(stop);
    let mut said: Vec<Said> = container.into_iter().map(Said::container).collect();
    let ranges: Vec<Vec<Range<usize>>> = frames
        .iter()
        .map(|frames| {
            frames
                .iter()
                .map(|frame| frame.offset as usize..(frame.offset + u64::from(frame.size)) as usize)
                .collect()
        })
        .collect();
    let scale = film.timestamp_scale as f64 / 1e9;
    let streams = film.streams();
    let jobs: Vec<_> = streams
        .iter()
        .enumerate()
        .filter_map(|(stream, found)| {
            let index = found.track?;
            let codec = matroska_codec(&film, &film.tracks[index], stream, deep)?;
            // a frame laced behind the first of its block has no time of its own: the block's
            let mut last = None;
            let times = frames[index]
                .iter()
                .map(|frame| {
                    last = frame.pts.map(|pts| pts as f64 * scale).or(last);
                    last
                })
                .collect();
            Some(Ok(Job {
                stream,
                codec,
                samples: Box::new(Ranges {
                    data: &film.data,
                    ranges: &ranges[index],
                }),
                times,
            }))
        })
        .collect();
    let checked = jobs.iter().flatten().map(|job| job.stream).collect();
    said.extend(run(jobs, stop, read));
    Look {
        streams,
        checked,
        said,
        ..Look::default()
    }
}

/// The checker for a Matroska track's codec, from its codec ID and private data; `None` where
/// reel has none yet. `stream` is ffmpeg's number for the track.
fn matroska_codec(
    film: &Matroska,
    track: &mkv::Track,
    stream: usize,
    deep: bool,
) -> Option<Box<dyn Codec>> {
    // shortcut: compressed or header-stripped frames are left unchecked; undo the encoding
    // when a film in the collection carries one
    if track.encoded {
        return None;
    }
    let private = &film.data[track.codec_private.clone()];
    match track.codec_id.as_str() {
        "V_MPEG4/ISO/AVC" => Some(Box::new(H264::new(stream, private, deep))),
        "V_MPEGH/ISO/HEVC" => Some(Box::new(Hevc::new(stream, private, deep))),
        // shortcut: an AAC track without an AudioSpecificConfig, from old muxers naming the
        // profile in the codec ID, is left unchecked
        id if id.starts_with("A_AAC") && !private.is_empty() => {
            Some(Box::new(Aac::new(stream, private, deep)?))
        }
        _ => None,
    }
}

fn transport_stream(path: &Path, deep: bool, stop: &Stop, read: &AtomicU64) -> Look {
    let stream = match TransportStream::read(path) {
        Ok(stream) => stream,
        Err(mp4::Failed(why)) => return Look::failed(why),
    };
    let (units, container) = stream.units(stop);
    let mut said: Vec<Said> = container.into_iter().map(Said::container).collect();
    let streams = stream.streams();
    // the 90 kHz clock starts anywhere; ffmpeg counts from the earliest first PTS of all tracks
    // shortcut: a clock that wraps within the film puts what follows at a wrong time; unwrap it
    // once a film does
    let start = stream.start().unwrap_or(0);
    let jobs: Vec<_> = units
        .into_iter()
        .enumerate()
        .filter_map(|(index, units)| {
            let codec: Box<dyn Codec> =
                match (stream.tracks[index].stream_type, streams[index].codec) {
                    (_, Some("h264")) => Box::new(H264::new(index, &[], deep)),
                    (_, Some("hevc")) => Box::new(Hevc::new(index, &[], deep)),
                    (0x0F, _) => Box::new(Adts(Aac::new(index, &[], deep)?)),
                    _ => return None,
                };
            let times = units
                .pts()
                .map(|pts| pts.map(|pts| (pts - start) as f64 / 90_000.0))
                .collect();
            Some(Ok(Job {
                stream: index,
                codec,
                samples: Box::new(units),
                times,
            }))
        })
        .collect();
    let checked = jobs.iter().flatten().map(|job| job.stream).collect();
    said.extend(run(jobs, stop, read));
    Look {
        streams,
        checked,
        said,
        ..Look::default()
    }
}

/// AAC in ADTS as a transport stream carries it: several frames to a PES packet, each handed to
/// the decoder on its own, as ffmpeg's parser does.
struct Adts(Aac);

impl Codec for Adts {
    fn prepare(&mut self, samples: &dyn Samples) {
        if samples.count() == 0 {
            return;
        }
        samples.read(0, &mut |pes| {
            self.0.prepare(&Ranges {
                data: pes,
                ranges: &ts::adts_frames(pes),
            });
        });
    }

    fn check(&self, index: usize, sample: &[u8], complaints: &mut Vec<String>) {
        for (n, frame) in ts::adts_frames(sample).into_iter().enumerate() {
            self.0.check_part(index, n, &sample[frame], complaints);
        }
    }

    fn finish(&self) -> Vec<(usize, String)> {
        self.0.finish()
    }
}

/// The checker for a track's codec, from its sample entry; `None` where reel has none yet.
/// `stream` is the track's index, ffmpeg's number for it.
fn codec_for(movie: &Movie, track: &Track, stream: usize, deep: bool) -> Option<Box<dyn Codec>> {
    let entry = &movie.moov[track.sample_entry.clone()?];
    if entry.get(4..8)? == b"mp4a" {
        let (kind, config) = mp4::esds(entry, mp4::sound_children(entry))?;
        if !matches!(kind, 0x40 | 0x66..=0x68) {
            return None;
        }
        return Some(Box::new(Aac::new(stream, config, deep)?));
    }
    let config = match entry.get(4..8)? {
        b"avc1" | b"avc2" | b"avc3" | b"avc4" => b"avcC",
        b"hvc1" | b"hev1" | b"dvh1" | b"dvhe" => b"hvcC",
        _ => return None,
    };
    // visual sample entry: 8 header + 78 fields, then the child boxes
    let (_, body) = mp4::boxes(entry, 86.min(entry.len())..entry.len())
        .filter_map(Result::ok)
        .find(|(fourcc, _)| fourcc == config)?;
    if config == b"avcC" {
        return Some(Box::new(H264::new(stream, &entry[body], deep)));
    }
    Some(Box::new(Hevc::new(stream, &entry[body], deep)))
}

/// The kinds of complaint and how often each came,
/// most frequent first, ties in the order they first came; the headline is the first kind.
fn verdict(said: Vec<String>) -> Verdict {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    let mut kinds: Vec<&str> = Vec::new();
    for text in &said {
        let count = counts.entry(text).or_insert(0);
        if *count == 0 {
            kinds.push(text);
        }
        *count += 1;
    }
    // a stable sort keeps first appearance among equal counts, as `Counter.most_common` does
    kinds.sort_by_key(|text| std::cmp::Reverse(counts[text]));
    let messages: Vec<(usize, String)> = kinds
        .into_iter()
        .take(KEPT_MESSAGES)
        .map(|text| (counts[text], text.to_string()))
        .collect();
    match messages.first() {
        None => Verdict::Clean,
        Some((_, headline)) => Verdict::Found(Finding {
            error: headline.clone(),
            messages,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collection::tests::scratch;

    const DATA: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data");

    fn film(name: &str) -> String {
        format!("{DATA}/{name}")
    }

    /// What ffmpeg's split of a sample into NAL units says, without the decoder's name.
    fn split(length_size: usize, sample: &[u8]) -> Vec<String> {
        crate::h264::split(sample, length_size, &mut Vec::new())
            .err()
            .unwrap_or_default()
    }

    #[test]
    fn a_check_counts_the_bytes_of_every_sample_and_no_more_than_the_file() {
        for name in [
            "one-second-of-motion.mp4",
            "one-second-of-motion.mkv",
            "fifth-of-a-second-with-sound.ts",
        ] {
            let path = film(name);
            let read = AtomicU64::new(0);

            check_until(Path::new(&path), true, &|| false, &read);

            let size = std::fs::metadata(&path).unwrap().len();
            let read = read.into_inner();
            assert!(read > size / 2 && read <= size, "{name}: {read} of {size}");
        }
    }

    #[test]
    fn a_check_given_up_has_no_verdict() {
        for name in [
            "one-second-of-motion.mp4",
            "one-second-of-motion.mkv",
            "fifth-of-a-second-with-sound.ts",
        ] {
            let path = film(name);
            assert_eq!(
                check_until(Path::new(&path), true, &|| true, &AtomicU64::new(0)),
                None,
                "{name}"
            );
            assert_eq!(
                check_until(Path::new(&path), true, &|| false, &AtomicU64::new(0)),
                Some((check(Path::new(&path), true), Vec::new())),
                "{name}"
            );
        }
    }

    /// Counts the samples `prepare` gets to see.
    struct Counting(std::sync::Arc<AtomicU64>);

    impl Codec for Counting {
        fn prepare(&mut self, samples: &dyn Samples) {
            for index in 0..samples.count() {
                samples.read(index, &mut |_| {
                    self.0.fetch_add(1, Ordering::Relaxed);
                });
            }
        }

        fn check(&self, _: usize, _: &[u8], _: &mut Vec<String>) {}
    }

    #[test]
    fn a_check_given_up_reads_no_further_sample_ahead_of_the_check_either() {
        let ranges = [0..1, 1..2, 2..3, 3..4];
        for (stop_after, expected) in [(0, 0), (2, 2), (9, 4)] {
            let seen = std::sync::Arc::new(AtomicU64::new(0));
            let job = Job {
                stream: 0,
                codec: Box::new(Counting(seen.clone())),
                samples: Box::new(Ranges {
                    data: &[0; 4],
                    ranges: &ranges,
                }),
                times: vec![None; 4],
            };
            let so_far = seen.clone();
            let stop = move || so_far.load(Ordering::Relaxed) >= stop_after;

            run(vec![Ok(job)], &stop, &AtomicU64::new(0));

            assert_eq!(seen.load(Ordering::Relaxed), expected);
        }
    }

    #[test]
    fn a_container_given_up_is_not_walked_through() {
        let stream = TransportStream::read(Path::new(&film("fifth-of-a-second-with-sound.ts")));
        let stream = stream.unwrap();
        let units = stream.units(&|| true).0;
        assert!(units.iter().all(|units| units.count() == 0));

        let matroska = Matroska::read(Path::new(&film("one-second-of-motion.mkv"))).unwrap();
        let frames = matroska.frames(&|| true).0;
        assert!(frames.iter().all(Vec::is_empty));
    }

    #[test]
    fn nal_units_that_fill_the_sample_say_nothing() {
        let sample = [0, 0, 0, 2, 0x65, 1, 0, 0, 0, 1, 0x41, 0, 0];
        // fewer than four bytes left over are ignored, as ffmpeg's split loop does
        assert!(split(4, &sample).is_empty());
        assert!(split(2, &[0, 3, 1, 2, 3, 0, 2, 4, 5]).is_empty());
    }

    #[test]
    fn a_nal_unit_longer_than_the_sample_is_named_like_ffmpeg_does() {
        assert_eq!(
            split(4, &[0, 0, 0, 9, 0x65, 1, 2, 3]),
            [
                "Invalid NAL unit size (9 > 4).",
                "Error splitting the input into NAL units."
            ]
        );
    }

    #[test]
    fn a_zero_or_negative_size_is_invalid_too() {
        assert_eq!(
            split(4, &[0, 0, 0, 0, 1, 2, 3, 4])[0],
            "Invalid NAL unit size (0 > 4)."
        );
        assert_eq!(
            split(4, &[0xFF, 0xFF, 0xFF, 0xFF, 1, 2, 3, 4])[0],
            "Invalid NAL unit size (-1 > 4)."
        );
    }

    #[test]
    fn a_length_field_without_room_behind_it_only_fails_the_split() {
        assert_eq!(
            split(4, &[0, 0, 0, 2, 1, 2, 0, 0, 0, 1]),
            ["Error splitting the input into NAL units."]
        );
    }

    #[test]
    fn complaints_are_counted_most_frequent_first_and_cut_at_ten() {
        let said: Vec<String> = (0..15)
            .flat_map(|n| std::iter::repeat_n(format!("kind {n}"), 20 - n))
            .collect();
        let Verdict::Found(finding) = verdict(said) else {
            panic!("expected a finding");
        };
        assert_eq!(finding.messages.len(), 10);
        assert_eq!(finding.messages[0], (20, "kind 0".to_string()));
        assert_eq!(finding.error, "kind 0");
    }

    #[test]
    fn equal_counts_keep_the_order_they_came_in() {
        let said = ["b", "a", "a", "b", "c"].map(String::from).to_vec();
        let Verdict::Found(finding) = verdict(said) else {
            panic!("expected a finding");
        };
        let order: Vec<_> = finding.messages.iter().map(|(_, t)| t.as_str()).collect();
        assert_eq!(order, ["b", "a", "c"]);
    }

    #[test]
    fn every_intact_test_film_verifies_clean() {
        for name in [
            "one-second.mp4",
            "one-second-of-motion.mp4",
            "one-second-with-subtitles.mp4",
            "one-second-with-timecode.mp4",
            "one-second-with-chapters.mp4",
            "one-second-cavlc.mp4",
            "one-second-interlaced.mp4",
            "one-second-with-sound.mp4",
            "one-second-he-aac.mp4",
            "one-second-he-aac-v2.mp4",
            "one-second-of-motion.mkv",
            "one-second-with-chapters.mkv",
            "fifth-of-a-second-with-sound.ts",
            "one-second-hevc.mp4",
            "one-second-hevc-444.mkv",
            "fifth-of-a-second-hevc.ts",
        ] {
            for deep in [true, false] {
                assert_eq!(
                    check(Path::new(&film(name)), deep),
                    Verdict::Clean,
                    "{name}"
                );
            }
        }
    }

    /// Stream, kind and codec of each track of a film reel has no checker for.
    fn unchecked(path: &Path) -> Vec<(usize, Kind, Option<&'static str>)> {
        look(path, false)
            .unchecked()
            .iter()
            .map(|found| match found {
                Unchecked::Track {
                    stream,
                    kind,
                    codec,
                } => (*stream, *kind, *codec),
                Unchecked::Container(name) => panic!("{name} is not read"),
            })
            .collect()
    }

    #[test]
    fn sound_and_picture_without_a_checker_are_named_in_every_container() {
        for (name, expected) in [
            (
                "one-second-with-ac3.mp4",
                vec![(1, Kind::Audio, Some("ac3"))],
            ),
            (
                "one-second-mpeg2-with-mp3.mkv",
                vec![
                    (0, Kind::Video, Some("mpeg2video")),
                    (1, Kind::Audio, Some("mp3")),
                ],
            ),
            (
                "fifth-of-a-second-with-dts.m2ts",
                vec![(1, Kind::Audio, Some("dts"))],
            ),
        ] {
            assert_eq!(unchecked(Path::new(&film(name))), expected, "{name}");
            assert_eq!(check(Path::new(&film(name)), true), Verdict::Clean);
        }
    }

    #[test]
    fn what_no_full_decode_looks_at_is_not_unchecked() {
        for name in [
            "one-second-with-subtitles.mp4",
            "one-second-with-timecode.mp4",
            "one-second-with-cover.mp4",
            "one-second-with-chapters.mp4",
            "one-second-with-chapters.mkv",
        ] {
            assert_eq!(unchecked(Path::new(&film(name))), [], "{name}");
        }
    }

    #[test]
    fn pictures_of_a_chapter_list_are_not_unchecked_but_the_same_track_in_the_film_is() {
        // the text track of the chapters turned into jpeg pictures, as iTunes films carry them
        let pictures = |bytes: &mut Vec<u8>| {
            for (from, to) in [
                (b"\0\0\0\0text", b"\0\0\0\0vide"),
                (b"\0\0\0Otext", b"\0\0\0Ojpeg"),
            ] {
                let at = bytes.windows(8).position(|w| w == from).unwrap();
                bytes[at..at + 8].copy_from_slice(to);
            }
        };
        let listed = changed("one-second-with-chapters.mp4", "listed", pictures);
        assert_eq!(unchecked(&listed), []);
        let unlisted = changed("one-second-with-chapters.mp4", "unlisted", |bytes| {
            pictures(bytes);
            let at = bytes.windows(4).position(|w| w == b"tref").unwrap();
            bytes[at..at + 4].copy_from_slice(b"free");
        });
        assert_eq!(unchecked(&unlisted), [(1, Kind::Video, Some("mjpeg"))]);
    }

    // Measured once with `ffmpeg -v warning -i one-second-with-cover.mp4 -map 0 -f null -`.
    #[test]
    fn a_cover_picture_is_complained_about_as_ffmpeg_does() {
        for deep in [true, false] {
            let Verdict::Found(finding) =
                check(Path::new(&film("one-second-with-cover.mp4")), deep)
            else {
                panic!("expected a finding");
            };
            assert_eq!(
                finding.messages,
                [
                    (
                        1,
                        "[mov,mp4,m4a,3gp,3g2,mj2] stream 0, timescale not set".to_string()
                    ),
                    (1, "[mjpeg] EOI missing, emulating".to_string()),
                ]
            );
        }
    }

    /// A copy of a test film with `length` bytes flipped from `start` on.
    fn bent(name: &str, start: usize, length: usize) -> std::path::PathBuf {
        let mut bytes = std::fs::read(film(name)).unwrap();
        let end = (start + length).min(bytes.len());
        for byte in &mut bytes[start..end] {
            *byte ^= 0xFF;
        }
        // tests running in parallel may bend the same film at the same place
        static BENDS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let bend = BENDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = scratch(&format!("verify_bent_{name}_{start}_{bend}")).join(name);
        std::fs::write(&path, bytes).unwrap();
        path
    }

    fn texts(path: &Path) -> Vec<String> {
        match check(path, true) {
            Verdict::Found(finding) => finding.messages.into_iter().map(|(_, text)| text).collect(),
            other => panic!("expected a finding, got {other:?}"),
        }
    }

    #[test]
    fn damage_the_decoder_only_whispers_about_is_still_a_finding() {
        let size = std::fs::metadata(film("one-second-of-motion.mp4"))
            .unwrap()
            .len();
        let said = texts(&bent(
            "one-second-of-motion.mp4",
            (size as f64 * 0.45) as usize,
            200,
        ));
        assert!(
            said.contains(&"[vist#0:0/h264] corrupt decoded frame".to_string()),
            "{said:?}"
        );
    }

    #[test]
    fn bent_bytes_in_a_still_picture_are_named_as_ffmpeg_names_them() {
        let said = texts(&bent("one-second.mp4", 1000, 1000));
        assert_eq!(
            said[0],
            "[h264] top block unavailable for requested intra mode -1"
        );
        assert!(said[1].starts_with("[h264] error while decoding MB 7 0, bytestream "));
    }

    #[test]
    fn bent_bytes_in_a_cavlc_picture_are_named_as_ffmpeg_names_them() {
        let size = std::fs::metadata(film("one-second-cavlc.mp4"))
            .unwrap()
            .len();
        let said = texts(&bent("one-second-cavlc.mp4", size as usize / 2, 200));
        assert_eq!(said[0], "[h264] mb_type 1794 in B slice too large at 3 2");
        assert_eq!(said[1], "[h264] error while decoding MB 3 2");
    }

    #[test]
    fn bent_bytes_in_a_sound_frame_are_named_as_ffmpeg_names_them() {
        let said = texts(&bent("one-second-with-sound.mp4", 2800, 4));
        assert_eq!(
            said,
            [
                "[aac] invalid band type",
                "[aist#0:1/aac] Error submitting packet to decoder: Invalid data found when \
                 processing input"
            ]
        );
    }

    #[test]
    fn bent_bytes_in_the_sbr_of_he_aac_are_a_finding_only_the_deep_check_makes() {
        const RESET: &str = "[aac] SBR reset failed. Switching SBR to pure upsampling mode.";
        for (name, start, expected) in [
            (
                "one-second-he-aac.mp4",
                3069,
                &["[aac] env_facs_q 254 is invalid"][..],
            ),
            (
                "one-second-he-aac.mp4",
                4887,
                &["[aac] Start frequency border too high: 33", RESET],
            ),
            ("one-second-he-aac-v2.mp4", 3339, &["[aac] illegal iid"]),
        ] {
            let path = bent(name, start, 4);
            assert_eq!(texts(&path), expected, "{name} at {start}");
            assert_eq!(check(&path, false), Verdict::Clean, "{name} at {start}");
        }
    }

    #[test]
    fn bent_bytes_in_an_interlaced_picture_are_a_finding() {
        let size = std::fs::metadata(film("one-second-interlaced.mp4"))
            .unwrap()
            .len();
        let said = texts(&bent(
            "one-second-interlaced.mp4",
            (size as f64 * 0.8) as usize,
            200,
        ));
        assert!(
            said.iter()
                .any(|text| text.contains("error while decoding MB")),
            "{said:?}"
        );
    }

    #[test]
    fn bent_bytes_in_an_hevc_picture_are_a_finding_only_the_deep_check_makes() {
        for (name, at, broken) in [
            (
                "one-second-of-motion.mkv",
                0.45,
                "[hevc] error while decoding CTB 9 3",
            ),
            (
                "one-second-hevc.mp4",
                0.45,
                "[hevc] error while decoding CTB 4 1",
            ),
            (
                "one-second-hevc-444.mkv",
                0.3,
                "[hevc] error while decoding CTB 4 2",
            ),
        ] {
            let size = std::fs::metadata(film(name)).unwrap().len();
            let path = bent(name, (size as f64 * at) as usize, 200);
            assert_eq!(
                texts(&path),
                [broken, "[vist#0:0/hevc] corrupt decoded frame"],
                "{name}"
            );
            // ffmpeg says nothing here at all; the quick check neither
            assert_eq!(check(&path, false), Verdict::Clean, "{name}");
        }
    }

    /// Stream and time of each complaint about a film.
    fn places(path: &Path) -> Vec<(Option<usize>, Option<f64>)> {
        look(path, true)
            .said
            .iter()
            .map(|said| (said.stream, said.at))
            .collect()
    }

    #[test]
    fn every_complaint_keeps_its_track_and_the_time_of_its_sample() {
        for name in ["one-second-of-motion.mp4", "one-second-of-motion.mkv"] {
            let size = std::fs::metadata(film(name)).unwrap().len();
            let path = bent(name, (size as f64 * 0.45) as usize, 200);
            assert_eq!(places(&path), [(Some(0), Some(0.48)); 2], "{name}");
        }
        // the third AAC frame of the sound track, after the picture's track 0
        let path = bent("one-second-with-sound.mp4", 2800, 4);
        assert_eq!(places(&path), [(Some(1), Some(2048.0 / 48000.0)); 2]);
    }

    #[test]
    fn what_the_transport_stream_says_belongs_to_no_track_and_no_time() {
        let path = bent("fifth-of-a-second-with-sound.ts", 3788, 200);
        // the sound's one PES packet starts the film: its PTS 131110 is before the picture's
        assert_eq!(
            places(&path),
            [
                (None, None),
                (None, None),
                (None, None),
                (Some(1), Some(0.0)),
                (Some(1), Some(0.0)),
                (Some(1), Some(0.0)),
            ]
        );
    }

    #[test]
    fn a_cover_picture_is_a_track_without_a_time_and_the_demuxer_is_none() {
        let looked = look(Path::new(&film("one-second-with-cover.mp4")), true);
        assert_eq!(looked.checked, [0]);
        assert_eq!(
            looked
                .said
                .iter()
                .map(|said| (said.stream, said.at))
                .collect::<Vec<_>>(),
            [(None, None), (Some(1), None)]
        );
    }

    /// A test film's bytes as changed by `change`, written to a scratch file.
    fn changed(name: &str, case: &str, change: impl FnOnce(&mut Vec<u8>)) -> std::path::PathBuf {
        let mut bytes = std::fs::read(film(name)).unwrap();
        change(&mut bytes);
        let path = scratch(&format!("verify_{case}")).join(name);
        std::fs::write(&path, bytes).unwrap();
        path
    }

    /// The complaints about a film, the same in both depths.
    fn container_texts(path: &Path) -> Vec<String> {
        let said = texts(path);
        match check(path, false) {
            Verdict::Found(finding) => {
                let quick: Vec<String> = finding.messages.into_iter().map(|(_, t)| t).collect();
                assert_eq!(quick, said, "quick and deep differ");
            }
            Verdict::Clean => panic!("the quick check found nothing"),
        }
        said
    }

    // Each expectation below was measured once with ffmpeg 6.1.1, which says the same, except
    // that it repeats a corrupt packet it read twice while probing a film this small.
    #[test]
    fn a_transport_stream_written_twice_in_a_row_breaks_its_packet_counter() {
        let path = changed("fifth-of-a-second-with-sound.ts", "doubled", |bytes| {
            bytes.extend(bytes.clone())
        });
        assert_eq!(
            container_texts(&path),
            [
                "[mpegts] Packet corrupt (stream = 0, dts = 140400).",
                "[in#0/mpegts] corrupt input packet in stream 0",
            ]
        );
    }

    #[test]
    fn a_pes_packet_shorter_than_its_length_is_corrupt() {
        let said = texts(&bent("fifth-of-a-second-with-sound.ts", 3788, 200));
        for text in [
            "[mpegts] PES packet size mismatch",
            "[mpegts] Packet corrupt (stream = 1, dts = 131110).",
            "[in#0/mpegts] corrupt input packet in stream 1",
        ] {
            assert!(said.contains(&text.to_string()), "{said:?}");
        }
    }

    #[test]
    fn a_matroska_element_larger_than_its_cluster_is_named_like_ffmpeg_does() {
        let path = bent("one-second-of-motion.mkv", 12337, 200);
        let container = "[matroska,webm] Element at 0x339f ending at 0x658be exceeds containing \
                         master element ending at 0x6046";
        let Verdict::Found(quick) = check(&path, false) else {
            panic!("the quick check found nothing");
        };
        assert_eq!(quick.messages, [(1, container.to_string())]);
        // the frames up to the bent bytes reach the decoder, and the last of them is broken
        assert_eq!(
            texts(&path),
            [
                container,
                "[hevc] error while decoding CTB 9 3",
                "[vist#0:0/hevc] corrupt decoded frame"
            ]
        );
    }

    #[test]
    fn a_matroska_file_cut_off_ended_prematurely() {
        let film = "one-second-with-chapters.mkv";
        // inside a block of the cluster, and right where the cluster ends
        let inside = changed(film, "cut_inside", |bytes| bytes.truncate(11964));
        assert_eq!(
            container_texts(&inside),
            ["[matroska,webm] File ended prematurely"]
        );
        let between = changed(film, "cut_between", |bytes| bytes.truncate(0x4db7));
        assert_eq!(
            container_texts(&between),
            ["[matroska,webm] File ended prematurely at pos. 19895 (0x4db7)"]
        );
        // in the cues, which are skipped
        let cues = changed(film, "cut_cues", |bytes| bytes.truncate(0x4db7 + 6));
        assert_eq!(
            container_texts(&cues),
            ["Truncating packet of size 40 to 1"]
        );
    }

    #[test]
    fn bytes_behind_the_matroska_segment_are_a_finding() {
        let path = changed("one-second-with-chapters.mkv", "trailing", |bytes| {
            bytes.extend(b"garbagegarbage")
        });
        assert_eq!(
            container_texts(&path),
            ["[matroska,webm] File extends beyond end of segment."]
        );
    }

    #[test]
    fn a_cluster_of_unknown_size_in_a_segment_of_known_size_is_named_and_read() {
        let path = changed("one-second-with-chapters.mkv", "unknown", |bytes| {
            bytes[0x3e3 + 4..0x3e3 + 7].copy_from_slice(&[0x3F, 0xFF, 0xFF])
        });
        assert_eq!(
            container_texts(&path),
            ["[matroska,webm] Unknown-sized element at 0x3e3 inside parent with finite size"]
        );
    }

    #[test]
    fn a_file_without_moov_is_a_finding_with_the_ffprobe_words() {
        let path = scratch("verify_no_moov").join("text.mp4");
        std::fs::write(&path, "hello\n").unwrap();
        let Verdict::Found(finding) = check(&path, true) else {
            panic!("expected a finding");
        };
        assert_eq!(finding.error, "Invalid data found when processing input");
    }
}

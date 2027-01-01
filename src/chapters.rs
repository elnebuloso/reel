//! `reel chapters`: a mark every five minutes for every film that has none. By default the film is never touched and a copy waits in `.chapters/`; with
//! `--in-place` the marks go into the film itself, with the way back in its sidecar.

use std::ops::Range;
use std::path::Path;
use std::sync::atomic::AtomicU64;

use crate::check::{self, TOOL};
use crate::copies::{self, InPlace, Piece, Refused, Writer};
use crate::mp4::{self, Failed, Marks, Placed};
use crate::sidecar::{self, FACTS, FILE, Facts, HEALTH};
use crate::undo::{self, Change, Undo};
use crate::yaml::Value;
use crate::{checksum, mkv, probe, verify};

/// Seconds between two marks: getting back to where you were, not finding a scene.
const EVERY: u64 = 300;

/// Film left behind a mark for it to be set at all; a shorter leftover joins the chapter before.
const REST: u64 = EVERY / 2;

/// A film holding neither a full stretch nor the rest behind it takes no mark.
const SHORTEST: u64 = EVERY + REST;

pub const FOLDER: &str = ".chapters";

/// The block of the sidecar that tells what `chapters` did to the film itself.
pub const BLOCK: &str = "chapters";

/// Containers with nowhere to put a table of contents, or none reel can write.
const WITHOUT_MARKS: [&str; 6] = ["ts", "m2ts", "mts", "avi", "wmv", "asf"];

/// One chapter as both writers take it, in milliseconds.
#[derive(Clone, Debug, PartialEq)]
pub struct Chapter {
    pub start: u64,
    pub end: u64,
    pub title: String,
}

/// Why this film keeps the chapters it has, or the whole seconds a copy is cut into.
fn left_alone(data: &Value, facts: &Facts, target: &Path) -> Result<u64, String> {
    if target.exists() {
        return Err("copy already waiting".into());
    }
    if let Some(found) = copies::recorded_finding(data) {
        return Err(format!("{found} recorded a finding"));
    }
    for (block, current) in [(FACTS, mp4::VERSION), (HEALTH, verify::VERSION)] {
        if let Some(why) = sidecar::why_it_says_nothing(data, block, current, facts) {
            return Err(why);
        }
    }
    let probe = data.get(FACTS);
    // Python's `!= 0`, which `False` and `0.0` pass as well.
    let none = match probe.and_then(|entry| entry.get("chapters")) {
        Some(Value::Int(count)) => *count == 0,
        Some(Value::Float(count)) => *count == 0.0,
        Some(Value::Bool(set)) => !set,
        None => return Err("its chapters are not known".into()),
        _ => false,
    };
    if !none {
        return Err("already has chapters".into());
    }
    let suffix = target.extension().unwrap_or_default().to_string_lossy();
    if WITHOUT_MARKS.contains(&suffix.to_lowercase().as_str()) {
        return Err("the container cannot hold chapter marks".into());
    }
    // A length written by hand can be anything at all, `.inf` included.
    let duration = match probe.and_then(|entry| entry.get("duration")) {
        Some(Value::Int(seconds)) => *seconds as f64,
        Some(Value::Float(seconds)) if seconds.is_finite() => *seconds,
        Some(Value::Bool(set)) => f64::from(u8::from(*set)),
        _ => return Err("no length recorded".into()),
    };
    if duration < SHORTEST as f64 {
        return Err(format!(
            "shorter than {}:{:02}",
            SHORTEST / 60,
            SHORTEST % 60
        ));
    }
    Ok(duration as u64)
}

/// A mark every stretch, for as long as `REST` of the film is still to come after it.
fn marks(duration: u64) -> Vec<u64> {
    (0..duration)
        .step_by(EVERY as usize)
        .filter(|start| duration - start >= REST)
        .collect()
}

/// The chapters behind the marks: each ends where the next starts, the last at the end of the
/// film. Titles are plain numbers; a name we invented would claim to know the scene.
pub fn chapters(duration: u64) -> Vec<Chapter> {
    let starts = marks(duration);
    let ends = starts.iter().skip(1).copied().chain([duration]);
    starts
        .iter()
        .zip(ends)
        .enumerate()
        .map(|(index, (start, end))| Chapter {
            start: start * 1000,
            end: end * 1000,
            title: format!("Chapter {}", index + 1),
        })
        .collect()
}

/// The copy of this film with these chapters, as pieces to write; the container is the one the
/// first bytes name.
pub fn pieces(video: &Path, chapters: &[Chapter]) -> Result<Vec<Piece>, Failed> {
    match probe::container(video) {
        Some("matroska") => mkv::chaptered(video, chapters),
        Some(_) => Err(Failed("the container cannot hold chapter marks".into())),
        None => mp4::chaptered(video, chapters),
    }
}

fn repack(video: &Path, target: &Path, before: &Value, duration: u64) -> Result<(), Refused> {
    let chapters = chapters(duration);
    copies::repack_into(
        video,
        target,
        FOLDER,
        before,
        || pieces(video, &chapters),
        |written| {
            (!chapters.is_empty() && written.chapters == 0)
                .then(|| "the container does not keep chapter marks".to_string())
        },
    )
}

/// What `chapters` writes: the copy-writing run with its own folder, reasons and repack.
pub const WRITER: Writer<u64> = Writer {
    command: "chapters",
    folder: FOLDER,
    left_alone,
    announce,
    repack: repack_film,
    in_place: Some(InPlace {
        what: |duration| crate::output::counted(marks(*duration).len(), "chapter", "chapters"),
        write: in_place,
        copy_instead: |_, _| None,
    }),
};

fn announce(duration: &u64) -> String {
    format!("chapter copy with {} marks", marks(*duration).len())
}

fn repack_film(video: &Path, target: &Path, data: &Value, duration: &u64) -> Result<(), Refused> {
    let before = data.get(FACTS).cloned().unwrap_or(Value::Null);
    repack(video, target, &before, *duration)
}

/// The same chapters written into the film itself, as steps.
pub fn change(video: &Path, chapters: &[Chapter]) -> Result<Change, Failed> {
    match probe::container(video) {
        Some("matroska") => mkv::chaptered_in_place(video, chapters),
        Some(_) => Err(Failed("the container cannot hold chapter marks".into())),
        None => mp4::chaptered_in_place(video, chapters),
    }
}

/// Where every picture and sound sample of the film lies and how big it is, per track.
fn media(video: &Path) -> Result<Vec<Placed>, Failed> {
    match probe::container(video) {
        Some("matroska") => {
            let film = mkv::Matroska::read(video)?;
            let frames = film.frames(&copies::interrupted).0.into_iter();
            Ok(frames
                .map(|track| track.iter().map(|f| (f.offset, f.size)).collect())
                .collect())
        }
        _ => mp4::Movie::read(video)?.media(),
    }
}

/// The chapters as the film holds them now, start and title, once per source it keeps them in.
fn read_back(video: &Path) -> Result<Vec<Marks>, Failed> {
    match probe::container(video) {
        Some("matroska") => Ok(vec![mkv::Matroska::read(video)?.marks]),
        _ => {
            let (track, nero) = mp4::Movie::read(video)?.chapter_marks(video)?;
            Ok(vec![track, nero])
        }
    }
}

/// Why the film with the chapters written in is not the film it was with these chapters, or
/// the checksum it has now. `facts` and `samples` are what it said before the change.
fn proven(
    video: &Path,
    chapters: &[Chapter],
    undo: &Undo,
    facts: &Value,
    samples: &[Placed],
) -> Result<String, String> {
    let wanted: Marks = chapters
        .iter()
        .map(|chapter| (chapter.start, chapter.title.clone()))
        .collect();
    for found in read_back(video).map_err(|Failed(why)| format!("chapters: {why}"))? {
        // Nero chapters hold no more than 255
        if found != wanted && found[..] != wanted[..wanted.len().min(255)] {
            return Err("the chapters read back are not the ones written".into());
        }
    }
    let now = copies::read_the_film(video)?;
    if let Some(lost) = copies::complaint(facts, &now) {
        return Err(format!("not the same video file: {lost}"));
    }
    let touched: Vec<Range<u64>> = undo
        .bytes
        .iter()
        .map(|(at, was)| *at..at + was.len() as u64)
        .collect();
    let moved = media(video).map_err(|Failed(why)| format!("the samples: {why}"))?;
    let overlaps = samples.iter().flatten().any(|(offset, size)| {
        let sample = *offset..offset + u64::from(*size);
        touched
            .iter()
            .any(|t| t.start < sample.end && sample.start < t.end)
    });
    if moved != samples || overlaps {
        return Err("picture or sound samples moved".into());
    }
    match verify::check_until(video, false, &copies::interrupted, &AtomicU64::new(0)) {
        Some((verify::Verdict::Clean, _)) => {}
        Some((verify::Verdict::Found(finding), _)) => {
            return Err(format!("structure: {}", finding.error));
        }
        None => return Err("interrupted".into()),
    }
    let (before, now) = undo::checksums(video, undo).map_err(|error| error.to_string())?;
    if before != undo.checksum {
        return Err("bytes outside the change are no longer what they were".into());
    }
    Ok(now)
}

fn io(error: std::io::Error) -> Refused {
    Refused::Io(error)
}

/// The sidecar of the film as it stands on disk now.
fn sidecar_now(video: &Path) -> Result<Value, Refused> {
    sidecar::contents(&sidecar::path_for(video)).map_err(|(_, why)| Refused::Film(why))
}

fn in_place(video: &Path, duration: &u64, _: &crate::config::Config) -> Result<String, Refused> {
    let chapters = chapters(*duration);
    let change = change(video, &chapters)?;
    written_in_place(video, &chapters, &change)
}

/// Writes `change`, which puts `chapters` into the film, and proves it: the way back goes into
/// the sidecar first, and a film that does not read back as the same film with these chapters
/// is put back at once. The line to tell is what was proven.
pub fn written_in_place(
    video: &Path,
    chapters: &[Chapter],
    change: &Change,
) -> Result<String, Refused> {
    let target = sidecar::path_for(video);
    let mut data = sidecar_now(video)?;
    let facts = sidecar::video_facts(video).map_err(io)?;
    let sum = match check::recorded_checksum(&data, &facts) {
        Some((sum, _)) => sum,
        None => checksum::of(video).map_err(io)?,
    };
    let before = copies::read_the_film(video).map_err(Refused::Film)?;
    let samples = media(video)?;
    let interrupted = || io(std::io::ErrorKind::Interrupted.into());
    if copies::interrupted() {
        return Err(interrupted());
    }
    let undo = undo::prepare(video, change, sum, facts.mtime.clone()).map_err(io)?;

    let key = |name: &str| Value::Str(name.to_string());
    let block = Value::Map(vec![
        (key("at"), Value::Str(sidecar::now())),
        (key("tool"), Value::Str(TOOL.into())),
        (key("how"), Value::Str("in-place".into())),
        (key("marks"), Value::Int(chapters.len() as i64)),
    ]);
    undo::push(&mut data, undo::way(BLOCK, undo.entry()));
    let previous = data.get(BLOCK).cloned();
    data.set(BLOCK, block);
    sidecar::write(&target, &data).map_err(io)?;

    let written = undo::apply(video, change).map_err(|error| error.to_string());
    let proof = written.and_then(|()| proven(video, chapters, &undo, &before, &samples));
    let now = match proof {
        Ok(now) => now,
        Err(why) => {
            let back = match undo::restore(video, &undo) {
                // Every byte is back; only the read that confirms it was given up.
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => Ok(true),
                back => back,
            };
            return Err(match back {
                Ok(true) => {
                    undo::pop(&mut data);
                    match previous {
                        Some(block) => data.set(BLOCK, block),
                        None => data.remove(BLOCK),
                    }
                    sidecar::write(&target, &data).map_err(io)?;
                    if copies::interrupted() {
                        return Err(interrupted());
                    }
                    Refused::Film(format!("{why} – put back as it was"))
                }
                Ok(false) => Refused::Film(format!(
                    "{why} – put back, but its checksum is not the one from before"
                )),
                Err(error) => Refused::Film(format!("{why} – putting it back failed: {error}")),
            });
        }
    };

    let mut data = sidecar_now(video)?;
    let facts = sidecar::video_facts(video).map_err(io)?;
    let mut film = sidecar::file_entry(&facts);
    film.set("checksum", check::checksum_entry(now));
    data.set(FILE, film);
    if let Some(mut entry) = data.get(FACTS).cloned() {
        entry.set("chapters", Value::Int(chapters.len() as i64));
        data.set(FACTS, entry);
    }
    let at = Value::Map(vec![(key("at"), Value::Str(sidecar::now()))]);
    sidecar::remember(&mut data, &at, BLOCK);
    sidecar::write(&target, &data).map_err(io)?;
    Ok(format!(
        "{} read · picture and sound byte-identical · structure without finding",
        crate::output::counted(chapters.len(), "chapter", "chapters")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::check::{Films, Stopped};
    use crate::cli::Walk;
    use crate::collection::tests::scratch;
    use crate::output::Output;
    use crate::undo::Undo;
    use crate::yaml::load;
    use std::fs;
    use std::path::PathBuf;

    const DATA: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data");

    fn facts() -> Facts {
        Facts {
            size: 17,
            mtime: "2026-12-22T15:24:20Z".to_string(),
        }
    }

    const FILE: &str = "reel: 1\nfile:\n  size: 17\n  mtime: '2026-12-22T15:24:20Z'\n";

    /// A sidecar measured for `facts()` with these facts fields and health extras.
    fn sidecar(probe: &str, verify: &str) -> Value {
        load(&format!(
            "{FILE}health:\n  version: 3\n{verify}facts:\n  version: 1\n{probe}"
        ))
        .unwrap()
    }

    #[test]
    fn a_film_is_left_alone_for_every_reason_there_is() {
        let target = Path::new("/nowhere/.chapters/a.mp4");
        let fine = "  duration: 4663\n  chapters: 0\n";
        let staying = |data: &Value, target: &Path| left_alone(data, &facts(), target).err();

        assert_eq!(left_alone(&sidecar(fine, ""), &facts(), target), Ok(4663));
        // a quick health entry counts like a deep one, its finding too
        let quick = sidecar(fine, "  level: quick\n");
        assert_eq!(left_alone(&quick, &facts(), target), Ok(4663));
        let found = sidecar(fine, "  level: quick\n  error: bent\n");
        assert_eq!(
            staying(&found, target).as_deref(),
            Some("health recorded a finding")
        );

        let cases = [
            (FILE.to_string(), "no facts entry yet"),
            (
                format!("{FILE}facts:\n  version: 1\n"),
                "no health entry yet",
            ),
        ];
        for (text, expected) in cases {
            assert_eq!(
                staying(&load(&text).unwrap(), target).as_deref(),
                Some(expected)
            );
        }
        for (probe, expected) in [
            ("  duration: 4663\n  chapters: 2\n", "already has chapters"),
            ("  duration: 4663\n", "its chapters are not known"),
            ("  chapters: 0\n", "no length recorded"),
            ("  chapters: 0\n  duration: .inf\n", "no length recorded"),
            ("  chapters: 0\n  duration: long\n", "no length recorded"),
            ("  chapters: 0\n  duration: 449\n", "shorter than 7:30"),
        ] {
            let data = sidecar(probe, "");
            assert_eq!(staying(&data, target).as_deref(), Some(expected), "{probe}");
        }
        assert_eq!(
            left_alone(
                &sidecar("  chapters: 0.0\n  duration: 450.9\n", ""),
                &facts(),
                target
            ),
            Ok(450)
        );
        for name in ["a.ts", "a.M2TS", "a.mts", "a.avi", "a.wmv"] {
            let target = PathBuf::from("/nowhere/.chapters").join(name);
            assert_eq!(
                staying(&sidecar(fine, ""), &target).as_deref(),
                Some("the container cannot hold chapter marks")
            );
        }

        let root = scratch("left_alone_waiting");
        let waiting = root.join("a.mp4");
        fs::write(&waiting, "").unwrap();
        assert_eq!(
            staying(&sidecar(fine, ""), &waiting).as_deref(),
            Some("copy already waiting")
        );
    }

    #[test]
    fn a_mark_every_five_minutes_while_two_and_a_half_are_left() {
        assert_eq!(marks(450), [0, 300]);
        assert_eq!(marks(572), [0, 300]);
        assert_eq!(marks(749), [0, 300]);
        assert_eq!(marks(750), [0, 300, 600]);
        assert_eq!(marks(4663).len(), 16);
    }

    #[test]
    fn each_chapter_ends_where_the_next_starts_and_the_last_with_the_film() {
        let made = chapters(4663);
        assert_eq!(made.len(), 16);
        assert_eq!(
            made[0],
            Chapter {
                start: 0,
                end: 300_000,
                title: "Chapter 1".into()
            }
        );
        assert_eq!(
            made[15],
            Chapter {
                start: 4_500_000,
                end: 4_663_000,
                title: "Chapter 16".into()
            }
        );
    }

    /// A folder holding one film and a sidecar measured for it with these probe fields.
    fn collection(test: &str, film: &str, probe: &str) -> PathBuf {
        let root = scratch(test);
        let video = root.join(film);
        fs::copy(Path::new(DATA).join(film), &video).unwrap();
        let facts = sidecar::video_facts(&video).unwrap();
        fs::write(
            sidecar::path_for(&video),
            format!(
                "reel: 1\nfile:\n  size: {}\n  mtime: '{}'\nhealth:\n  version: 3\n\
                 facts:\n  version: 1\n{probe}",
                facts.size, facts.mtime
            ),
        )
        .unwrap();
        root
    }

    fn walked(root: &Path, dry_run: bool) -> (Result<(), Stopped>, usize, usize, usize) {
        let wanted = crate::collection::wanted_extensions(&["mp4".into()]);
        let videos = crate::collection::find_videos(root, &wanted);
        let output = Output::new(false, true, crate::output::Color::Never);
        let mut films = Films::new(root, false, dry_run, &output);
        let mut counts = copies::Counts::default();
        let outcome = copies::walk(
            videos,
            &crate::config::Config::default(),
            &mut films,
            &mut counts,
            &WRITER,
            false,
        );
        (outcome, counts.written, counts.untouched, films.findings)
    }

    #[test]
    fn a_copy_that_is_not_the_same_film_leaves_nothing_behind() {
        // The sidecar claims ten minutes; the copy read back runs one second.
        let probe = "  duration: 600\n  codec: h264\n  width: 128\n  height: 72\n  audio: 0\n  \
                     subtitles: 0\n  chapters: 0\n";
        let root = collection("chapters_not_same", "one-second.mp4", probe);

        let (outcome, written, untouched, findings) = walked(&root, true);
        assert_eq!((outcome, written, untouched, findings), (Ok(()), 1, 0, 0));
        assert!(!root.join(FOLDER).exists(), "a dry run writes nothing");

        let (outcome, written, untouched, findings) = walked(&root, false);
        assert_eq!((outcome, written, untouched, findings), (Ok(()), 0, 0, 1));
        assert!(!root.join(FOLDER).exists());
    }

    #[test]
    fn a_film_without_a_sidecar_waits_for_its_first_check_and_gets_none() {
        let root = scratch("chapters_no_sidecar");
        fs::copy(Path::new(DATA).join("one-second.mp4"), root.join("a.mp4")).unwrap();

        let (outcome, written, untouched, findings) = walked(&root, false);

        assert_eq!((outcome, written, untouched, findings), (Ok(()), 0, 0, 0));
        assert!(!root.join("a.mp4.reel").exists());
    }

    #[test]
    fn a_broken_sidecar_is_set_aside_and_the_film_waits_for_check() {
        let root = collection("chapters_broken", "one-second.mp4", "");
        let target = sidecar::path_for(&root.join("one-second.mp4"));
        fs::write(&target, "reel: 1\nhistory: {}\n").unwrap();

        let (outcome, written, untouched, findings) = walked(&root, false);

        assert_eq!((outcome, written, untouched, findings), (Ok(()), 0, 0, 1));
        assert!(!target.exists());
        assert!(sidecar::broken_path(&target).exists());
    }

    #[test]
    fn a_copy_takes_its_name_only_once_it_reads_back_as_the_film() {
        let video = scratch("chapters_repack").join("one-second-with-sound.mp4");
        fs::copy(Path::new(DATA).join("one-second-with-sound.mp4"), &video).unwrap();
        let before = Value::Map(probe::probe(&video).unwrap().fields());
        let target = copies::copy_path(&video, FOLDER);

        let chapters = [Chapter {
            start: 0,
            end: 1000,
            title: "Chapter 1".into(),
        }];
        copies::repack_into(
            &video,
            &target,
            FOLDER,
            &before,
            || pieces(&video, &chapters),
            |_| None,
        )
        .unwrap();
        assert_eq!(probe::probe(&target).unwrap().chapters, 1);
        let mut names: Vec<_> = fs::read_dir(target.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        names.sort();
        assert_eq!(names, [".ignore", "one-second-with-sound.mp4"]);
    }

    fn two_chapters() -> [Chapter; 2] {
        [
            Chapter {
                start: 0,
                end: 500,
                title: "Chapter 1".into(),
            },
            Chapter {
                start: 500,
                end: 1000,
                title: "Chapter 2".into(),
            },
        ]
    }

    /// The top-level boxes of an MP4 as they follow each other.
    fn top_level(video: &Path) -> Vec<(String, usize)> {
        let bytes = fs::read(video).unwrap();
        mp4::boxes(&bytes, 0..bytes.len())
            .map(|found| {
                let (fourcc, body) = found.unwrap();
                let wide = body.start >= 16
                    && bytes[body.start - 16..body.start - 12] == [0, 0, 0, 1]
                    && bytes[body.start - 12..body.start - 8] == fourcc;
                let header = if wide { 16 } else { 8 };
                (
                    String::from_utf8_lossy(&fourcc).into_owned(),
                    body.len() + header,
                )
            })
            .collect()
    }

    /// The film after the first `steps` steps of its change, as a run that died there leaves it.
    fn stopped_after(test: &str, film: &str, steps: usize) -> PathBuf {
        let video = scratch(test).join(film);
        fs::copy(Path::new(DATA).join(film), &video).unwrap();
        let change = change(&video, &two_chapters()).unwrap();
        let partial = Change {
            length: change.length,
            steps: change.steps[..steps].to_vec(),
        };
        undo::apply(&video, &partial).unwrap();
        video
    }

    // Every state was read once with ffmpeg 6.1.1, `ffmpeg -v warning -i FILE -map 0 -f null -`
    // said nothing, and `ffprobe -show_chapters` found the chapters counted here.
    #[test]
    fn an_mp4_reads_without_a_word_after_every_step_with_moov_behind_or_in_front_of_the_data() {
        type Boxes = &'static [(&'static str, usize)];
        let states: [(&str, [Boxes; 5]); 2] = [
            (
                "one-second-with-sound.mp4",
                [
                    &[("ftyp", 32), ("free", 8), ("mdat", 14548), ("moov", 1568)],
                    &[
                        ("ftyp", 32),
                        ("free", 8),
                        ("mdat", 14548),
                        ("moov", 1568),
                        ("mdat", 2209),
                    ],
                    &[
                        ("ftyp", 32),
                        ("free", 8),
                        ("mdat", 14548),
                        ("free", 1622),
                        ("moov", 2155),
                    ],
                    &[
                        ("ftyp", 32),
                        ("free", 8),
                        ("mdat", 14548),
                        ("free", 1622),
                        ("moov", 2155),
                    ],
                    &[
                        ("ftyp", 32),
                        ("free", 8),
                        ("mdat", 14548),
                        ("free", 1568),
                        ("mdat", 54),
                        ("moov", 2155),
                    ],
                ],
            ),
            (
                "one-second-faststart.mp4",
                [
                    &[("ftyp", 32), ("moov", 1568), ("free", 8), ("mdat", 14548)],
                    &[
                        ("ftyp", 32),
                        ("moov", 1568),
                        ("free", 8),
                        ("mdat", 14548),
                        ("mdat", 2209),
                    ],
                    &[("ftyp", 32), ("free", 16178), ("moov", 2155)],
                    &[("ftyp", 32), ("free", 16178), ("moov", 2155)],
                    &[
                        ("ftyp", 32),
                        ("free", 1568),
                        ("free", 8),
                        ("mdat", 14548),
                        ("mdat", 54),
                        ("moov", 2155),
                    ],
                ],
            ),
        ];
        for (film, boxes) in states {
            for (steps, expected) in boxes.iter().enumerate() {
                let video = stopped_after("mp4_steps", film, steps);
                let found = top_level(&video);
                let shown: Vec<(&str, usize)> = found
                    .iter()
                    .map(|(name, size)| (name.as_str(), *size))
                    .collect();
                assert_eq!(shown, *expected, "{film} after {steps} steps");
                let marks = if steps < 2 { 0 } else { 2 };
                assert_eq!(
                    probe::probe(&video).unwrap().chapters,
                    marks,
                    "{film} {steps}"
                );
                assert_eq!(
                    verify::check(&video, true),
                    verify::Verdict::Clean,
                    "{film} {steps}"
                );
            }
        }
    }

    // Measured as above, with `-c:s copy` for the subtitles of the second film.
    #[test]
    fn a_matroska_film_reads_without_a_word_after_every_step_and_ends_as_its_copy() {
        for film in ["one-second-of-motion.mkv", "one-second-with-chapters.mkv"] {
            let chapters = two_chapters();
            let original = Path::new(DATA).join(film);
            let steps = change(&original, &chapters).unwrap().steps.len();
            assert_eq!(
                steps, 3,
                "unknown size, appended chapters, seek head and size"
            );
            for step in 0..=steps {
                let video = stopped_after("mkv_steps", film, step);
                assert!(probe::probe(&video).is_ok(), "{film} {step}");
                assert_eq!(
                    verify::check(&video, true),
                    verify::Verdict::Clean,
                    "{film} {step}"
                );
            }
            let video = stopped_after("mkv_steps", film, steps);
            let mut copy = Vec::new();
            let bytes = fs::read(&original).unwrap();
            for piece in pieces(&original, &chapters).unwrap() {
                match piece {
                    Piece::Bytes(new) => copy.extend(new),
                    Piece::Copy(range) => {
                        copy.extend(&bytes[range.start as usize..range.end as usize])
                    }
                }
            }
            assert_eq!(fs::read(&video).unwrap(), copy, "{film}");
        }
    }

    /// A film with a sidecar as `reel check` leaves it, checksum included.
    fn checked(test: &str, film: &str) -> PathBuf {
        let root = scratch(test);
        let video = root.join(film);
        fs::copy(Path::new(DATA).join(film), &video).unwrap();
        let output = Output::new(false, true, crate::output::Color::Never);
        let args = crate::cli::Check {
            walk: Walk {
                path: root.clone(),
                extensions: crate::cli::Extensions {
                    wanted: Some(vec!["mp4".into(), "mkv".into()]),
                },
                dry_run: false,
                talk: crate::cli::Talk {
                    verbose: false,
                    quiet: true,
                },
            },
            level: Some(crate::cli::CheckLevel::Structure),
            budget: None,
            jobs: None,
        };
        check::run(&args, &crate::config::Config::default(), &output);
        assert!(sidecar::path_for(&video).exists());
        video
    }

    #[test]
    fn chapters_go_into_the_film_and_the_sidecar_holds_the_way_back_to_every_byte() {
        for film in [
            "one-second-with-sound.mp4",
            "one-second-faststart.mp4",
            "one-second-of-motion.mkv",
        ] {
            let video = checked("in_place", film);
            let original = fs::read(&video).unwrap();
            let before = sidecar::read(&sidecar::path_for(&video)).unwrap();
            let chapters = two_chapters();

            let proof = written_in_place(&video, &chapters, &change(&video, &chapters).unwrap());

            assert_eq!(
                proof.ok().as_deref(),
                Some(
                    "2 chapters read · picture and sound byte-identical · structure without finding"
                ),
                "{film}"
            );
            assert_eq!(probe::probe(&video).unwrap().chapters, 2);
            let data = sidecar::read(&sidecar::path_for(&video)).unwrap();
            let facts = sidecar::video_facts(&video).unwrap();
            assert!(
                sidecar::describes_file(data.get(sidecar::FILE).unwrap(), &facts),
                "{film}"
            );
            let (sum, _) = check::recorded_checksum(&data, &facts).unwrap();
            assert_eq!(sum, checksum::of(&video).unwrap());
            assert_eq!(data.get(HEALTH), before.get(HEALTH), "health stays");
            assert_eq!(
                data.get(FACTS).unwrap().get("chapters"),
                Some(&Value::Int(2))
            );
            let history = match data.get("history") {
                Some(Value::Seq(lines)) => lines.clone(),
                _ => panic!("no history"),
            };
            assert_eq!(
                history.last().unwrap().get("did"),
                Some(&Value::Str("chapters".into()))
            );
            let block = data.get(BLOCK).unwrap();
            assert_eq!(block.get("how"), Some(&Value::Str("in-place".into())));
            assert_eq!(block.get("marks"), Some(&Value::Int(2)));
            assert_eq!(block.get("undo"), None, "the way back stands in the list");
            let ways = undo::ways_back(&data);
            assert_eq!(ways.len(), 1);
            assert_eq!(ways[0].get("did"), Some(&Value::Str(BLOCK.into())));
            let way_back = Undo::from_entry(&ways[0]).unwrap();
            assert_eq!(way_back.length, original.len() as u64);

            assert!(undo::restore(&video, &way_back).unwrap(), "{film}");
            assert_eq!(fs::read(&video).unwrap(), original, "{film}");
            let back = sidecar::video_facts(&video).unwrap();
            assert!(sidecar::describes_file(
                before.get(sidecar::FILE).unwrap(),
                &back
            ));
        }
    }

    /// The change with one byte bent where `at` finds it in the appended part.
    fn bent(video: &Path, at: impl Fn(&[u8]) -> usize) -> Change {
        let mut change = change(video, &two_chapters()).unwrap();
        let length = change.length;
        let tail = &mut change
            .steps
            .iter_mut()
            .find(|(at, _)| *at == length)
            .unwrap()
            .1;
        let index = at(tail);
        tail[index] ^= 0x01;
        change
    }

    #[test]
    fn a_byte_bent_while_writing_is_noticed_and_the_film_put_back() {
        let find = |wanted: &'static [u8]| {
            move |tail: &[u8]| {
                tail.windows(wanted.len())
                    .position(|w| w == wanted)
                    .unwrap()
            }
        };
        type Bend<'a> = Box<dyn Fn(&[u8]) -> usize + 'a>;
        let cases: [(&str, Bend, &str); 3] = [
            // a title
            (
                "one-second-with-sound.mp4",
                Box::new(find(b"Chapter 2")),
                "the chapters read back",
            ),
            // the first chunk offset of the picture: its samples move
            (
                "one-second-with-sound.mp4",
                Box::new(|tail: &[u8]| find(b"stco")(tail) + 15),
                "samples",
            ),
            (
                "one-second-of-motion.mkv",
                Box::new(find(b"Chapter 1")),
                "the chapters read back",
            ),
        ];
        for (film, at, said) in cases {
            let video = checked("bent", film);
            let original = fs::read(&video).unwrap();
            let before = sidecar::read(&sidecar::path_for(&video)).unwrap();

            let refused = written_in_place(&video, &two_chapters(), &bent(&video, at));

            let Err(Refused::Film(why)) = refused else {
                panic!("{film}: not refused");
            };
            assert!(
                why.contains(said) && why.ends_with("put back as it was"),
                "{film}: {why}"
            );
            assert_eq!(fs::read(&video).unwrap(), original, "{film}");
            let data = sidecar::read(&sidecar::path_for(&video)).unwrap();
            assert_eq!(data, before, "{film}: the sidecar is as it was");
        }
    }

    // On the film `make bench` fetches; run with
    // `cargo test --release --locked -- --ignored testfile`.
    #[test]
    #[ignore]
    fn testfile_chapters_are_made_within_the_time_budget() {
        let video = Path::new(env!("CARGO_MANIFEST_DIR")).join(".tmp/bbb/h264.mp4");
        let chapters = chapters(1789);
        let mut times: Vec<_> = (0..20)
            .map(|_| {
                let started = std::time::Instant::now();
                let made = pieces(&video, &chapters).unwrap();
                let elapsed = started.elapsed();
                // all but the head is copied as it lies
                assert!(matches!(&made[1..], [Piece::Copy(_)]));
                elapsed
            })
            .collect();
        times.sort();
        let median = times[times.len() / 2];
        println!(
            "chapters of the video file without the media data: median {median:?}, best {:?}",
            times[0]
        );
        assert!(median.as_millis() <= 72, "median {median:?}");
    }

    // Writes into a real copy of the reference film beside it, never into the film itself:
    // a hard link would be the film. 1.25 GB of room needed;
    // `cargo test --release --locked -- --ignored testfile_in_place`.
    #[test]
    #[ignore]
    fn testfile_in_place_chapters_are_written_within_the_time_budget() {
        use std::os::unix::fs::MetadataExt;
        use std::time::Instant;
        let film = Path::new(env!("CARGO_MANIFEST_DIR")).join(".tmp/bbb/h264.mp4");
        let video = film.with_file_name("in-place-bench.mp4");
        fs::copy(&film, &video).unwrap();
        assert_ne!(
            fs::metadata(&film).unwrap().ino(),
            fs::metadata(&video).unwrap().ino()
        );
        let sum = checksum::of(&video).unwrap();
        let mtime = sidecar::video_facts(&video).unwrap().mtime;
        let before = copies::read_the_film(&video).unwrap();
        let samples = media(&video).unwrap();
        let chapters = chapters(1789);
        let target = sidecar::path_for(&video);
        let (mut writing, mut proving) = (Vec::new(), Vec::new());
        for _ in 0..7 {
            let started = Instant::now();
            let change = change(&video, &chapters).unwrap();
            let undo = undo::prepare(&video, &change, sum.clone(), mtime.clone()).unwrap();
            let mut data = sidecar::initial_metadata();
            data.set(BLOCK, undo.entry());
            sidecar::write(&target, &data).unwrap();
            undo::apply(&video, &change).unwrap();
            writing.push(started.elapsed());

            let started = Instant::now();
            proven(&video, &chapters, &undo, &before, &samples).unwrap();
            proving.push(started.elapsed());
            assert!(undo::restore(&video, &undo).unwrap());
        }
        fs::remove_file(&video).unwrap();
        fs::remove_file(&target).unwrap();
        writing.sort();
        proving.sort();
        let median = writing[writing.len() / 2];
        println!(
            "in-place chapters of the video file: written in median {median:?} (best {:?}), \
             proven in median {:?} (best {:?})",
            writing[0],
            proving[proving.len() / 2],
            proving[0]
        );
        assert!(median.as_millis() <= 72, "median {median:?}");
    }
}

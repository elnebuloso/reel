//! What every command writing a copy of a film shares: the room
//! on the disk, the waiting folder, writing under a working name and holding the copy against
//! the film before it takes its final name.

use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use crate::check::{Films, Leads, Stopped, done};
use crate::cli::Walk;
use crate::collection::{IGNORE, PARTIAL, folder_of, videos_at};
use crate::config::Config;
use crate::mp4::{self, Failed};
use crate::output::{Exit, Level, Mark, Output, Summary, counted, quoted};
use crate::show::{self, Condition};
use crate::sidecar::{self, FACTS, Facts, HEALTH};
use crate::verify;
use crate::yaml::Value;

/// Bytes that stay free on the disk unless `keep-free` says otherwise: room for one more film
/// and everything small beside it.
pub const KEEP_FREE: u64 = 10_000_000_000;

/// Seconds the two lengths may differ by; both are rounded to whole seconds.
const SLIPPAGE: f64 = 1.0;

/// Read back from the copy and compared with the film: must come back unchanged.
const COMPARED: [&str; 3] = ["codec", "width", "height"];

/// Tracks that may not go missing; more is not a finding.
const COUNTED: [&str; 2] = ["audio", "subtitles"];

/// The media data is copied in steps this big, so an interruption is noticed within a second.
const STEP: u64 = 256 << 20;

/// One part of a copy: bytes written anew, or a stretch of the film taken over as it is.
#[derive(Debug, PartialEq)]
pub enum Piece {
    Bytes(Vec<u8>),
    Copy(Range<u64>),
}

/// Why a copy did not come about: the film's fault, or the machine's.
#[derive(Debug)]
pub enum Refused {
    /// A finding about the film; the run goes on with the next one.
    Film(String),
    /// The disk or the person stopped it; the run ends here.
    Io(io::Error),
}

impl From<Failed> for Refused {
    fn from(Failed(why): Failed) -> Self {
        Refused::Film(why)
    }
}

impl From<io::Error> for Refused {
    fn from(error: io::Error) -> Self {
        Refused::Io(error)
    }
}

static INTERRUPTED: AtomicBool = AtomicBool::new(false);

extern "C" fn note_interruption(_: libc::c_int) {
    INTERRUPTED.store(true, Ordering::SeqCst);
}

/// From here on Ctrl-C and SIGTERM end the run at the next step instead of on the spot, so the
/// half-written copy is taken away rather than left lying.
pub fn catch_interruptions() {
    let handler = note_interruption as extern "C" fn(libc::c_int) as libc::sighandler_t;
    // SAFETY: the handler only stores to an atomic, which is async-signal-safe.
    unsafe {
        libc::signal(libc::SIGINT, handler);
        libc::signal(libc::SIGTERM, handler);
    }
}

pub fn interrupted() -> bool {
    INTERRUPTED.load(Ordering::SeqCst)
}

pub fn copy_path(video: &Path, folder: &str) -> PathBuf {
    let name = video.file_name().unwrap_or_default();
    video.with_file_name(folder).join(name)
}

/// The block holding a finding about this film, if one does; a quick finding counts as well.
pub fn recorded_finding(data: &Value) -> Option<&'static str> {
    [FACTS, HEALTH]
        .into_iter()
        .find(|block| data.get(block).and_then(|e| e.get("error")).is_some())
}

/// Bytes free for an unprivileged user on the disk holding `folder`, as `shutil.disk_usage`.
fn free_bytes(folder: &Path) -> io::Result<u64> {
    use std::os::unix::ffi::OsStrExt;
    let name = std::ffi::CString::new(folder.as_os_str().as_bytes())?;
    // SAFETY: `statvfs` only writes into the struct handed to it.
    let mut stats: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(name.as_ptr(), &mut stats) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(stats.f_bavail as u64 * stats.f_frsize as u64)
}

/// Why the disk has no room for a copy of this film, or `None` if it has.
pub fn no_room_for(video: &Path, keep_free: u64) -> io::Result<Option<String>> {
    let folder = video.parent().filter(|p| !p.as_os_str().is_empty());
    let free = free_bytes(folder.unwrap_or(Path::new(".")))?;
    let needed = fs::metadata(video)?.len() + keep_free;
    if free >= needed {
        return Ok(None);
    }
    Ok(Some(format!(
        "{:.1} GB free, a copy of this video file needs {:.1} GB",
        free as f64 / 1e9,
        needed as f64 / 1e9
    )))
}

/// Takes the waiting folder away once nothing but our own leavings is left in it: the two
/// markers and half a copy from a run that was killed.
pub fn clear_away(folder: &Path, ours: &str) -> io::Result<()> {
    if folder.file_name() != Some(ours.as_ref()) || !folder.is_dir() {
        return Ok(());
    }
    let mut entries = Vec::new();
    for entry in fs::read_dir(folder)? {
        entries.push(entry?.path());
    }
    let waiting = entries.iter().any(|entry| {
        let name = entry.file_name().unwrap_or_default().to_string_lossy();
        let partial = name
            .split('.')
            .skip(1)
            .any(|part| format!(".{part}") == PARTIAL);
        !partial && name != ".ignore" && name != IGNORE
    });
    if waiting {
        return Ok(());
    }
    for entry in entries {
        fs::remove_file(entry)?;
    }
    fs::remove_dir(folder)
}

pub fn number(value: Option<&Value>) -> Option<f64> {
    match value? {
        Value::Int(number) => Some(*number as f64),
        Value::Float(number) => Some(*number),
        _ => None,
    }
}

/// Python's `==` between two sidecar values: `720 == 720.0`.
fn same(was: &Value, now: Option<&Value>) -> bool {
    match (number(Some(was)), number(now)) {
        (Some(was), Some(now)) => was == now,
        _ => Some(was) == now,
    }
}

/// Where the copy stopped being the film it was made from. Only what was recorded on both sides
/// is compared.
pub fn complaint(before: &Value, after: &Value) -> Option<String> {
    let shown = |value: Option<&Value>| value.map_or("None".to_string(), Value::repr);
    for field in COMPARED {
        let (was, now) = (before.get(field), after.get(field));
        if let Some(was) = was.filter(|was| **was != Value::Null)
            && !same(was, now)
        {
            return Some(format!(
                "{field} is {} in the copy, {} in the video file",
                shown(now),
                was.repr()
            ));
        }
    }
    for field in COUNTED {
        if let (Some(Value::Int(was)), Some(Value::Int(now))) =
            (before.get(field), after.get(field))
            && now < was
        {
            return Some(format!(
                "{field} is {now} in the copy, {was} in the video file"
            ));
        }
    }
    let (length, copied) = (before.get("duration"), after.get("duration"));
    if let (Some(was), Some(now)) = (number(length), number(copied))
        && (now - was).abs() > SLIPPAGE
    {
        return Some(format!(
            "the copy runs {}s, the video file {}s",
            shown(copied),
            shown(length)
        ));
    }
    None
}

/// Python's `str`: text as it is, everything else as `repr` shows it.
pub fn text(value: &Value) -> String {
    match value {
        Value::Str(text) | Value::Raw(text) => text.clone(),
        other => other.repr(),
    }
}

/// The film's own numbers, read now rather than looked up: its sidecar may describe a file that
/// has been fetched again since. Nothing is written down; the entry belongs to `reel check`.
pub fn read_the_film(video: &Path) -> Result<Value, String> {
    crate::probe::probe(video)
        .map(|probe| Value::Map(probe.fields()))
        .map_err(|Failed(why)| format!("the video file cannot be read: {why}"))
}

/// Why this waiting copy must not take the film's place, and whether that is only until
/// `reel check` has been over it. `file` is what `read_the_film` returned. A quick `health`
/// entry counts as a measurement like a deep one: findings of both levels are treated alike.
pub fn not_ready(copy_data: &Value, copy_facts: &Facts, film: &Value) -> Option<(String, bool)> {
    if let Some(found) = recorded_finding(copy_data) {
        let error = copy_data.get(found).and_then(|entry| entry.get("error"));
        let error = error.map_or_else(String::new, text);
        return Some((format!("the copy: {found} says {error}"), false));
    }
    for (block, version) in [(FACTS, mp4::VERSION), (HEALTH, verify::VERSION)] {
        if let Some(why) = sidecar::why_it_says_nothing(copy_data, block, version, copy_facts) {
            return Some((format!("the copy: {why}"), true));
        }
    }
    let probe = copy_data.get(FACTS).unwrap_or(&Value::Null);
    complaint(film, probe).map(|lost| (lost, false))
}

/// Python's `timedelta` as `str` shows a whole number of seconds below a day.
pub fn clock(seconds: f64) -> String {
    let seconds = seconds.round_ties_even() as i64;
    format!(
        "{}:{:02}:{:02}",
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60
    )
}

/// One line about a film or its copy, for the person deciding between the two. The dates come
/// from the sidecar, the numbers from `probe`, which for the film is read on the spot. A list,
/// because a repaired copy is faced with two lines.
pub fn facing(label: &str, data: &Value, probe: &Value, size: u64) -> Vec<String> {
    let at = |block: &str| {
        let at = data.get(block).and_then(|entry| entry.get("at"));
        at.map_or("?".to_string(), |at| text(at).chars().take(10).collect())
    };
    let length = number(probe.get("duration")).map_or("?".to_string(), clock);
    let chapters = probe.get("chapters").map_or("?".to_string(), text);
    vec![format!(
        "  {label:<10}  facts {}  health {}  {length}  {chapters} chapters  {:.1} GB",
        at(FACTS),
        at(HEALTH),
        size as f64 / 1e9
    )]
}

/// The copy takes the film's place and its sidecar follows. A move keeps size and mtime, so
/// what was measured about the copy still describes the file. The film goes first: a run that
/// dies in between leaves a sidecar describing neither file, which every command notices.
pub fn move_over(copy: &Path, video: &Path, folder: &str) -> io::Result<()> {
    fs::rename(copy, video)?;
    fs::rename(sidecar::path_for(copy), sidecar::path_for(video))?;
    clear_away(copy.parent().unwrap_or(Path::new(".")), folder)
}

/// Writes the pieces into `target`, the stretches of the film through `copy_file_range`.
pub fn write_pieces(film: &Path, target: &Path, pieces: &[Piece]) -> io::Result<()> {
    let mut source = File::open(film)?;
    let mut copy = File::create(target)?;
    for piece in pieces {
        match piece {
            Piece::Bytes(bytes) => copy.write_all(bytes)?,
            Piece::Copy(range) => {
                source.seek(SeekFrom::Start(range.start))?;
                let mut left = range.end - range.start;
                while left > 0 {
                    if interrupted() {
                        return Err(io::ErrorKind::Interrupted.into());
                    }
                    // std hands `File` to `File` through `copy_file_range` on Linux, `Take` too.
                    let moved = io::copy(&mut (&mut source).take(left.min(STEP)), &mut copy)?;
                    if moved == 0 {
                        return Err(io::ErrorKind::UnexpectedEof.into());
                    }
                    left -= moved;
                }
            }
        }
    }
    Ok(())
}

/// Puts the copy in place, or leaves nothing behind at all. It is written under a working name
/// derived from the final one, read back and held against the film first; `kept` is the one
/// question that belongs to the command.
pub fn repack_into(
    video: &Path,
    target: &Path,
    folder: &str,
    before: &Value,
    pieces: impl FnOnce() -> Result<Vec<Piece>, Failed>,
    kept: impl FnOnce(&crate::mp4::Probe) -> Option<String>,
) -> Result<(), Refused> {
    let waiting = target.parent().unwrap_or(Path::new("."));
    if let Err(error) = fs::create_dir(waiting)
        && error.kind() != io::ErrorKind::AlreadyExists
    {
        return Err(error.into());
    }
    // A media server that scans the folder anyway would list every copy a second time.
    fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(waiting.join(".ignore"))?;

    let mut name = target.file_stem().unwrap_or_default().to_os_string();
    name.push(PARTIAL);
    if let Some(suffix) = video.extension() {
        name.push(".");
        name.push(suffix);
    }
    let partial = target.with_file_name(name);
    let written = (|| {
        write_pieces(video, &partial, &pieces()?)?;
        let probe = crate::probe::probe(&partial)
            .map_err(|Failed(why)| Refused::Film(format!("the copy cannot be read back: {why}")))?;
        if let Some(missing) = kept(&probe) {
            return Err(Refused::Film(missing));
        }
        if let Some(lost) = complaint(before, &Value::Map(probe.fields())) {
            return Err(Refused::Film(format!(
                "the copy is not the same video file: {lost}"
            )));
        }
        fs::rename(&partial, target)?;
        Ok(())
    })();
    if written.is_err() {
        let _ = fs::remove_file(&partial);
        // The folder was made for a copy that never arrived.
        let _ = clear_away(waiting, folder);
    }
    written
}

/// What sets one copy-writing command apart:
/// `left_alone` says why a film stays as it is or hands over what the copy needs, `announce`
/// turns that into the words logged before the work, `repack` writes the copy. `command` is the
/// command's name; `reel review` takes the copies in.
pub struct Writer<T> {
    pub command: &'static str,
    pub folder: &'static str,
    pub left_alone: fn(&Value, &Facts, &Path) -> Result<T, String>,
    pub announce: fn(&T) -> String,
    pub repack: fn(&Path, &Path, &Value, &T) -> Result<(), Refused>,
    /// Writes into the film itself instead; `None` where the command cannot change an original
    /// yet.
    pub in_place: Option<InPlace<T>>,
}

/// How a command writes into the film itself: `what` names what goes in, `write` writes it and
/// says what it proved, `copy_instead` says why this film gets a copy all the same.
pub struct InPlace<T> {
    pub what: fn(&T) -> String,
    pub write: fn(&Path, &T, &Config) -> Result<String, Refused>,
    pub copy_instead: fn(&T, &Config) -> Option<String>,
}

/// What a copy-writing run came to, beside the findings `Films` counts.
#[derive(Default)]
pub struct Counts {
    pub written: usize,
    /// Of those written, the copies waiting in the folder for `reel review`.
    pub waiting: usize,
    pub untouched: usize,
    /// Films left alone with a finding nobody has done anything about yet.
    pub known: usize,
    pub leads: Leads,
    /// Films not started because the budget had ended.
    pub left: usize,
    /// Films left alone until a check tells what they are now.
    pub unchecked: usize,
    /// Films without a finding that reel cannot fully check, whatever was done with them.
    pub partly: usize,
}

/// The run both copy-writing commands make.
pub fn write_copies<T>(
    args: &Walk,
    config: &Config,
    output: &Output,
    writer: &Writer<T>,
    in_place: bool,
) -> Exit {
    catch_interruptions();
    let mut films = Films::new(folder_of(&args.path), false, args.dry_run, output);
    let mut counts = Counts::default();
    let videos = videos_at(&args.path, &config.wanted(&args.extensions));
    let stopped = walk(videos, config, &mut films, &mut counts, writer, in_place).err();
    let written = counts.written;
    let path = args.extensions.before(&args.path);
    let command = writer.command;
    let copies = counted(counts.waiting, "copy", "copies");
    let next = match (written, args.dry_run) {
        (0, _) => {
            let known = counted(counts.known, "known finding", "known findings");
            counts.leads.next(&path, &known).or_else(|| {
                let films = counted(counts.unchecked, "video file", "video files");
                (counts.unchecked > 0)
                    .then(|| format!("reel check {path}  ({films} to check first)"))
            })
        }
        (_, true) if in_place => Some(format!("reel {command} --in-place {path}  (to write it)")),
        // the config may say in-place, which a command without the option would follow
        (_, true) if writer.in_place.is_some() => {
            Some(format!("reel {command} --copy {path}  (to write it)"))
        }
        (_, true) => Some(format!("reel {command} {path}  (to write it)")),
        (_, false) if counts.waiting == 0 => None,
        (_, false) => Some(format!("reel review {path}  ({copies} waiting for you)")),
    };
    // copies an in-place run wrote because the film may not be changed in place
    let waiting_in_place = if in_place { counts.waiting } else { 0 };
    let written_row = match (in_place, args.dry_run) {
        (true, true) => format!("{command} to write"),
        (true, false) => format!("{command} written"),
        (false, true) => "copies to write".into(),
        (false, false) => "copies written".into(),
    };
    let summary = Summary {
        headline: format!(
            "Looked at {}",
            counted(
                written + counts.untouched + counts.known + counts.unchecked + films.findings,
                "video file",
                "video files"
            )
        ),
        rows: vec![
            (Mark::Broken, "failed".into(), films.findings),
            (Mark::Changing, written_row, written - waiting_in_place),
            (
                Mark::Changing,
                "copies written instead".into(),
                waiting_in_place,
            ),
            (Mark::Waiting, "to check first".into(), counts.unchecked),
            (Mark::Unchecked, "not fully checked".into(), counts.partly),
            (Mark::Skipped, "left alone".into(), counts.untouched),
            // Old news goes last: it was told when it was found.
            (Mark::Broken, "known findings".into(), counts.known),
        ],
        next,
    };
    let news = Exit::news(films.findings + counts.waiting, args.dry_run);
    done(output, &summary, stopped, news)
}

/// Why the sidecar does not tell what the film is now, which only a check can mend: never
/// checked, by an older reel, or the film has changed since.
fn unchecked(data: &Value, facts: &Facts) -> Option<String> {
    [(FACTS, mp4::VERSION), (HEALTH, verify::VERSION)]
        .into_iter()
        .find_map(|(block, version)| sidecar::why_it_says_nothing(data, block, version, facts))
        .map(|why| {
            if why.ends_with("describes a different file") {
                "changed since its last check".to_string()
            } else {
                why
            }
        })
}

/// Names a film left alone until a check, with the check to run, and counts it.
fn tell_unchecked(output: &Output, shown: &str, video: &Path, why: &str, counts: &mut Counts) {
    let film = quoted(&video.display().to_string());
    let said = format!("{shown}  {why} · first: reel check {film}");
    output.log(Level::Info, Mark::Waiting, &said);
    counts.unchecked += 1;
}

/// Writes a copy of, or into, each of `videos` the writer has something for, in their order,
/// starting none once `films.until` has passed.
pub fn walk<T>(
    videos: Vec<PathBuf>,
    config: &Config,
    films: &mut Films,
    counts: &mut Counts,
    writer: &Writer<T>,
    in_place: bool,
) -> Result<(), Stopped> {
    let output = films.output;
    let dry_run = films.dry_run;
    let in_place = writer.in_place.as_ref().filter(|_| in_place);
    output.progress(videos.len(), 0, None);
    let total = videos.len();
    for (index, video) in videos.into_iter().enumerate() {
        output.working_on(&films.shown(&video), writer.command);
        if interrupted() {
            return Err(Stopped("interrupted — stopping here".into()));
        }
        if films.until.is_some_and(|until| Instant::now() >= until) {
            counts.left = total - index;
            return Ok(());
        }
        let shown = films.shown(&video);
        if !sidecar::path_for(&video).exists() {
            tell_unchecked(output, &shown, &video, "never checked", counts);
            continue;
        }
        let Some((data, facts)) = films.take(&video)? else {
            continue;
        };
        let partly = matches!(show::condition(&data, &facts), Condition::Partly(_));
        counts.partly += usize::from(partly);
        let target = copy_path(&video, writer.folder);
        let found = match (writer.left_alone)(&data, &facts, &target) {
            Ok(found) => found,
            Err(staying) => {
                let finding = recorded_finding(&data).is_some();
                if let Some(why) = unchecked(&data, &facts).filter(|_| !finding) {
                    tell_unchecked(output, &shown, &video, &why, counts);
                    continue;
                }
                // A copy waiting already is somebody's answer to the finding.
                if finding && !target.exists() {
                    counts.known += 1;
                    counts.leads.note(&video, data.get(HEALTH));
                } else {
                    counts.untouched += 1;
                }
                output.log(Level::Debug, Mark::Skipped, &format!("{shown}  {staying}"));
                continue;
            }
        };

        let instead = in_place.and_then(|how| (how.copy_instead)(&found, config));
        if let Some(why) = &instead {
            output.log(Level::Info, Mark::Waiting, &format!("{shown}  {why}"));
        }
        if let Some(how) = in_place.filter(|_| instead.is_none()) {
            let what = (how.what)(&found);
            if dry_run {
                let said = format!("{shown}  {what} to write");
                output.log(Level::Info, Mark::Changing, &said);
                counts.written += 1;
                continue;
            }
            match (how.write)(&video, &found, config) {
                Ok(proof) => {
                    let said = format!("{shown}  {what} written");
                    output.log(Level::Info, Mark::Changing, &said);
                    output.log(Level::Info, Mark::Healthy, &proof);
                    counts.written += 1;
                }
                Err(Refused::Film(why)) => {
                    output.log(Level::Error, Mark::Broken, &format!("{shown}  {why}"));
                    films.findings += 1;
                }
                Err(Refused::Io(error)) => {
                    return Err(Stopped(format!("{shown}: {error} — stopping here")));
                }
            }
            continue;
        }

        match no_room_for(&video, config.keep_free.value) {
            Err(error) => {
                // A share that blinks costs a finding, not the run.
                output.log(Level::Warning, Mark::Broken, &format!("{shown}  {error}"));
                films.findings += 1;
                continue;
            }
            // Every film from here on would need the same room.
            Ok(Some(tight)) => return Err(Stopped(format!("{shown}: {tight} — stopping here"))),
            Ok(None) => {}
        }

        // Named before the work: copying a film takes long enough to look like a hang.
        output.log(
            Level::Info,
            Mark::Changing,
            &format!("{shown}  {}", (writer.announce)(&found)),
        );
        if dry_run {
            counts.written += 1;
            counts.waiting += 1;
            continue;
        }
        match (writer.repack)(&video, &target, &data, &found) {
            Ok(()) => {
                counts.written += 1;
                counts.waiting += 1;
            }
            Err(Refused::Film(why)) => {
                output.log(Level::Warning, Mark::Broken, &format!("{shown}  {why}"));
                films.findings += 1;
            }
            Err(Refused::Io(error)) => {
                return Err(Stopped(format!(
                    "{}: {error} — stopping here",
                    target.display()
                )));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collection::tests::scratch;
    use crate::yaml::load;

    #[test]
    fn every_field_the_copy_comes_back_different_in_is_named() {
        let film = load(
            "duration: 5400\ncodec: h264\nwidth: 1920\nheight: 1080\naudio: 2\nsubtitles: 1\n",
        )
        .unwrap();
        let differing = |field: &str, value: &str| {
            let mut copy = film.clone();
            copy.set(field, load(value).unwrap());
            complaint(&film, &copy)
        };
        assert_eq!(complaint(&film, &film), None);
        for (field, value, expected) in [
            (
                "subtitles",
                "0",
                "subtitles is 0 in the copy, 1 in the video file",
            ),
            ("audio", "1", "audio is 1 in the copy, 2 in the video file"),
            (
                "codec",
                "hevc",
                "codec is 'hevc' in the copy, 'h264' in the video file",
            ),
            (
                "width",
                "1280",
                "width is 1280 in the copy, 1920 in the video file",
            ),
            (
                "height",
                "720",
                "height is 720 in the copy, 1080 in the video file",
            ),
            (
                "duration",
                "4800",
                "the copy runs 4800s, the video file 5400s",
            ),
        ] {
            assert_eq!(
                differing(field, value).as_deref(),
                Some(expected),
                "{field}"
            );
        }
        // more tracks, a second of slippage and a number written as float are the same film
        assert_eq!(differing("subtitles", "2"), None);
        assert_eq!(differing("duration", "5401"), None);
        assert_eq!(differing("width", "1920.0"), None);
        // what the film's entry never recorded says nothing
        let unknown = load("duration: 5400\ncodec: null\naudio: 2\n").unwrap();
        assert_eq!(complaint(&unknown, &load("codec: hevc\n").unwrap()), None);
    }

    #[test]
    fn both_sides_are_faced_in_one_line_each_with_what_is_not_known_as_a_question_mark() {
        let data =
            load("facts:\n  at: '2026-08-10T06:00:00Z'\nhealth:\n  at: 2026-08-18T07:00:00Z\n")
                .unwrap();
        let probe = load("duration: 6730.5\nchapters: 23\n").unwrap();
        assert_eq!(
            facing("copy", &data, &probe, 1_354_714_098),
            ["  copy        facts 2026-08-10  health 2026-08-18  1:52:10  23 chapters  1.4 GB"]
        );
        assert_eq!(
            facing("video file", &load("reel: 1\n").unwrap(), &Value::Null, 0),
            ["  video file  facts ?  health ?  ?  ? chapters  0.0 GB"]
        );
    }

    #[test]
    fn a_finding_of_either_level_in_either_block_is_found() {
        let data = |text: &str| load(text).unwrap();
        assert_eq!(recorded_finding(&data("reel: 1\n")), None);
        assert_eq!(
            recorded_finding(&data("health:\n  level: quick\n  error: bent\n")),
            Some("health")
        );
        assert_eq!(
            recorded_finding(&data("facts:\n  error: no\nhealth:\n  error: bent\n")),
            Some("facts")
        );
    }

    #[test]
    fn the_waiting_folder_goes_only_while_nothing_but_leavings_lie_in_it() {
        let root = scratch("clear_away");
        let folder = root.join(".chapters");
        fs::create_dir(&folder).unwrap();
        for name in [".ignore", IGNORE, "a.partial.mp4", "b.mp4"] {
            fs::write(folder.join(name), "").unwrap();
        }
        clear_away(&folder, ".chapters").unwrap();
        assert!(folder.join("b.mp4").exists());

        fs::remove_file(folder.join("b.mp4")).unwrap();
        clear_away(&folder, ".repair").unwrap();
        assert!(folder.exists(), "not the folder named as ours");
        clear_away(&folder, ".chapters").unwrap();
        assert!(!folder.exists());
    }

    #[test]
    fn pieces_are_written_in_order_and_stretches_taken_from_the_film() {
        let root = scratch("write_pieces");
        let film = root.join("video file");
        fs::write(&film, (0..=255u8).cycle().take(1000).collect::<Vec<_>>()).unwrap();
        let copy = root.join("copy");
        write_pieces(
            &film,
            &copy,
            &[
                Piece::Bytes(b"head".to_vec()),
                Piece::Copy(10..20),
                Piece::Copy(990..1000),
            ],
        )
        .unwrap();
        let mut expected = b"head".to_vec();
        expected.extend(10..20u8);
        expected.extend(222..232u8);
        assert_eq!(fs::read(&copy).unwrap(), expected);

        let short = write_pieces(&film, &copy, &[Piece::Copy(990..1010)]);
        assert_eq!(short.unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
    }
}

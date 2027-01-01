//! `reel show FILE`: everything about one film. First what its sidecar holds – healthy or
//! damaged, how deep and when it was checked, its facts, what reel changed and the ways back –
//! then, unless `--no-check`, a full check that tells each complaint, the track it came from and
//! when the sample it was made in plays. Nothing is written: the sidecar belongs to `check`.

use std::fmt::Display;
use std::path::Path;
use std::time::Duration;

use chrono::{DateTime, Local, TimeZone};

use crate::check::{self, checked_at, recorded_checksum};
use crate::cli;
use crate::mp4::{self, Kind};
use crate::output::{Exit, Level, Mark, Output, Summary, quoted, span};
use crate::sidecar::{self, FACTS, Facts, HEALTH, HISTORY, Looked, Trouble};
use crate::verify::{self, Look};
use crate::yaml::Value;
use crate::{repair, undo};

pub fn run(args: &cli::Show, output: &Output) -> Exit {
    let told = told(&args.path, &sidecar::look_at(&args.path), &Local);
    for (mark, line) in &told.lines {
        output.log(Level::Info, *mark, line);
    }
    let mut rows: Vec<_> = told.row.into_iter().collect();
    let name = args.path.file_name().unwrap_or_default().to_string_lossy();
    let headline = if args.no_check {
        format!("Read the sidecar of {name}")
    } else {
        output.log(Level::Info, Mark::Plain, "");
        output.log(Level::Info, Mark::Plain, "Full check now");
        let look = verify::look(&args.path, true);
        let lines = lines(&look);
        for (level, mark, line) in &lines {
            output.log(*level, *mark, line);
        }
        // Only a track line is marked healthy or unchecked, or the container reel cannot read.
        let tracks = |wanted| lines.iter().filter(|line| line.1 == wanted).count();
        rows.extend([
            (Mark::Broken, "complaints".into(), look.said.len()),
            (
                Mark::Healthy,
                "tracks without complaint".into(),
                tracks(Mark::Healthy),
            ),
            (
                Mark::Unchecked,
                if look.unread.is_some() {
                    "containers not checked"
                } else {
                    "tracks not checked"
                }
                .into(),
                tracks(Mark::Unchecked),
            ),
        ]);
        format!("Read {name}")
    };
    // As with status: 1 says the film needs a look — a finding, or a sidecar no check can use.
    let needs_you = rows.iter().any(|(mark, label, count)| {
        *count > 0 && (*mark == Mark::Broken || label == "sidecar unusable")
    });
    let summary = Summary {
        headline,
        rows,
        next: told.next,
    };
    output.summary(&summary, false);
    Exit::news(usize::from(needs_you), false)
}

/// What the sidecar tells about a film: the lines, state first; the row the state adds to the
/// summary, where it is not healthy; and the next step.
#[derive(Debug, Default, PartialEq)]
pub struct Told {
    pub lines: Vec<(Mark, String)>,
    row: Option<(Mark, String, usize)>,
    pub next: Option<String>,
}

impl Told {
    fn say(&mut self, mark: Mark, text: impl Into<String>) {
        self.lines.push((mark, text.into()));
    }

    fn detail(&mut self, text: impl Display) {
        self.say(Mark::Plain, format!("  {text}"));
    }

    fn not_checked(&mut self, video: &Path, why: &str) {
        self.say(Mark::Waiting, format!("not checked · {why}"));
        self.row = Some((Mark::Waiting, "not checked".into(), 1));
        self.next = Some(format!(
            "reel check {}  (records the video file in its sidecar)",
            folder(video)
        ));
    }
}

/// The folder the film lies in, as a shell takes it: `check` and `repair` walk folders.
fn folder(video: &Path) -> String {
    let folder = match video.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    quoted(&folder.display().to_string())
}

pub fn told<Zone: TimeZone>(video: &Path, looked: &Looked, zone: &Zone) -> Told
where
    Zone::Offset: Display,
{
    let mut told = Told::default();
    let (data, facts) = match looked {
        Looked::Found { data, facts } => (data, facts),
        Looked::Empty {
            trouble: Trouble::Missing,
            ..
        } => {
            told.not_checked(
                video,
                "no sidecar yet, reel has never checked this video file",
            );
            return told;
        }
        Looked::Empty {
            trouble: Trouble::Broken,
            why,
        } => {
            told.not_checked(video, &format!("the sidecar is broken: {why}"));
            let broken = sidecar::broken_path(&sidecar::path_for(video));
            let name = broken.file_name().unwrap_or_default().to_string_lossy();
            told.detail(format!(
                "reel check sets it aside as {name} and checks the video file anew"
            ));
            return told;
        }
        // A newer reel's sidecar, or one out of reach: no reel check of this one helps.
        Looked::Empty { why, .. } => {
            told.say(Mark::Waiting, format!("unknown · {why}"));
            told.row = Some((Mark::Waiting, "sidecar unusable".into(), 1));
            return told;
        }
    };
    let when = |at: Option<&Value>| match at {
        Some(Value::Str(at)) => moment(at, zone),
        _ => "?".to_string(),
    };
    state(&mut told, video, data, facts, &when);
    film(&mut told, data, facts, &when);
    changes(&mut told, data, &when);
    ways_back(&mut told, video, data, &when);
    history(&mut told, data, &when);
    told
}

/// How every command calls a film whose check had another version.
pub const OUTDATED: &str = "checked by an older reel";

/// What a sidecar found lying beside its film says of the film's health.
#[derive(Debug, PartialEq)]
pub enum Condition<'a> {
    /// Why the sidecar says nothing about the file lying there.
    NotChecked(String),
    /// Checked by a reel whose check had another version, without a finding.
    Outdated,
    /// The first finding of the check, or why the facts could not be read.
    Damaged {
        first: &'a str,
        in_facts: bool,
        /// Found by a reel whose check had another version.
        outdated: bool,
    },
    /// No finding, but tracks reel cannot check, as a line tells them.
    Partly(String),
    Healthy,
}

pub fn condition<'a>(data: &'a Value, facts: &Facts) -> Condition<'a> {
    let outdated = match sidecar::why_it_says_nothing(data, HEALTH, verify::VERSION, facts) {
        Some(why) if sidecar::is_older_check(&why) => true,
        Some(why) => return Condition::NotChecked(why),
        None => false,
    };
    let health = data
        .get(HEALTH)
        .expect("the entry describes the video file");
    if let Some(Value::Str(error)) = health.get("error") {
        return Condition::Damaged {
            first: error,
            in_facts: false,
            outdated,
        };
    }
    match data.get(FACTS).and_then(|entry| entry.get("error")) {
        Some(Value::Str(error))
            if sidecar::why_it_says_nothing(data, FACTS, mp4::VERSION, facts).is_none() =>
        {
            Condition::Damaged {
                first: error,
                in_facts: true,
                outdated,
            }
        }
        _ if outdated => Condition::Outdated,
        _ => check::unchecked(health).map_or(Condition::Healthy, Condition::Partly),
    }
}

/// The line on top: healthy, damaged, outdated or not checked, how deep and when; under a finding
/// each message and whether `repair` knows a handgrip for it.
fn state(
    told: &mut Told,
    video: &Path,
    data: &Value,
    facts: &Facts,
    when: &dyn Fn(Option<&Value>) -> String,
) {
    let condition = condition(data, facts);
    if let Condition::NotChecked(why) = &condition {
        told.not_checked(video, why);
        return;
    }
    let health = data
        .get(HEALTH)
        .expect("the entry describes the video file");
    let level = checked_at(health).unwrap_or("?");
    let mut checked = format!("{level} check {}", when(health.get("at")));
    let outdated = matches!(
        condition,
        Condition::Outdated | Condition::Damaged { outdated: true, .. }
    );
    if outdated {
        told.next = Some(format!(
            "reel check --level full {}  (checks the video file anew)",
            folder(video)
        ));
    }
    if condition == Condition::Outdated {
        told.say(Mark::Waiting, format!("{OUTDATED} · {checked}"));
        told.row = Some((Mark::Waiting, OUTDATED.into(), 1));
        return;
    }
    if outdated {
        checked += &format!(" · {OUTDATED}");
    }
    let error = match condition {
        Condition::Damaged {
            first,
            in_facts: false,
            ..
        } => first,
        Condition::Damaged { first, .. } => {
            told.say(Mark::Broken, format!("damaged · {checked}"));
            told.detail(format!("the facts cannot be read: {first}"));
            told.row = Some((Mark::Broken, "known findings".into(), 1));
            return;
        }
        Condition::Partly(tracks) => {
            told.say(Mark::Unchecked, format!("not fully checked · {checked}"));
            told.detail(tracks);
            told.row = Some((Mark::Unchecked, "not fully checked".into(), 1));
            return;
        }
        _ => {
            told.say(Mark::Healthy, format!("healthy · {checked}"));
            return;
        }
    };
    told.say(Mark::Broken, format!("damaged · {checked}"));
    told.row = Some((Mark::Broken, "known findings".into(), 1));
    match health.get("messages") {
        Some(Value::Seq(messages)) if !messages.is_empty() => {
            for message in messages {
                let count = match message.get("count") {
                    Some(Value::Int(count)) => count.to_string(),
                    _ => "?".into(),
                };
                let text = match message.get("text") {
                    Some(Value::Str(text)) => text.as_str(),
                    _ => "?",
                };
                told.detail(format!("{count:>4}×  {text}"));
            }
        }
        _ => told.detail(error),
    }
    // `repair` takes no finding of an older check.
    if outdated {
        return;
    }
    match repair::recipes(health) {
        Ok(recipes) => {
            let names: Vec<_> = recipes.iter().map(|recipe| recipe.matches).collect();
            told.detail(format!(
                "reel repair knows a handgrip: {}",
                names.join(", ")
            ));
            told.next = Some(format!("reel repair {}  (a recipe fits)", folder(video)));
        }
        Err(why) => told.detail(format!("no repair: {why}")),
    }
}

/// What the film is: length, picture, size, tracks, and since when its content is known.
fn film(told: &mut Told, data: &Value, facts: &Facts, when: &dyn Fn(Option<&Value>) -> String) {
    told.say(Mark::Plain, "");
    told.say(Mark::Plain, "Video file");
    let entry = data.get(FACTS);
    let int = |name: &str| match entry.and_then(|entry| entry.get(name)) {
        Some(Value::Int(value)) => Some(*value),
        _ => None,
    };
    let stale = sidecar::why_it_says_nothing(data, FACTS, mp4::VERSION, facts);
    let unreadable = entry.and_then(|entry| entry.get("error")).is_some();
    let mut first = Vec::new();
    if stale.is_none() && !unreadable {
        if let Some(seconds) = int("duration") {
            first.push(span(Duration::from_secs(seconds.max(0) as u64)));
        }
        if let Some(Value::Str(codec)) = entry.and_then(|entry| entry.get("codec")) {
            match (int("width"), int("height")) {
                (Some(width), Some(height)) => first.push(format!("{codec} {width}×{height}")),
                _ => first.push(codec.clone()),
            }
        }
    }
    first.push(size(facts.size));
    told.detail(first.join(" · "));
    match stale {
        Some(why) => told.detail(why),
        // Without a count it is the entry of a container reel cannot read.
        None if int("audio").is_some() => {
            let count = |name: &str, one: &str, many: &str| {
                let n = int(name).unwrap_or(0);
                format!("{n} {}", if n == 1 { one } else { many })
            };
            told.detail(
                [
                    count("audio", "audio track", "audio tracks"),
                    count("subtitles", "subtitle track", "subtitle tracks"),
                    count("chapters", "chapter", "chapters"),
                ]
                .join(" · "),
            );
        }
        None => {}
    }
    match recorded_checksum(data, facts) {
        Some((_, at)) => told.detail(format!(
            "checksum since {} · a bitrot check compares it",
            when(Some(&Value::Str(at)))
        )),
        None => told.detail("no checksum yet · a structure or full check takes one"),
    }
}

/// What reel changed in the film itself: the blocks `chapters` and `repair`.
fn changes(told: &mut Told, data: &Value, when: &dyn Fn(Option<&Value>) -> String) {
    let chapters = data.get("chapters").map(|block| {
        let marks = match block.get("marks") {
            Some(Value::Int(marks)) => format!("{marks} marks"),
            _ => "marks".into(),
        };
        (block, marks)
    });
    let repair = data.get("repair").map(|block| {
        let recipes = match block.get("recipes") {
            Some(Value::Seq(recipes)) => recipes
                .iter()
                .filter_map(|recipe| match recipe {
                    Value::Str(name) => Some(name.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join(", "),
            _ => String::new(),
        };
        (block, recipes)
    });
    let blocks: Vec<_> = [("chapters", chapters), ("repair", repair)]
        .into_iter()
        .filter_map(|(kind, block)| block.map(|(block, what)| (kind, block, what)))
        .collect();
    if blocks.is_empty() {
        return;
    }
    told.say(Mark::Plain, "");
    told.say(Mark::Plain, "Changed by reel");
    for (kind, block, what) in blocks {
        let how = match block.get("how") {
            Some(Value::Str(how)) => format!(" ({how})"),
            _ => String::new(),
        };
        told.detail(format!("{kind:<8}  {}  {what}{how}", when(block.get("at"))));
    }
}

/// Every way back, oldest first; the next `undo` takes the last.
fn ways_back(told: &mut Told, video: &Path, data: &Value, when: &dyn Fn(Option<&Value>) -> String) {
    let ways = undo::ways_back(data);
    if ways.is_empty() {
        return;
    }
    told.say(Mark::Plain, "");
    let file = quoted(&video.display().to_string());
    told.say(
        Mark::Plain,
        format!("Ways back · reel undo {file} takes the last"),
    );
    for (index, way) in ways.iter().enumerate() {
        let did = match way.get("did") {
            Some(Value::Str(did)) => did.as_str(),
            _ => "?",
        };
        let mut line = format!("{did:<8}  {}", when(way.get("at")));
        if let Some(Value::Str(original)) = way.get("original") {
            line.push_str(&format!("  old original {original}"));
        }
        if index + 1 == ways.len() {
            line.push_str("  ← next undo");
        }
        told.detail(line);
    }
}

/// Lines of `history` shown, the newest; the sidecar keeps ten.
const RECENT: usize = 5;

/// The last checks and changes, oldest first.
fn history(told: &mut Told, data: &Value, when: &dyn Fn(Option<&Value>) -> String) {
    let Some(Value::Seq(lines)) = data.get(HISTORY) else {
        return;
    };
    if lines.is_empty() {
        return;
    }
    told.say(Mark::Plain, "");
    told.say(Mark::Plain, "History");
    for line in &lines[lines.len().saturating_sub(RECENT)..] {
        let mut said = vec![when(line.get("at"))];
        for field in ["did", "undid", "took", "level"] {
            if let Some(Value::Str(value)) = line.get(field) {
                said.push(value.clone());
            }
        }
        let mut said = said.join("  ");
        if let Some(Value::Str(error)) = line.get("error") {
            said.push_str(&format!("  ✗ {error}"));
        }
        told.detail(said);
    }
}

/// A sidecar's UTC time as the clock on the wall shows it, to the minute.
pub fn moment<Zone: TimeZone>(at: &str, zone: &Zone) -> String
where
    Zone::Offset: Display,
{
    match DateTime::parse_from_rfc3339(at) {
        Ok(moment) => moment
            .with_timezone(zone)
            .format("%Y-%m-%d %H:%M")
            .to_string(),
        Err(_) => at.to_string(),
    }
}

/// Bytes as a person reads them, in powers of 1000 as disks are sold: `1.35 GB`.
pub fn size(bytes: u64) -> String {
    let value = bytes as f64;
    match bytes {
        0..1000 => format!("{bytes} B"),
        1000..1_000_000 => format!("{:.1} kB", value / 1e3),
        1_000_000..1_000_000_000 => format!("{:.1} MB", value / 1e6),
        _ => format!("{:.2} GB", value / 1e9),
    }
}

/// What the container says comes first, under `container` and without a time, as it was said
/// while reading; then every picture and sound track, and any other track complained about, each
/// complaint with the time of its sample, in the order the samples are decoded.
fn lines(look: &Look) -> Vec<(Level, Mark, String)> {
    let mut lines = Vec::new();
    if let Some(name) = look.unread {
        let said = format!("container ({name})  not checked: reel cannot read it");
        lines.push((Level::Info, Mark::Unchecked, said));
    }
    let complaint = |at: Option<f64>, text: &str| {
        let at = at.map_or("?".to_string(), clock);
        (Level::Warning, Mark::Plain, format!("    {at}  {text}"))
    };
    let container: Vec<_> = look.said.iter().filter(|s| s.stream.is_none()).collect();
    if !container.is_empty() {
        lines.push((Level::Info, Mark::Broken, "container".to_string()));
        lines.extend(container.iter().map(|said| complaint(said.at, &said.text)));
    }
    let tracks: Vec<_> = look
        .streams
        .iter()
        .enumerate()
        .filter(|&(index, stream)| {
            matches!(stream.kind, Kind::Video | Kind::Audio)
                || look.said.iter().any(|said| said.stream == Some(index))
        })
        .collect();
    for &(index, stream) in &tracks {
        let kind = stream.kind.name();
        let codec = stream.codec.unwrap_or("?");
        let track = format!("track {index} ({kind}, {codec})");
        let said: Vec<_> = look
            .said
            .iter()
            .filter(|said| said.stream == Some(index))
            .collect();
        lines.push(if !said.is_empty() {
            (Level::Info, Mark::Broken, track)
        } else if look.checked.contains(&index) {
            (Level::Info, Mark::Healthy, track)
        } else {
            let why = "not checked: reel has no checker for this codec";
            let mark = if stream.attached {
                Mark::Skipped
            } else {
                Mark::Unchecked
            };
            (Level::Info, mark, format!("{track}  {why}"))
        });
        lines.extend(said.iter().map(|said| complaint(said.at, &said.text)));
    }
    lines
}

/// Seconds as ffmpeg's `time=` shows them: hours, minutes, seconds and hundredths.
fn clock(seconds: f64) -> String {
    let hundredths = (seconds.abs() * 100.0).round() as u64;
    let sign = if seconds < 0.0 && hundredths > 0 {
        "-"
    } else {
        ""
    };
    format!(
        "{sign}{:02}:{:02}:{:02}.{:02}",
        hundredths / 360_000,
        hundredths / 6000 % 60,
        hundredths / 100 % 60,
        hundredths % 100
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mp4::Stream;
    use crate::verify::Said;
    use chrono::Utc;

    const FILE_BLOCK: &str = "\
reel: 1
file:
  size: 1354714098
  mtime: '2026-12-22T15:24:20Z'
";

    /// A healthy film with chapters written into it, then mended, so two ways back stand. It goes
    /// on from `FILE_BLOCK`, inside `file`.
    const CHANGED: &str = "  checksum:
    algorithm: xxh3-128
    value: 0123456789abcdef0123456789abcdef
    at: '2026-12-23T10:00:00Z'
facts:
  version: 1
  duration: 4663
  codec: h264
  width: 1280
  height: 720
  audio: 1
  subtitles: 0
  chapters: 16
health:
  at: '2026-12-23T10:00:00Z'
  version: 3
  level: deep
chapters:
  at: '2026-12-23T01:13:25Z'
  how: in-place
  marks: 16
repair:
  at: '2026-12-23T01:24:01Z'
  how: in-place
  recipes:
  - timescale not set
undo:
- did: chapters
  at: '2026-12-23T01:13:25Z'
- did: repair
  at: '2026-12-23T01:24:01Z'
  original: .reel/originals/Film/a.mp4
history:
- at: '2026-12-23T01:13:25Z'
  did: chapters
- at: '2026-12-23T01:24:01Z'
  did: repair
  level: full
";

    fn found(text: &str) -> Looked {
        Looked::Found {
            data: crate::yaml::load(text).unwrap(),
            facts: Facts {
                size: 1354714098,
                mtime: "2026-12-22T15:24:20Z".to_string(),
            },
        }
    }

    type Row = Option<(Mark, String, usize)>;

    fn shown(looked: &Looked) -> (Vec<String>, Row, Option<String>) {
        let told = told(Path::new("/films/Film/a.mp4"), looked, &Utc);
        let lines = told
            .lines
            .into_iter()
            .map(|(mark, line)| format!("{mark:?} {line}"))
            .collect();
        (lines, told.row, told.next)
    }

    #[test]
    fn a_changed_film_tells_its_state_facts_changes_and_ways_back_with_the_next_undo_last() {
        let (lines, row, next) = shown(&found(&format!("{FILE_BLOCK}{CHANGED}")));
        assert_eq!(
            lines,
            [
                "Healthy healthy · full check 2026-12-23 10:00",
                "Plain ",
                "Plain Video file",
                "Plain   1 h 17 min · h264 1280×720 · 1.35 GB",
                "Plain   1 audio track · 0 subtitle tracks · 16 chapters",
                "Plain   checksum since 2026-12-23 10:00 · a bitrot check compares it",
                "Plain ",
                "Plain Changed by reel",
                "Plain   chapters  2026-12-23 01:13  16 marks (in-place)",
                "Plain   repair    2026-12-23 01:24  timescale not set (in-place)",
                "Plain ",
                "Plain Ways back · reel undo /films/Film/a.mp4 takes the last",
                "Plain   chapters  2026-12-23 01:13",
                "Plain   repair    2026-12-23 01:24  old original .reel/originals/Film/a.mp4  ← next undo",
                "Plain ",
                "Plain History",
                "Plain   2026-12-23 01:13  chapters",
                "Plain   2026-12-23 01:24  repair  full",
            ]
        );
        assert_eq!((row, next), (None, None));
    }

    #[test]
    fn a_finding_tells_each_message_and_leads_to_repair_only_where_a_recipe_fits() {
        let damaged = |text: &str| {
            found(&format!(
                "{FILE_BLOCK}health:\n  at: '2026-12-23T10:00:00Z'\n  version: 3\n  level: quick\n  error: bent\n  messages:\n  - count: 3\n    text: '{text}'\n"
            ))
        };
        let (lines, row, next) = shown(&damaged("[mjpeg] EOI missing, emulating"));
        assert_eq!(
            lines[..3],
            [
                "Broken damaged · structure check 2026-12-23 10:00",
                "Plain      3×  [mjpeg] EOI missing, emulating",
                "Plain   reel repair knows a handgrip: [mjpeg] EOI missing",
            ]
        );
        assert_eq!(row, Some((Mark::Broken, "known findings".into(), 1)));
        assert_eq!(
            next.as_deref(),
            Some("reel repair /films/Film  (a recipe fits)")
        );
        assert!(lines.contains(
            &"Plain   no checksum yet · a structure or full check takes one".to_string()
        ));

        let (lines, _, next) = shown(&damaged("[h264] Invalid NAL unit size (9 > 3)."));
        assert!(lines[2].starts_with("Plain   no repair: "), "{}", lines[2]);
        assert_eq!(next, None);
    }

    #[test]
    fn a_check_of_an_older_reel_is_told_with_its_finding_and_leads_to_a_full_check() {
        let older = |more: &str| {
            found(&format!(
                "{FILE_BLOCK}health:\n  at: '2026-12-23T10:00:00Z'\n  version: 1\n  level: full\n{more}"
            ))
        };
        let again = "reel check --level full /films/Film  (checks the video file anew)";
        let (lines, row, next) = shown(&older(""));
        assert_eq!(
            lines[0],
            "Waiting checked by an older reel · full check 2026-12-23 10:00"
        );
        assert_eq!(
            row,
            Some((Mark::Waiting, "checked by an older reel".into(), 1))
        );
        assert_eq!(next.as_deref(), Some(again));

        // a recipe fits, but `repair` takes no finding of an older check
        let (lines, row, next) = shown(&older(
            "  error: bent\n  messages:\n  - count: 3\n    text: '[mjpeg] EOI missing, emulating'\n",
        ));
        assert_eq!(
            lines[..3],
            [
                "Broken damaged · full check 2026-12-23 10:00 · checked by an older reel",
                "Plain      3×  [mjpeg] EOI missing, emulating",
                "Plain ",
            ]
        );
        assert_eq!(row, Some((Mark::Broken, "known findings".into(), 1)));
        assert_eq!(next.as_deref(), Some(again));
    }

    #[test]
    fn a_film_without_a_usable_sidecar_says_what_that_means_and_leads_to_check() {
        let empty = |trouble, why: &str| Looked::Empty {
            trouble,
            why: why.to_string(),
        };
        let (lines, row, next) = shown(&empty(Trouble::Missing, "no sidecar yet"));
        assert_eq!(
            lines,
            ["Waiting not checked · no sidecar yet, reel has never checked this video file"]
        );
        assert_eq!(row, Some((Mark::Waiting, "not checked".into(), 1)));
        assert_eq!(
            next.as_deref(),
            Some("reel check /films/Film  (records the video file in its sidecar)")
        );

        let (lines, _, next) = shown(&empty(Trouble::Broken, "no reel key"));
        assert_eq!(
            lines,
            [
                "Waiting not checked · the sidecar is broken: no reel key",
                "Plain   reel check sets it aside as a.mp4.reel.broken and checks the video file anew",
            ]
        );
        assert!(next.is_some());

        let (lines, row, next) = shown(&empty(Trouble::Newer, sidecar::NEWER));
        assert_eq!(lines, [format!("Waiting unknown · {}", sidecar::NEWER)]);
        assert_eq!(row, Some((Mark::Waiting, "sidecar unusable".into(), 1)));
        assert_eq!(next, None);
    }

    #[test]
    fn a_film_changed_since_its_check_is_not_checked_and_its_old_facts_are_not_told() {
        let (lines, row, _) = shown(&found(&format!(
            "reel: 1\nfile:\n  size: 7\n  mtime: '2026-12-22T15:24:20Z'\n{}",
            &CHANGED[CHANGED.find("facts:").unwrap()..]
        )));
        assert_eq!(
            lines[0],
            "Waiting not checked · health describes a different file"
        );
        assert_eq!(lines[3], "Plain   1.35 GB");
        assert_eq!(lines[4], "Plain   facts describes a different file");
        assert_eq!(row, Some((Mark::Waiting, "not checked".into(), 1)));
    }

    #[test]
    fn a_size_reads_in_powers_of_a_thousand() {
        assert_eq!(size(17), "17 B");
        assert_eq!(size(19_600), "19.6 kB");
        assert_eq!(size(812_000_000), "812.0 MB");
        assert_eq!(size(1_354_714_098), "1.35 GB");
    }

    #[test]
    fn a_time_reads_as_ffmpeg_shows_it() {
        assert_eq!(clock(0.0), "00:00:00.00");
        assert_eq!(clock(0.042_666), "00:00:00.04");
        assert_eq!(clock(4662.698), "01:17:42.70");
        assert_eq!(clock(-0.083), "-00:00:00.08");
    }

    fn stream(kind: Kind, codec: Option<&'static str>) -> Stream {
        Stream {
            kind,
            codec,
            width: None,
            height: None,
            track: Some(0),
            attached: false,
        }
    }

    fn said(stream: Option<usize>, at: Option<f64>, text: &str) -> Said {
        Said {
            stream,
            at,
            text: text.to_string(),
        }
    }

    #[test]
    fn every_complaint_is_told_under_its_track_and_none_is_folded_together() {
        let look = Look {
            streams: vec![
                stream(Kind::Video, Some("h264")),
                stream(Kind::Subtitle, Some("mov_text")),
                stream(Kind::Audio, Some("aac")),
                stream(Kind::Audio, None),
            ],
            checked: vec![0, 2],
            said: vec![
                said(None, None, "[mpegts] PES packet size mismatch"),
                said(Some(0), Some(10.0), "[h264] error while decoding MB 1 2"),
                said(Some(0), Some(10.0), "[h264] error while decoding MB 1 2"),
            ],
            ..Look::default()
        };
        let lines: Vec<_> = lines(&look)
            .into_iter()
            .map(|(level, mark, line)| format!("{level:?} {mark:?} {line}"))
            .collect();
        assert_eq!(
            lines,
            [
                "Info Broken container",
                "Warning Plain     ?  [mpegts] PES packet size mismatch",
                "Info Broken track 0 (video, h264)",
                "Warning Plain     00:00:10.00  [h264] error while decoding MB 1 2",
                "Warning Plain     00:00:10.00  [h264] error while decoding MB 1 2",
                "Info Healthy track 2 (audio, aac)",
                "Info Unchecked track 3 (audio, ?)  not checked: reel has no checker for this codec",
            ]
        );
    }
}

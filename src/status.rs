//! `reel status [PATH]`: how the collection stands – healthy, damaged, not checked, due, waiting
//! – told from the sidecars and a `stat` of each film. No film is read and nothing is written.

use std::fmt::Display;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use chrono::{DateTime, Local, TimeZone, Utc};
use rayon::prelude::*;

use crate::check::{Leads, checked_at};
use crate::cli;
use crate::cli::CheckLevel;
use crate::collection::{self, find_videos};
use crate::config::{self, Config, Intervals, Setting};
use crate::output::{Exit, Level, Mark, Output, Summary, counted, json_text, span};
use crate::show::{self, Condition, OUTDATED};
use crate::sidecar::{self, FACTS, HEALTH, Looked, Trouble};
use crate::yaml::Value;
use crate::{chapters, copies, due, mp4, repair};

pub const NO_ROOT: &str = "No reel folder found. To start: reel run /path/to/collection";

/// Films that need a person, named one by one without `-v`; the rest are counted.
const LISTED: usize = 10;

/// Where the levels a film can be due at are counted in `Tally::due`, shallowest first.
const BITROT: usize = 0;
const STRUCTURE: usize = 1;
const FULL: usize = 2;

/// The rows of the summary a film can be counted in by its state; each film is in exactly one.
type State = (Mark, &'static str);
const DAMAGED: State = (Mark::Broken, "damaged");
const UNUSABLE: State = (Mark::Waiting, "sidecar unusable");
const CHANGED: State = (Mark::Waiting, "changed since the check");
const BY_OLDER: State = (Mark::Waiting, OUTDATED);
const NOT_CHECKED: State = (Mark::Waiting, "not checked");
const PARTLY: State = (Mark::Unchecked, "not fully checked");
const HEALTHY: State = (Mark::Healthy, "healthy");

/// One film as the collection's standing holds it.
#[derive(Debug)]
pub struct Film {
    pub path: PathBuf,
    pub state: State,
    /// When the file lying there was last checked, at any level that reads it.
    pub last: Option<String>,
    pub size: u64,
    /// Whether a repaired or chapter copy waits for `reel review`.
    pub copy: bool,
}

/// A film that needs a person: what was found, and when, so the newest comes first.
struct Finding {
    film: PathBuf,
    at: String,
    mark: Mark,
    text: String,
    health: Option<Value>,
    /// Found by an older reel: the film is to be checked again before anything else.
    outdated: bool,
}

#[derive(Default)]
struct Tally {
    films: usize,
    healthy: usize,
    /// Films without a finding that have tracks reel cannot check, and which; none is `healthy`.
    partly: Vec<(PathBuf, String)>,
    damaged: usize,
    /// Sidecars no reel check can help: written by a newer reel, or out of reach.
    unusable: usize,
    changed: usize,
    /// Without a finding, but checked by a reel whose check had another version; `reel run`
    /// checks them again.
    outdated: usize,
    not_checked: usize,
    chapter_copies: usize,
    repair_copies: usize,
    without_chapters: usize,
    /// Of the films checked, those due again at each of `LEVELS`.
    due: [usize; 3],
    unsummed: usize,
    findings: Vec<Finding>,
    /// Films and their bytes still to check at `full`: never, changed since, or due again.
    full_films: usize,
    full_bytes: u64,
    /// Bytes and seconds of the full checks timed so far, for the time the rest takes.
    timed_bytes: u64,
    timed_seconds: f64,
}

impl Tally {
    /// Counts a film and says which state it was counted in.
    fn add(
        &mut self,
        video: &Path,
        looked: &Looked,
        intervals: &Intervals,
        now: DateTime<Utc>,
    ) -> State {
        self.films += 1;
        let (data, facts) = match looked {
            Looked::Found { data, facts } => (data, facts),
            Looked::Empty {
                trouble: Trouble::Missing | Trouble::Broken,
                ..
            } => {
                self.not_checked += 1;
                self.still_full(fs::metadata(video).map_or(0, |meta| meta.len()));
                return NOT_CHECKED;
            }
            Looked::Empty { why, .. } => {
                self.unusable += 1;
                self.findings.push(Finding {
                    film: video.to_path_buf(),
                    at: String::new(),
                    mark: Mark::Waiting,
                    text: why.clone(),
                    health: None,
                    outdated: false,
                });
                return UNUSABLE;
            }
        };
        let health = data.get(HEALTH);
        let condition = show::condition(data, facts);
        let state = match condition {
            Condition::NotChecked(why) => {
                let state = if why.ends_with("describes a different file") {
                    self.changed += 1;
                    CHANGED
                } else {
                    self.not_checked += 1;
                    NOT_CHECKED
                };
                self.still_full(facts.size);
                return state;
            }
            Condition::Outdated => {
                self.outdated += 1;
                self.still_full(facts.size);
                return BY_OLDER;
            }
            Condition::Damaged {
                first,
                in_facts,
                outdated,
            } => {
                self.damaged += 1;
                let at = match health.and_then(|entry| entry.get("at")) {
                    Some(Value::Str(at)) => at.clone(),
                    _ => String::new(),
                };
                let mut text = if in_facts {
                    format!("the facts cannot be read: {first}")
                } else {
                    first.to_string()
                };
                if outdated {
                    text += &format!(" · {OUTDATED}");
                }
                self.findings.push(Finding {
                    film: video.to_path_buf(),
                    at,
                    mark: Mark::Broken,
                    text,
                    health: health.cloned(),
                    outdated,
                });
                if outdated {
                    self.still_full(facts.size);
                    return DAMAGED;
                }
                DAMAGED
            }
            Condition::Healthy | Condition::Partly(_) => {
                let state = match condition {
                    Condition::Partly(tracks) => {
                        self.partly.push((video.to_path_buf(), tracks));
                        PARTLY
                    }
                    _ => {
                        self.healthy += 1;
                        HEALTHY
                    }
                };
                let chapters = data.get(FACTS).and_then(|entry| entry.get("chapters"));
                if sidecar::is_current(data, facts, FACTS, mp4::VERSION)
                    && chapters == Some(&Value::Int(0))
                {
                    self.without_chapters += 1;
                }
                match due::last_compared(data, facts) {
                    None => self.unsummed += 1,
                    Some(last) if due::due(Some(&last), intervals.bitrot.value, now) => {
                        self.due[BITROT] += 1;
                    }
                    Some(_) => {}
                }
                state
            }
        };
        let last = |level| due::last_checked(data, level);
        if due::due(last(CheckLevel::Structure), intervals.structure.value, now) {
            self.due[STRUCTURE] += 1;
        }
        if due::due(last(CheckLevel::Full), intervals.full.value, now) {
            self.due[FULL] += 1;
            self.still_full(facts.size);
        }
        let health = health.expect("a checked video file has its health entry");
        if let (Some("full"), Some(Value::Float(seconds))) =
            (checked_at(health), health.get("seconds"))
            && *seconds > 0.0
        {
            self.timed_bytes += facts.size;
            self.timed_seconds += seconds;
        }
        state
    }

    fn still_full(&mut self, bytes: u64) {
        self.full_films += 1;
        self.full_bytes += bytes;
    }

    /// How long the full checks still to do take, at the pace of those timed so far.
    fn full_seconds(&self) -> Option<f64> {
        (self.timed_bytes > 0 && self.timed_seconds > 0.0)
            .then(|| self.full_bytes as f64 * self.timed_seconds / self.timed_bytes as f64)
    }
}

/// The old originals of in-place repairs waiting in `.reel/originals/`.
#[derive(Debug, Default, PartialEq)]
struct Originals {
    count: usize,
    bytes: u64,
    /// When the first of them has waited `keep-originals` long.
    first_expires: Option<DateTime<Utc>>,
}

/// When an old original has waited `keep` long, the moment `reel run` deletes it.
///
/// shortcut: when an original was put aside is its ctime, which link and rename set; a copy of
/// the whole collection resets it and so only lengthens the wait. Switch to the `at` of its way
/// back, here and in `reel run` alike, if that turns out too long.
pub fn expires(meta: &fs::Metadata, keep: Duration) -> Option<DateTime<Utc>> {
    DateTime::from_timestamp(meta.ctime(), 0).map(|stored| stored + keep)
}

fn old_originals(folder: &Path, keep: Duration) -> Originals {
    let mut originals = Originals::default();
    for file in collection::walk(folder) {
        let Ok(meta) = fs::symlink_metadata(&file) else {
            continue;
        };
        if file.file_name() == Some(".ignore".as_ref()) || !meta.is_file() {
            continue;
        }
        originals.count += 1;
        originals.bytes += meta.len();
        let expires = expires(&meta, keep);
        originals.first_expires = match (originals.first_expires, expires) {
            (Some(first), Some(expires)) => Some(first.min(expires)),
            (first, expires) => first.or(expires),
        };
    }
    originals
}

/// A duration as the config takes it: `30d`, `2h`, `1h30m`.
pub fn written(duration: Duration) -> String {
    let mut left = duration.as_secs();
    let mut text = String::new();
    for (unit, seconds) in [("d", 86_400), ("h", 3_600), ("m", 60), ("s", 1)] {
        if left >= seconds {
            text += &format!("{}{unit}", left / seconds);
            left %= seconds;
        }
    }
    if text.is_empty() { "0s".into() } else { text }
}

fn originals_line<Zone: TimeZone>(
    originals: &Originals,
    keep: Duration,
    now: DateTime<Utc>,
    zone: &Zone,
) -> String
where
    Zone::Offset: Display,
{
    let mut text = format!(
        "{} in .reel/originals/ · {}",
        counted(originals.count, "old original", "old originals"),
        show::size(originals.bytes)
    );
    if let Some(first) = originals.first_expires {
        let date = first.with_timezone(zone).format("%Y-%m-%d");
        let keep = written(keep);
        if first <= now {
            text += &format!(
                " · the first expired {date} (keep-originals {keep}), reel run deletes it"
            );
        } else {
            text += &format!(
                " · the first expires {date} (keep-originals {keep}), then reel run deletes it"
            );
        }
    }
    text
}

/// How many runs the full check still takes at the budget, where its time can be told.
fn full_line(tally: &Tally, budget: &Setting<Option<Duration>>) -> (String, Option<u64>) {
    let mut text = format!(
        "{} ({}) still need a full check",
        counted(tally.full_films, "video file", "video files"),
        show::size(tally.full_bytes)
    );
    let Some(seconds) = tally.full_seconds() else {
        text += " · how long shows once reel has timed a full check";
        return (text, None);
    };
    text += &format!(" · about {}", span(Duration::from_secs_f64(seconds)));
    let Some(budget_time) = budget.value else {
        text += " in one run without a budget";
        return (text, None);
    };
    let runs = (seconds / budget_time.as_secs_f64()).ceil().max(1.0) as u64;
    text += &format!(
        ", {} at budget {} ({})",
        counted(runs as usize, "run", "runs"),
        span(budget_time),
        budget.source.name()
    );
    (text, Some(runs))
}

/// How a collection stands, for `reel status` and `reel browser` alike.
pub struct Standing {
    tally: Tally,
    summary: Summary,
    originals: Originals,
    pub films: Vec<Film>,
}

/// How far a look at a collection has come. Finding the films is quick next to reading their
/// sidecars, so the total is known from early on; it is 0 until then.
#[derive(Default)]
pub struct Progress {
    pub total: AtomicUsize,
    pub read: AtomicUsize,
}

/// The path typed, or else the root of the collection around the current folder.
pub fn place(path: Option<&Path>) -> Result<PathBuf, String> {
    match path {
        Some(path) => Ok(path.to_path_buf()),
        None => match config::find_root(Path::new(".")) {
            Ok(Some(root)) => Ok(root),
            Ok(None) => Err(NO_ROOT.into()),
            Err(error) => Err(format!(".: {error}")),
        },
    }
}

pub fn standing(
    path: &Path,
    extensions: &cli::Extensions,
    config: &Config,
    now: DateTime<Utc>,
    progress: &Progress,
) -> Standing {
    let wanted = config.wanted(extensions);
    let mut tally = Tally::default();
    let videos = find_videos(path, &wanted);
    progress.total.store(videos.len(), Ordering::Relaxed);
    // Reading the sidecars is most of the time and each stands alone: one per core.
    let looked: Vec<_> = videos
        .into_par_iter()
        .map(|video| {
            let waiting = |folder| copies::copy_path(&video, folder).is_file();
            let copies = (waiting(chapters::FOLDER), waiting(repair::FOLDER));
            let looked = sidecar::look_at(&video);
            progress.read.fetch_add(1, Ordering::Relaxed);
            (video, looked, copies)
        })
        .collect();
    let mut films = Vec::with_capacity(looked.len());
    for (video, looked, (chapter_copy, repair_copy)) in looked {
        let state = tally.add(&video, &looked, &config.intervals, now);
        tally.chapter_copies += usize::from(chapter_copy);
        tally.repair_copies += usize::from(repair_copy);
        let (last, size) = match &looked {
            // What was checked before the film changed says nothing about the one lying there.
            Looked::Found { data, facts } => (
                (state != CHANGED)
                    .then(|| due::last_checked(data, CheckLevel::Bitrot).map(String::from))
                    .flatten(),
                facts.size,
            ),
            Looked::Empty { .. } => (None, fs::metadata(&video).map_or(0, |meta| meta.len())),
        };
        films.push(Film {
            path: video,
            state,
            last,
            size,
            copy: chapter_copy || repair_copy,
        });
    }
    let keep = config.keep_originals.value;
    let originals = match config::find_root(path) {
        Ok(Some(root)) => old_originals(&root.join(config::FOLDER).join(repair::ORIGINALS), keep),
        _ => Originals::default(),
    };
    // Newest first; a sidecar out of reach has no time and comes last.
    tally
        .findings
        .sort_by(|a, b| b.at.cmp(&a.at).then(a.film.cmp(&b.film)));
    let mut leads = Leads::default();
    for finding in tally.findings.iter().filter(|finding| !finding.outdated) {
        leads.note(&finding.film, finding.health.as_ref());
    }
    let shown = extensions.before(path);
    let attention = tally.damaged + tally.unusable;
    let old_findings = tally.findings.iter().filter(|f| f.outdated).count();
    let outdated = tally.outdated + old_findings;
    let to_check = tally.changed + outdated + tally.not_checked;
    let next = if attention > old_findings {
        let count = attention - old_findings;
        leads.next(
            &shown,
            &counted(count, "video file needs you", "video files need you"),
        )
    } else if tally.repair_copies + tally.chapter_copies > 0 {
        let waiting = tally.repair_copies + tally.chapter_copies;
        let copies = counted(waiting, "copy waits", "copies wait");
        Some(format!("reel review {shown}  ({copies})"))
    } else if to_check > 0 {
        let films = counted(to_check, "video file", "video files");
        // A run that is told to check nothing would leave them as they are.
        let command = match config.check.value {
            None => "check --level full",
            // Named, because nobody thinks of it before the first run takes days; the option
            // would go before a budget of the collection's own.
            Some(_) if config.budget.value.is_none() => "run --budget 2h",
            Some(_) => "run",
        };
        Some(format!("reel {command} {shown}  ({films} to check)"))
    } else if tally.without_chapters > 0 {
        let films = counted(tally.without_chapters, "video file", "video files");
        Some(format!("reel chapters {shown}  ({films} without chapters)"))
    } else {
        None
    };
    let row = |(mark, label): State, count| (mark, label.to_string(), count);
    let summary = Summary {
        headline: format!(
            "Read the sidecars of {}",
            counted(tally.films, "video file", "video files")
        ),
        rows: vec![
            row(DAMAGED, tally.damaged),
            row(UNUSABLE, tally.unusable),
            (
                Mark::Waiting,
                "waiting copies".into(),
                tally.chapter_copies + tally.repair_copies,
            ),
            row(CHANGED, tally.changed),
            row(BY_OLDER, tally.outdated),
            row(NOT_CHECKED, tally.not_checked),
            row(PARTLY, tally.partly.len()),
            (
                Mark::Skipped,
                "without chapters".into(),
                tally.without_chapters,
            ),
            (Mark::Skipped, "full check due".into(), tally.due[FULL]),
            (
                Mark::Skipped,
                "structure check due".into(),
                tally.due[STRUCTURE],
            ),
            (Mark::Skipped, "bitrot check due".into(), tally.due[BITROT]),
            (
                Mark::Skipped,
                "no checksum yet (taken by the next check)".into(),
                tally.unsummed,
            ),
            (Mark::Skipped, "old originals".into(), originals.count),
            row(HEALTHY, tally.healthy),
        ],
        next,
    };
    Standing {
        tally,
        summary,
        originals,
        films,
    }
}

pub fn run(args: &cli::Status, output: &Output) -> Exit {
    let path = match place(args.path.as_deref()) {
        Ok(path) => path,
        Err(why) => return stop(output, &why),
    };
    let config = match config::for_path(&path) {
        Ok(config) => config,
        Err(why) => return stop(output, &why),
    };
    let now = Utc::now();
    let standing = standing(&path, &args.extensions, &config, now, &Progress::default());
    let Standing {
        tally,
        summary,
        originals,
        ..
    } = &standing;
    // Status records nothing, so nothing is new: 1 says a person has something to look at.
    let exit = Exit::news(
        tally.damaged + tally.unusable + tally.repair_copies + tally.chapter_copies,
        false,
    );
    if args.json {
        // Straight to stdout: the time in front of each line of a log would break the JSON.
        println!("{}", standing.json(&config, &[]));
        return exit;
    }
    let listed = if output.shows(Level::Debug) {
        tally.findings.len()
    } else {
        LISTED
    };
    for finding in tally.findings.iter().take(listed) {
        let film = finding.film.strip_prefix(&path).unwrap_or(&finding.film);
        let text = format!("{}  {}", film.display(), finding.text);
        output.log(Level::Info, finding.mark, &text);
    }
    if tally.findings.len() > listed {
        let more = tally.findings.len() - listed;
        output.log(
            Level::Info,
            Mark::Plain,
            &format!("  … and {more} more · reel status -v lists them all"),
        );
    }
    for (film, tracks) in &tally.partly {
        let film = film.strip_prefix(&path).unwrap_or(film).display();
        let text = format!("{film}  not fully checked · {tracks}");
        output.log(Level::Debug, Mark::Unchecked, &text);
    }
    if originals.count > 0 {
        output.log(
            Level::Info,
            Mark::Skipped,
            &originals_line(originals, config.keep_originals.value, now, &Local),
        );
    }
    if tally.full_films > 0 {
        let (full, _) = full_line(tally, &config.budget);
        output.log(Level::Info, Mark::Skipped, &full);
    }
    output.summary(summary, false);
    exit
}

impl Standing {
    /// The standing as one JSON object, with `extra` fields behind it.
    pub fn json(&self, config: &Config, extra: &[(&str, String)]) -> String {
        let Standing {
            tally,
            summary,
            originals,
            ..
        } = self;
        let (_, runs) = full_line(tally, &config.budget);
        let null = |value: Option<String>| value.unwrap_or_else(|| "null".into());
        let findings: Vec<_> = tally
            .findings
            .iter()
            .map(|finding| {
                let at = (!finding.at.is_empty()).then(|| json_text(&finding.at));
                format!(
                    r#"{{"file":{},"mark":"{}","finding":{},"at":{}}}"#,
                    json_text(&finding.film.display().to_string()),
                    finding.mark.name(),
                    json_text(&finding.text),
                    null(at)
                )
            })
            .collect();
        let full = format!(
            r#"{{"files":{},"bytes":{},"seconds":{},"runs":{}}}"#,
            tally.full_films,
            tally.full_bytes,
            null(
                tally
                    .full_seconds()
                    .map(|seconds| format!("{}", seconds.round()))
            ),
            null(runs.map(|runs| runs.to_string()))
        );
        let expires = originals
            .first_expires
            .map(|moment| json_text(&sidecar::as_timestamp(moment)));
        let kept = format!(
            r#"{{"count":{},"bytes":{},"first_expires":{}}}"#,
            originals.count,
            originals.bytes,
            null(expires)
        );
        let mut fields = vec![
            ("findings", format!("[{}]", findings.join(","))),
            ("full_check", full),
            ("old_originals", kept),
        ];
        fields.extend_from_slice(extra);
        summary.json(&fields)
    }
}

fn stop(output: &Output, why: &str) -> Exit {
    output.log(Level::Error, Mark::Broken, why);
    Exit::Failed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collection::tests::scratch;
    use crate::sidecar::Facts;
    use crate::yaml;

    const NOW: &str = "2026-12-23T10:00:00Z";

    fn now() -> DateTime<Utc> {
        NOW.parse().unwrap()
    }

    fn facts() -> Facts {
        Facts {
            size: 1000,
            mtime: "2026-12-01T00:00:00Z".into(),
        }
    }

    const FILE: &str = "reel: 1\nfile:\n  size: 1000\n  mtime: '2026-12-01T00:00:00Z'\n";
    const SUM: &str = "  checksum:\n    algorithm: xxh3-128\n    value: 0123456789abcdef0123456789abcdef\n    at: '2026-12-01T00:00:00Z'\n";
    const FACTS_NO_CHAPTERS: &str = "facts:\n  version: 1\n  chapters: 0\n";

    fn health(level: &str, at: &str, more: &str) -> String {
        format!("health:\n  at: '{at}'\n  version: 3\n  level: {level}\n{more}")
    }

    fn tally_of(sidecars: &[String], intervals: &Intervals) -> Tally {
        let mut tally = Tally::default();
        for (index, text) in sidecars.iter().enumerate() {
            let looked = Looked::Found {
                data: yaml::load(text).unwrap(),
                facts: facts(),
            };
            let video = PathBuf::from(format!("/nowhere/{index}.mp4"));
            tally.add(&video, &looked, intervals, now());
        }
        tally
    }

    fn intervals(bitrot: Option<u64>, full: Option<u64>) -> Intervals {
        let days = |count: Option<u64>| Setting {
            value: count.map(|count| Duration::from_secs(count * 86_400)),
            source: config::Source::Config,
        };
        Intervals {
            bitrot: days(bitrot),
            structure: days(None),
            full: days(full),
        }
    }

    #[test]
    fn each_film_counts_where_its_sidecar_puts_it() {
        let older = health("full", "2026-12-20T00:00:00Z", "").replace("version: 3", "version: 2");
        let sidecars = [
            // healthy, full, with checksum, without chapters
            format!(
                "{FILE}{SUM}{FACTS_NO_CHAPTERS}{}",
                health("full", "2026-12-20T00:00:00Z", "")
            ),
            // healthy at structure without a checksum
            format!("{FILE}{}", health("structure", "2026-12-20T00:00:00Z", "")),
            // damaged
            format!(
                "{FILE}{}",
                health("structure", "2026-12-21T00:00:00Z", "  error: bad slice\n")
            ),
            // changed since the check
            format!(
                "reel: 1\nfile:\n  size: 999\n  mtime: '2026-12-01T00:00:00Z'\n{}",
                health("full", "2026-12-20T00:00:00Z", "")
            ),
            // never checked
            FILE.to_string(),
            // checked by an older reel
            format!("{FILE}{older}"),
            // checked by an older reel and changed since: the change is the news
            format!("reel: 1\nfile:\n  size: 999\n  mtime: '2026-12-01T00:00:00Z'\n{older}"),
            // found damaged by an older reel: the finding stands until the film is checked again
            format!("{FILE}{older}  error: bent\n"),
        ];
        let tally = tally_of(&sidecars, &intervals(None, None));
        assert_eq!(
            (
                tally.films,
                tally.healthy,
                tally.damaged,
                tally.changed,
                tally.outdated,
                tally.not_checked
            ),
            (8, 2, 2, 2, 1, 1)
        );
        assert_eq!((tally.without_chapters, tally.unsummed), (1, 1));
        // without intervals, a checked film is due only at the levels it never had
        assert_eq!(tally.due, [0, 0, 2]);
        assert_eq!((tally.full_films, tally.full_bytes), (7, 7000));
        let findings: Vec<_> = tally
            .findings
            .iter()
            .map(|finding| (finding.text.as_str(), finding.at.as_str(), finding.outdated))
            .collect();
        assert_eq!(
            findings,
            [
                ("bad slice", "2026-12-21T00:00:00Z", false),
                (
                    "bent · checked by an older reel",
                    "2026-12-20T00:00:00Z",
                    true
                ),
            ]
        );
    }

    #[test]
    fn every_film_is_in_the_row_its_state_names() {
        let folder = scratch("status_films");
        let put = |name: &str, health: &str| {
            let film = folder.join(name);
            fs::write(&film, "12345").unwrap();
            let facts = sidecar::video_facts(&film).unwrap();
            let text = format!(
                "reel: 1\nfile:\n  size: {}\n  mtime: '{}'\n{health}",
                facts.size, facts.mtime
            );
            fs::write(sidecar::path_for(&film), text).unwrap();
        };
        let at = "2026-12-20T00:00:00Z";
        put("a.mp4", &health("full", at, ""));
        put("b.mp4", &health("full", at, "  error: bent\n"));
        put("c.mp4", &health("full", at, ""));
        fs::write(folder.join("c.mp4"), "changed").unwrap();
        put("d.mp4", "");

        let extensions = cli::Extensions { wanted: None };
        let progress = Progress::default();
        let standing = standing(&folder, &extensions, &Config::default(), now(), &progress);
        let told = [&progress.read, &progress.total].map(|count| count.load(Ordering::Relaxed));
        assert_eq!(told, [4, 4]);

        let films: Vec<_> = standing
            .films
            .iter()
            .map(|film| (film.state, film.last.as_deref(), film.size))
            .collect();
        assert_eq!(
            films,
            [
                (HEALTHY, Some(at), 5),
                (DAMAGED, Some(at), 5),
                (CHANGED, None, 7),
                (NOT_CHECKED, None, 5),
            ]
        );
        for (mark, label) in [HEALTHY, DAMAGED, CHANGED, NOT_CHECKED] {
            assert!(
                standing.summary.rows.contains(&(mark, label.into(), 1)),
                "{label}"
            );
        }
    }

    #[test]
    fn a_newer_or_unreachable_sidecar_needs_a_person() {
        let mut tally = Tally::default();
        let looked = Looked::Empty {
            trouble: Trouble::Newer,
            why: sidecar::NEWER.into(),
        };
        tally.add(
            Path::new("/nowhere/a.mp4"),
            &looked,
            &intervals(None, None),
            now(),
        );
        assert_eq!(tally.unusable, 1);
        assert_eq!(tally.findings[0].mark, Mark::Waiting);
        assert_eq!(tally.findings[0].text, sidecar::NEWER);
    }

    #[test]
    fn a_level_is_due_again_once_its_interval_has_passed_since_the_last_check_at_it() {
        // checked full on the 1st; a bitrot comparison on the 20th is newer than health
        let compared = format!(
            "{FILE}{SUM}{}history:\n- at: '2026-12-20T00:00:00Z'\n  did: check\n  level: bitrot\n",
            health("full", "2026-12-01T00:00:00Z", "")
        );
        let tally = tally_of(
            std::slice::from_ref(&compared),
            &intervals(Some(7), Some(30)),
        );
        assert_eq!(tally.due, [0, 0, 0]);
        let tally = tally_of(&[compared], &intervals(Some(2), Some(14)));
        assert_eq!(tally.due, [1, 0, 1]);
    }

    #[test]
    fn the_full_check_takes_runs_at_the_pace_of_the_checks_timed_so_far() {
        let timed = format!(
            "{FILE}{SUM}{}",
            health("full", "2026-12-20T00:00:00Z", "  seconds: 60.0\n")
        );
        let mut tally = tally_of(
            &[timed, FILE.to_string(), FILE.to_string()],
            &intervals(None, None),
        );
        // 1000 bytes took a minute, so 2000 to go take two; at a budget of 90 s that is two runs
        let budget = |seconds| Setting {
            value: Some(Duration::from_secs(seconds)),
            source: config::Source::Config,
        };
        assert_eq!(tally.full_seconds(), Some(120.0));
        assert_eq!(
            full_line(&tally, &budget(90)),
            (
                "2 video files (2.0 kB) still need a full check · about 2 min 0 s, 2 runs at budget 1 min 30 s (config)".into(),
                Some(2)
            )
        );
        let none = Setting {
            value: None,
            source: config::Source::Default,
        };
        assert_eq!(
            full_line(&tally, &none).0,
            "2 video files (2.0 kB) still need a full check · about 2 min 0 s in one run without a budget"
        );
        tally.timed_seconds = 0.0;
        assert_eq!(
            full_line(&tally, &none),
            (
                "2 video files (2.0 kB) still need a full check · how long shows once reel has timed a full check".into(),
                None
            )
        );
    }

    #[test]
    fn old_originals_are_counted_with_their_bytes_and_the_marker_for_media_servers_is_not() {
        let folder = scratch("status_originals");
        fs::create_dir_all(folder.join("Film")).unwrap();
        fs::write(folder.join(".ignore"), "").unwrap();
        fs::write(folder.join("Film/a.mp4"), "12345").unwrap();
        fs::write(folder.join("Film/a.2.mp4"), "123").unwrap();
        let keep = Duration::from_secs(30 * 86_400);

        let originals = old_originals(&folder, keep);

        assert_eq!((originals.count, originals.bytes), (2, 8));
        let ctime = fs::metadata(folder.join("Film/a.mp4")).unwrap().ctime();
        let expires = originals.first_expires.unwrap();
        assert!((expires.timestamp() - ctime - keep.as_secs() as i64).abs() <= 1);
        assert_eq!(
            old_originals(&folder.join("none"), keep),
            Originals::default()
        );
    }

    #[test]
    fn the_line_of_old_originals_tells_space_and_when_the_first_expires() {
        let originals = |at: &str| Originals {
            count: 2,
            bytes: 2_710_000_000,
            first_expires: Some(at.parse().unwrap()),
        };
        let keep = Duration::from_secs(30 * 86_400);
        assert_eq!(
            originals_line(&originals("2027-01-15T12:00:00Z"), keep, now(), &Utc),
            "2 old originals in .reel/originals/ · 2.71 GB · the first expires 2027-01-15 (keep-originals 30d), then reel run deletes it"
        );
        assert_eq!(
            originals_line(&originals("2026-12-20T12:00:00Z"), keep, now(), &Utc),
            "2 old originals in .reel/originals/ · 2.71 GB · the first expired 2026-12-20 (keep-originals 30d), reel run deletes it"
        );
    }
}

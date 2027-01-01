//! `reel check`: give every film a sidecar, take every measurement it is missing, and clear up
//! after it. `health` is measured before `facts`, and a finding ends the
//! chain for that film.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use chrono::{Local, Utc};
use rayon::prelude::*;

use crate::cli::{Check, CheckLevel};
use crate::collection::{find_sidecars, folder_of, videos_at};
use crate::config::{Config, Intervals, Setting, Source};
use crate::due::{self, Budget, Need, Why};
use crate::output::{Exit, Level, Mark, Meter, Output, Summary, counted, quoted, span};
use crate::show::OUTDATED;
use crate::sidecar::{self, FACTS, FILE, Facts, HEALTH, Looked, Trouble};
use crate::verify::{self, Stop, Unchecked, Verdict};
use crate::yaml::Value;
use crate::{chapters, checksum, copies, mp4, probe, repair, show};

pub const TOOL: &str = concat!("reel ", env!("CARGO_PKG_VERSION"));

/// The level a health entry was checked at. `quick` and `deep` are what reel wrote before the
/// levels had their names, and still stand in sidecars.
pub fn checked_at(entry: &Value) -> Option<&str> {
    match entry.get("level") {
        Some(Value::Str(level)) => Some(match level.as_str() {
            "quick" => "structure",
            "deep" => "full",
            other => other,
        }),
        _ => None,
    }
}

/// The container, or the picture and sound tracks, a health entry names as not checked, as a
/// line tells them; `None` where it names none, as every entry of a reel before the field does.
pub fn unchecked(health: &Value) -> Option<String> {
    let Some(Value::Seq(tracks)) = health.get("unchecked") else {
        return None;
    };
    let tracks: Vec<String> = tracks
        .iter()
        .map(|track| {
            let field = |name: &str| match track.get(name) {
                Some(Value::Str(text)) => text.clone(),
                Some(Value::Int(number)) => number.to_string(),
                _ => "?".into(),
            };
            if track.get("container").is_some() {
                return format!("the container ({})", field("container"));
            }
            format!(
                "track {} ({}, {})",
                field("track"),
                field("kind"),
                field("codec")
            )
        })
        .collect();
    (!tracks.is_empty()).then(|| format!("reel cannot check {}", tracks.join(", ")))
}

/// Whether this film holds what a reel before `unchecked` said of a container it cannot read: a
/// finding that is none. One of ffmpeg stands, which read the film;
/// so does one about the bytes of the file, which starts with `[reel] `.
fn false_finding(video: &Path, health: &Value) -> bool {
    matches!(health.get("error"), Some(Value::Str(error)) if !error.starts_with("[reel] "))
        && health.get("unchecked").is_none()
        && matches!(health.get("tool"), Some(Value::Str(tool)) if tool.starts_with("reel "))
        && probe::unread(video).is_some()
}

/// The checksum `file` holds for the file lying there and when it was taken, where it holds one
/// this reel can compare.
pub fn recorded_checksum(data: &Value, facts: &Facts) -> Option<(String, String)> {
    let film = data
        .get(FILE)
        .filter(|film| sidecar::describes_file(film, facts))?;
    let sum = film.get("checksum")?;
    if sum.get("algorithm") != Some(&Value::Str(checksum::ALGORITHM.into())) {
        return None;
    }
    match (sum.get("value"), sum.get("at")) {
        (Some(Value::Str(value)), Some(Value::Str(at))) => Some((value.clone(), at.clone())),
        _ => None,
    }
}

pub fn checksum_entry(value: String) -> Value {
    Value::Map(vec![
        (
            Value::Str("algorithm".into()),
            Value::Str(checksum::ALGORITHM.into()),
        ),
        (Value::Str("value".into()), Value::Str(value)),
        (Value::Str("at".into()), Value::Str(sidecar::now())),
    ])
}

/// What a read of the whole film says when its content no longer matches the checksum.
fn rot(since: &str) -> String {
    format!("[reel] content changed since {since} although size and mtime did not – bitrot?")
}

/// The command that runs a check at this level.
fn command(level: CheckLevel, path: &str) -> String {
    match level {
        CheckLevel::Structure => format!("reel check {path}"),
        _ => format!("reel check --level {} {path}", level.name()),
    }
}

/// The run cannot go on. Carried up to where the tally stands, so the tally is still told.
#[derive(Debug, PartialEq)]
pub struct Stopped(pub String);

/// Every video that can be worked on, and the count of those that could not.
///
/// A sidecar of ours that cannot be used is set aside, since leaving it would keep the film out
/// of every run. With `create`, a film without a sidecar gets one here, so it is measured anew;
/// the commands that only read walk without it.
pub struct Films<'a> {
    pub root: &'a Path,
    pub create: bool,
    pub dry_run: bool,
    pub output: &'a Output,
    pub findings: usize,
    pub created: usize,
    /// Where the new findings lead.
    pub leads: Leads,
    /// When the run starts no more films: the end of its budget.
    pub until: Option<Instant>,
    /// Where the film at hand tells its step and how far it got.
    pub meter: Arc<Meter>,
    /// The time of the films read at once, shared out among them.
    pub shares: Arc<Shares>,
    /// The seconds charged to the last read of a film, where one was timed.
    pub charged: Option<f64>,
}

/// The time of films read at once, shared out among them: while `n` are read, each is charged
/// a `1/n` part of every second, for they share the cores. A read alone is charged in full, so
/// what all reads are charged adds up to the time they took together.
#[derive(Default)]
pub struct Shares(Mutex<Clock>);

#[derive(Default)]
struct Clock {
    at: Option<Instant>,
    reading: u32,
    /// What each read going on since the start has been charged.
    each: f64,
}

impl Shares {
    /// A read begins at `now`; gives the mark that `end` takes.
    pub fn begin(&self, now: Instant) -> f64 {
        self.tick(now, true)
    }

    /// A read begun at `mark` ends at `now`; gives the seconds charged to it.
    pub fn end(&self, now: Instant, mark: f64) -> f64 {
        self.tick(now, false) - mark
    }

    fn tick(&self, now: Instant, begins: bool) -> f64 {
        let mut clock = self.0.lock().expect("held");
        if let Some(at) = clock.at
            && clock.reading > 0
        {
            clock.each += now.saturating_duration_since(at).as_secs_f64() / clock.reading as f64;
        }
        clock.at = Some(now);
        if begins {
            clock.reading += 1;
        } else {
            clock.reading = clock.reading.saturating_sub(1);
        }
        clock.each
    }
}

/// Where a person goes on from the findings of a run: `reel review` once a repaired copy waits
/// for every film a recipe fits, `reel repair` while one of them has none yet, otherwise
/// `reel show` of the first.
#[derive(Default)]
pub struct Leads {
    /// Each film with a finding, and whether a recipe fits it.
    noted: Vec<(PathBuf, bool)>,
}

impl Leads {
    /// A film with a finding, and its `health` entry where it has one.
    pub fn note(&mut self, film: &Path, health: Option<&Value>) {
        let repairable = health.is_some_and(|entry| repair::recipes(entry).is_ok());
        self.noted.push((film.to_path_buf(), repairable));
    }

    /// Forgets the films a recipe fits that hold no finding any more, healed in the original
    /// since they were noted, and says how many.
    pub fn mended(&mut self) -> usize {
        let before = self.noted.len();
        self.noted.retain(|(film, repairable)| {
            !repairable
                || match sidecar::look_at(film) {
                    Looked::Found { data, .. } => copies::recorded_finding(&data).is_some(),
                    Looked::Empty { .. } => true,
                }
        });
        before - self.noted.len()
    }

    /// The next step for the findings, with `why` behind it; `None` without any. `path` is what
    /// `Extensions::before` gives for the folder they lie in.
    /// Whether a repaired copy waits is looked at now: the run may have written it after the
    /// finding was noted.
    pub fn next(&self, path: &str, why: &str) -> Option<String> {
        let (first, _) = self.noted.first()?;
        let repairable: Vec<&PathBuf> = self
            .noted
            .iter()
            .filter(|(_, repairable)| *repairable)
            .map(|(film, _)| film)
            .collect();
        let waits = |film: &&PathBuf| copies::copy_path(film, repair::FOLDER).is_file();
        let command = if repairable.iter().any(|film| !waits(film)) {
            format!("reel repair {path}")
        } else if !repairable.is_empty() {
            format!("reel review {path}")
        } else {
            format!("reel show {}", quoted(&first.display().to_string()))
        };
        Some(format!("{command}  ({why})"))
    }
}

impl Films<'_> {
    pub fn new<'a>(root: &'a Path, create: bool, dry_run: bool, output: &'a Output) -> Films<'a> {
        Films {
            root,
            create,
            dry_run,
            output,
            findings: 0,
            created: 0,
            leads: Leads::default(),
            until: None,
            meter: Arc::default(),
            shares: Arc::default(),
            charged: None,
        }
    }

    pub fn shown(&self, path: &Path) -> String {
        path.strip_prefix(self.root)
            .unwrap_or(path)
            .display()
            .to_string()
    }

    /// Moves a broken sidecar out of the way and says so in one line. Only `check` measures the
    /// film anew; for every other command the film waits for it, and counts as a finding.
    fn set_aside(&mut self, video: &Path, why: &str) -> Result<(), Stopped> {
        let target = sidecar::path_for(video);
        let shown = self.shown(&target);
        let broken = sidecar::broken_path(&target);
        let name = broken.file_name().unwrap_or_default().to_string_lossy();
        let said = match (self.create, self.dry_run) {
            (true, false) => format!("{shown}  {why}, set aside as {name}, measuring anew"),
            (true, true) => {
                format!("{shown}  {why}, would be set aside as {name} and measured anew")
            }
            (false, false) => {
                format!(
                    "{shown}  {why}, set aside as {name}; reel check measures the video file anew"
                )
            }
            (false, true) => format!("{shown}  {why}, would be set aside as {name}"),
        };
        let mark = if self.create {
            Mark::Changing
        } else {
            Mark::Broken
        };
        self.output.log(Level::Warning, mark, &said);
        if !self.dry_run {
            sidecar::set_aside(&target)
                .map_err(|error| Stopped(format!("{}: {error}", target.display())))?;
        }
        if !self.create {
            self.findings += 1;
            self.leads.note(video, None);
        }
        Ok(())
    }

    /// Writes this film its first sidecar, and says whether the run may go on with it.
    fn begin(&mut self, video: &Path, trouble: Trouble) -> Result<bool, Stopped> {
        let target = sidecar::path_for(video);
        self.created += 1;
        if self.dry_run {
            // Nothing was written, so there is nothing to measure: the film is named and left.
            if trouble != Trouble::Broken {
                let said = format!("{}  would be created", self.shown(&target));
                self.output.log(Level::Info, Mark::Changing, &said);
            }
            return Ok(false);
        }
        save(&target, &sidecar::initial_metadata())?;
        Ok(true)
    }

    /// The sidecar and facts of this film, or `None` once it has been named and counted.
    pub fn take(&mut self, video: &Path) -> Result<Option<(Value, Facts)>, Stopped> {
        let mut looked = sidecar::look_at(video);
        if let Looked::Empty {
            trouble: trouble @ (Trouble::Missing | Trouble::Broken),
            why,
        } = &looked
        {
            let trouble = *trouble;
            if trouble == Trouble::Broken {
                self.set_aside(video, why)?;
                if !self.create {
                    return Ok(None);
                }
            }
            if self.create {
                if !self.begin(video, trouble)? {
                    return Ok(None);
                }
                looked = sidecar::look_at(video);
            }
        }
        match looked {
            Looked::Found { data, facts } => {
                self.tell_unknown(video, &data);
                Ok(Some((data, facts)))
            }
            Looked::Empty { trouble, why } => {
                self.unusable(video, trouble, &why);
                Ok(None)
            }
        }
    }

    /// Names, with `-v`, the keys of this sidecar that this reel does not know and keeps.
    pub fn tell_unknown(&self, video: &Path, data: &Value) {
        let unknown = sidecar::unknown_keys(data);
        if !unknown.is_empty() {
            let shown = self.shown(&sidecar::path_for(video));
            let said = format!(
                "{shown}  kept, unknown to this reel: {}",
                unknown.join(", ")
            );
            self.output.log(Level::Debug, Mark::Skipped, &said);
        }
    }

    /// Names and counts a film, or a copy, whose sidecar could not be used.
    pub fn unusable(&mut self, video: &Path, trouble: Trouble, why: &str) {
        // Which of the two files the complaint is about: the sidecar, or the film.
        let named = if matches!(trouble, Trouble::Broken | Trouble::Newer) {
            sidecar::path_for(video)
        } else {
            video.to_path_buf()
        };
        let shown = self.shown(&named);
        let said = format!("{shown}  {why}");
        self.output.log(Level::Warning, Mark::Broken, &said);
        self.findings += 1;
        self.leads.note(video, None);
    }

    /// Whether this entry carries a finding, named and counted where it happened, with `took`
    /// behind it.
    fn failed(&mut self, entry: &Value, video: &Path, took: &str) -> bool {
        let Some(Value::Str(error)) = entry.get("error") else {
            return false;
        };
        let said = format!("{}  {error}{took}", self.shown(video));
        self.output.log(Level::Warning, Mark::Broken, &said);
        self.findings += 1;
        self.leads.note(video, Some(entry));
        true
    }
}

pub fn remove(target: &Path) -> Result<(), Stopped> {
    fs::remove_file(target).map_err(|error| Stopped(format!("{}: {error}", target.display())))
}

/// Writes the sidecar, or stops the run: a collection we cannot write to has nothing to record.
pub fn save(target: &Path, data: &Value) -> Result<(), Stopped> {
    sidecar::write(target, data).map_err(|error| Stopped(format!("{}: {error}", target.display())))
}

/// Puts this entry into the sidecar as it stands on disk right now, leaving the rest alone, so an
/// entry or field written while the film was measured is not lost.
fn update(target: &Path, facts: &Facts, key: &str, entry: Value) -> Result<(), Stopped> {
    amend(target, |data| sidecar::put(data, facts, key, entry))
}

/// Changes the sidecar as it stands on disk right now.
fn amend<T>(target: &Path, change: impl FnOnce(&mut Value) -> T) -> Result<T, Stopped> {
    let mut data = sidecar::contents(target)
        // Fine when the film was picked up; whatever it holds now, our copy is older than that.
        .map_err(|(_, why)| Stopped(format!("{}: {why}", target.display())))?;
    let changed = change(&mut data);
    save(target, &data)?;
    Ok(changed)
}

fn entry_start(version: i64) -> Vec<(Value, Value)> {
    let key = |name: &str| Value::Str(name.to_string());
    vec![
        (key("at"), Value::Str(sidecar::now())),
        (key("version"), Value::Int(version)),
        (key("tool"), Value::Str(TOOL.to_string())),
    ]
}

/// The health entry for a finding or for nothing at all, with the level it was checked at and
/// what was not.
pub fn decoded(
    finding: Option<verify::Finding>,
    unchecked: &[Unchecked],
    level: CheckLevel,
) -> Value {
    let mut pairs = entry_start(verify::VERSION);
    pairs.push((Value::Str("level".into()), Value::Str(level.name().into())));
    if !unchecked.is_empty() {
        let found = unchecked
            .iter()
            .map(|found| match found {
                Unchecked::Container(name) => Value::Map(vec![(
                    Value::Str("container".into()),
                    Value::Str((*name).into()),
                )]),
                Unchecked::Track {
                    stream,
                    kind,
                    codec,
                } => Value::Map(vec![
                    (Value::Str("track".into()), Value::Int(*stream as i64)),
                    (Value::Str("kind".into()), Value::Str(kind.name().into())),
                    (
                        Value::Str("codec".into()),
                        codec.map_or(Value::Null, |codec| Value::Str(codec.into())),
                    ),
                ]),
            })
            .collect();
        pairs.push((Value::Str("unchecked".into()), Value::Seq(found)));
    }
    if let Some(finding) = finding {
        let messages = finding
            .messages
            .into_iter()
            .map(|(count, text)| {
                Value::Map(vec![
                    (Value::Str("count".into()), Value::Int(count as i64)),
                    (Value::Str("text".into()), Value::Str(text)),
                ])
            })
            .collect();
        pairs.push((Value::Str("error".into()), Value::Str(finding.error)));
        pairs.push((Value::Str("messages".into()), Value::Seq(messages)));
    }
    Value::Map(pairs)
}

/// The facts entry: what the film tells, or why it could not. For a container reel cannot read
/// it tells nothing, and is there so that no later run asks again.
pub fn read_out(video: &Path) -> Value {
    let mut pairs = entry_start(mp4::VERSION);
    if probe::unread(video).is_some() {
        return Value::Map(pairs);
    }
    match probe::probe(video) {
        Ok(probe) => pairs.extend(probe.fields()),
        Err(mp4::Failed(why)) => pairs.push((Value::Str("error".into()), Value::Str(why))),
    }
    Value::Map(pairs)
}

/// Which measurements this film is still missing, in the order they are taken. After a finding
/// in `health` there is nothing more to measure on a film nobody is going to keep. A `full` run
/// takes a health entry of any other level, finding or not, for one still to be made; `again`
/// takes any for one, since the check is due again.
fn still_open(data: &Value, facts: &Facts, deep: bool, again: bool) -> Vec<&'static str> {
    let mut open = Vec::new();
    let shallow = deep
        && data
            .get(HEALTH)
            .is_some_and(|entry| checked_at(entry) != Some("full"));
    if again
        || shallow
        || sidecar::why_it_says_nothing(data, HEALTH, verify::VERSION, facts).is_some()
    {
        open.push(HEALTH);
    } else if data
        .get(HEALTH)
        .is_some_and(|entry| entry.get("error").is_some())
    {
        return open;
    }
    if !sidecar::is_current(data, facts, FACTS, mp4::VERSION) {
        open.push(FACTS);
    }
    open
}

#[derive(Default)]
pub struct Tally {
    pub films: usize,
    pub copies: usize,
    pub verified: usize,
    pub probed: usize,
    pub removed: usize,
    pub skipped: usize,
    pub known: usize,
    /// Films without a finding that have a track reel cannot check, told on every run; counted
    /// neither as unchanged nor as checked, except by a `bitrot` check, which reads all of them.
    pub partly: usize,
    /// Films the level asked for reads nothing of, though they changed or were never checked.
    pub waiting: usize,
    /// Films such a level reads nothing of, though an older reel checked them.
    pub outdated: usize,
    /// Films that had no checksum and were given one.
    pub summed: usize,
    /// Films still due when the budget ended the run.
    pub left: usize,
    /// Where the known findings lead.
    pub leads: Leads,
}

impl Tally {
    /// Takes in what measuring one film counted.
    fn add(&mut self, other: Tally) {
        self.verified += other.verified;
        self.probed += other.probed;
        self.removed += other.removed;
        self.skipped += other.skipped;
        self.known += other.known;
        self.partly += other.partly;
        self.waiting += other.waiting;
        self.outdated += other.outdated;
        self.summed += other.summed;
        self.leads.noted.extend(other.leads.noted);
    }
}

pub fn run(check: &Check, config: &Config, output: &Output) -> Exit {
    let args = &check.walk;
    let level = config.level(check.level).value;
    let budget = config.budget.or_option(check.budget.map(Some));
    let wanted = config.wanted(&args.extensions);
    let mut films = Films::new(folder_of(&args.path), true, args.dry_run, output);
    let mut tally = Tally::default();
    let plan = Plan {
        level,
        jobs: config.jobs.or_option(check.jobs).value,
        intervals: &config.intervals,
        budget: &budget,
    };
    let stopped = walk(&args.path, &wanted, &plan, &mut films, &mut tally).err();

    let path = args.extensions.before(&args.path);
    let depth = level.name();
    let dry_run = args.dry_run;
    let label = |done: &str, todo: &str| if dry_run { todo } else { done }.to_string();
    let measured = if dry_run {
        Mark::Changing
    } else {
        Mark::Healthy
    };
    let next = if dry_run && films.created + tally.verified + tally.probed + tally.removed > 0 {
        Some(format!("{}  (to write it)", command(level, &path)))
    } else if films.findings > 0 {
        let findings = counted(films.findings, "new finding", "new findings");
        films.leads.next(&path, &findings)
    } else if tally.left > 0 {
        let left = counted(tally.left, "video file", "video files");
        Some(format!("{}  ({left} still due)", command(level, &path)))
    } else if tally.known > 0 {
        let findings = counted(tally.known, "known finding", "known findings");
        tally.leads.next(&path, &findings)
    } else if tally.waiting + tally.outdated > 0 {
        let waiting = counted(tally.waiting + tally.outdated, "video file", "video files");
        // A shallower check would take the place of a full one.
        let level = if tally.outdated > 0 {
            CheckLevel::Full
        } else {
            CheckLevel::Structure
        };
        Some(format!("{}  ({waiting} to check)", command(level, &path)))
    } else {
        None
    };
    let mut checked = counted(tally.films, "video file", "video files");
    if tally.copies > 0 {
        checked += &format!(
            " and {}",
            counted(tally.copies, "waiting copy", "waiting copies")
        );
    }
    let summary = Summary {
        headline: format!("{} {checked} ({depth})", label("Checked", "Would check"),),
        rows: vec![
            (Mark::Broken, "new findings".into(), films.findings),
            (
                Mark::Changing,
                label("sidecars created", "sidecars to create"),
                films.created,
            ),
            (
                Mark::Changing,
                label(
                    "sidecars removed (video file gone)",
                    "sidecars to remove (video file gone)",
                ),
                tally.removed,
            ),
            (
                measured,
                label("checked", "to check").to_string() + &format!(" ({depth})"),
                tally.verified,
            ),
            (measured, label("facts read", "facts to read"), tally.probed),
            (
                Mark::Waiting,
                "changed or new, not checked".into(),
                tally.waiting,
            ),
            (Mark::Waiting, OUTDATED.into(), tally.outdated),
            (Mark::Unchecked, "not fully checked".into(), tally.partly),
            (
                measured,
                label("checksums taken", "checksums to take"),
                tally.summed,
            ),
            (
                Mark::Skipped,
                "still due – the next run goes on".into(),
                tally.left,
            ),
            (
                Mark::Skipped,
                "unchanged".into(),
                tally.skipped - tally.known,
            ),
            // Old news goes last: it was told when it was found.
            (Mark::Broken, "known findings".into(), tally.known),
        ],
        next,
    };
    done(
        output,
        &summary,
        stopped,
        Exit::news(films.findings, dry_run),
    )
}

/// What a run is to check: up to which level, how often each level is due, and for how long.
pub struct Plan<'a> {
    pub level: CheckLevel,
    /// How many films are read at once from one disk.
    pub jobs: usize,
    pub intervals: &'a Intervals,
    pub budget: &'a Setting<Option<Duration>>,
}

/// What a run found due before it reads a film: the films to work through in their order, those
/// told from their sidecar alone, and the pace of the checks timed so far.
pub struct Due {
    passed: Vec<(PathBuf, Value)>,
    /// Each with the level it is checked at: a waiting copy goes no deeper than `structure`.
    quick: Vec<(PathBuf, CheckLevel)>,
    work: Vec<(PathBuf, Need, u64, CheckLevel)>,
    budget: Budget,
}

impl Due {
    /// The films a read of the film is due for.
    pub fn films(&self) -> usize {
        self.work.len()
    }

    /// Their bytes, and how long the reads take at the pace timed so far, where every one of
    /// them can be told.
    pub fn estimate(&self) -> (u64, Option<Duration>) {
        let bytes = self.work.iter().map(|(_, _, size, _)| size).sum();
        let mut total = Some(Duration::ZERO);
        for (_, need, size, level) in &self.work {
            let costs = costs(need, *level).2;
            let takes = match costs {
                CheckLevel::Changed => Some(Duration::ZERO),
                _ => self.budget.pace.estimate(costs, *size),
            };
            total = total.zip(takes).map(|(total, takes)| total + takes);
        }
        (bytes, total)
    }
}

/// The level a film is read at, whether that is a check due again, and the level its time is
/// told by: facts alone are read in a moment, whatever the level.
fn costs(need: &Need, level: CheckLevel) -> (CheckLevel, bool, CheckLevel) {
    let (read, again) = match need {
        Need::Again(due, _) => (*due, *due >= CheckLevel::Structure),
        _ => (level, false),
    };
    let costs = if *need == Need::Measure(Why::Facts) {
        CheckLevel::Changed
    } else {
        read
    };
    (read, again, costs)
}

fn walk(
    path: &Path,
    wanted: &HashSet<String>,
    plan: &Plan,
    films: &mut Films,
    tally: &mut Tally,
) -> Result<(), Stopped> {
    let due = look(path, wanted, plan, tally);
    // A dry run reads nothing, so no time passes and no budget ends it.
    let limit = plan.budget.value.filter(|_| !films.dry_run);
    if let Some(limit) = limit {
        let said = format!(
            "budget {} ({}) · {} due",
            span(limit),
            plan.budget.source.name(),
            counted(due.films(), "video file", "video files")
        );
        films.output.log(Level::Info, Mark::Skipped, &said);
    }
    films.until = limit.map(|limit| Instant::now() + limit);
    work(path, wanted, due, plan, films, tally)
}

/// Reads every sidecar below `path`, or of the one film it names, and sorts out what is due.
pub fn look(path: &Path, wanted: &HashSet<String>, plan: &Plan, tally: &mut Tally) -> Due {
    let level = plan.level;
    let videos = videos_at(path, wanted);
    tally.films = videos.len();
    // The walk passes the waiting copies by; `review` offers only a measured one. A copy is no
    // film of the collection: it is measured once at `structure`, as `run` measures the copies
    // it writes, and not again while it stays as it is.
    let never = Setting {
        value: None,
        source: Source::Default,
    };
    let once = Intervals {
        bitrot: never.clone(),
        structure: never.clone(),
        full: never,
    };
    let copy_level = if level > CheckLevel::Structure {
        CheckLevel::Structure
    } else {
        level
    };
    let mut paths = Vec::new();
    for video in videos {
        let copies =
            [chapters::FOLDER, repair::FOLDER].map(|folder| copies::copy_path(&video, folder));
        paths.push((video, level, plan.intervals));
        for copy in copies.into_iter().filter(|copy| copy.is_file()) {
            tally.copies += 1;
            paths.push((copy, copy_level, &once));
        }
    }
    let now = Utc::now();
    // Over an unchanged collection reading the sidecars is all there is: one per core.
    let looked: Vec<_> = paths
        .into_par_iter()
        .filter(|_| !copies::interrupted())
        .map(|(path, level, intervals)| {
            let looked = sidecar::look_at(&path);
            let mut need = due::need(&looked, level, intervals, now);
            if need == Need::Finding
                && level >= CheckLevel::Structure
                && let Looked::Found { data, .. } = &looked
                && let Some(health) = data.get(HEALTH)
                && false_finding(&path, health)
            {
                // No shallower than the entry, which would outlive the check otherwise.
                let level = due::level_of(health)
                    .filter(|found| *found > level)
                    .unwrap_or(level);
                need = Need::Again(level, None);
            }
            let size = match &looked {
                Looked::Found { facts, .. } => facts.size,
                Looked::Empty { .. } => fs::metadata(&path).map_or(0, |meta| meta.len()),
            };
            (path, level, looked, need, size)
        })
        .collect();

    let mut due = Due {
        passed: Vec::new(),
        quick: Vec::new(),
        work: Vec::new(),
        budget: Budget::new(None, Instant::now()),
    };
    for (path, level, looked, need, size) in looked {
        if let Looked::Found { data, .. } = looked {
            if let Some(health) = data.get(HEALTH)
                && matches!(need, Need::Nothing | Need::Finding | Need::Again(..))
            {
                due.budget.pace.add_entry(health, size);
            }
            if matches!(need, Need::Nothing | Need::Finding) {
                due.passed.push((path, data));
                continue;
            }
        }
        if matches!(need, Need::Measure(_)) && level < CheckLevel::Structure {
            // Reads no film: told at once, outside the budget.
            due.quick.push((path, level));
        } else {
            due.work.push((path, need, size, level));
        }
    }
    due.work.sort_by(|a, b| a.1.order().cmp(&b.1.order()));
    due
}

/// Works through what `look` found due, in its order, starting no film the budget ending at
/// `films.until` has no room for and none once Ctrl-C or SIGTERM came, then takes away the
/// sidecars of films that are gone.
pub fn work(
    path: &Path,
    wanted: &HashSet<String>,
    due: Due,
    plan: &Plan,
    films: &mut Films,
    tally: &mut Tally,
) -> Result<(), Stopped> {
    let dry_run = films.dry_run;
    let output = films.output;
    for (path, data) in &due.passed {
        films.tell_unknown(path, data);
        pass(path, data, films, tally);
    }
    for (path, level) in &due.quick {
        if copies::interrupted() {
            return Err(Stopped("interrupted — stopping here".into()));
        }
        measure(path, *level, false, &|| false, films, tally)?;
    }
    let mut budget = due.budget;
    budget.deadline = films.until;
    let until = films
        .until
        .map(|deadline| Local::now() + deadline.saturating_duration_since(Instant::now()));
    let bytes = due.work.iter().map(|item| item.2).sum();
    output.progress(due.work.len(), bytes, until);
    let total = due.work.len();
    let left = total - read_films(due.work, budget, plan.jobs, films, tally)?;
    if left > 0 && copies::interrupted() {
        tally.left = left;
        return Err(Stopped("interrupted — stopping here".into()));
    }
    if left > 0 {
        let said = format!(
            "budget {} ({}) reached · {} still due – the next run goes on",
            span(plan.budget.value.unwrap_or_default()),
            plan.budget.source.name(),
            counted(left, "video file", "video files")
        );
        output.log(Level::Info, Mark::Skipped, &said);
        tally.left = left;
    }

    for target in find_sidecars(path, wanted) {
        // What was measured describes a file that is not there, and would answer for the next
        // film to turn up under that name.
        if !sidecar::film_is_gone(&target) {
            continue;
        }
        let shown = films.shown(&target);
        let removing = if dry_run {
            "would be removed"
        } else {
            "removed"
        };
        let said = format!("{shown}  the video file is gone, sidecar {removing}");
        output.log(Level::Info, Mark::Changing, &said);
        tally.removed += 1;
        if !dry_run {
            remove(&target)?;
        }
    }
    Ok(())
}

/// A film to read, with what it needs, its size and the level it is read at.
type Item = (PathBuf, Need, u64, CheckLevel);

/// What came of a film read beside others, for the run to take in its order.
struct Read {
    shown: String,
    lines: Vec<String>,
    findings: usize,
    created: usize,
    leads: Leads,
    tally: Tally,
    done: Result<bool, Stopped>,
}

/// What a film read beside others tells the run: that it began, with its size, its first step
/// and where it tells how far it got; and what came of it.
enum News {
    Begun(String, u64, String, Arc<Meter>),
    Read(usize, Read),
}

/// Reads `work` in its order, up to `jobs` films at once from each disk, as long as `budget`
/// lets films start and no signal came, and says how many got through. Each film's lines are
/// written together: on a terminal as soon as it is done, so a short film is not kept waiting
/// behind a long one; in a log once those before it are, so the log reads as if one film
/// followed the other.
fn read_films(
    work: Vec<Item>,
    budget: Budget,
    jobs: usize,
    films: &mut Films,
    tally: &mut Tally,
) -> Result<usize, Stopped> {
    // A disk reads one film after the other fastest, but waits between small ones; films on
    // other disks are read at the same time anyway.
    let mut disks: Vec<(u64, VecDeque<(usize, Item)>)> = Vec::new();
    for (index, item) in work.into_iter().enumerate() {
        let disk = fs::metadata(&item.0).map_or(0, |meta| meta.dev());
        match disks.iter_mut().find(|(known, _)| *known == disk) {
            Some((_, queue)) => queue.push_back((index, item)),
            None => disks.push((disk, VecDeque::from([(index, item)]))),
        }
    }
    let queues: Vec<_> = disks
        .into_iter()
        .map(|(_, queue)| (queue.len(), Mutex::new(queue)))
        .collect();
    let budget = Mutex::new(budget);
    let shares = &Arc::new(Shares::default());
    let in_flight = &InFlight::new(room_for_films());
    let ended = AtomicBool::new(false);
    let (root, create, dry_run, until) = (films.root, films.create, films.dry_run, films.until);
    let output = films.output;
    let (tell, news) = mpsc::channel();
    let in_order = !output.watched();
    // The display tells a film's start already; a log gets it among the film's lines.
    let start_line = !output.draws();
    let mut kept = BTreeMap::new();
    let mut next = 0;
    let mut through = 0;
    let mut stopped = None;
    let mut take = |read: Read, films: &mut Films, tally: &mut Tally| {
        output.replay(read.lines);
        films.findings += read.findings;
        films.created += read.created;
        films.leads.noted.extend(read.leads.noted);
        tally.add(read.tally);
        match read.done {
            Ok(true) => through += 1,
            Ok(false) => {}
            Err(why) => {
                stopped.get_or_insert(why);
            }
        }
    };
    thread::scope(|scope| {
        for (count, queue) in &queues {
            for _ in 0..jobs.min(*count) {
                let (tell, mine) = (tell.clone(), output.keeping());
                let (budget, ended) = (&budget, &ended);
                scope.spawn(move || {
                    while !ended.load(Ordering::SeqCst) && !copies::interrupted() {
                        let Some((index, (path, need, size, level))) =
                            queue.lock().expect("held").pop_front()
                        else {
                            break;
                        };
                        let (read, again, costs) = costs(&need, level);
                        in_flight.take(size);
                        if ended.load(Ordering::SeqCst) || copies::interrupted() {
                            in_flight.give(size);
                            break;
                        }
                        let deadline = {
                            let mut budget = budget.lock().expect("held");
                            // The first film is never cut off by the budget, so one that takes
                            // longer than the whole budget still gets through once.
                            let deadline = budget.deadline.filter(|_| budget.started);
                            let Some(reserved) = budget.start(costs, size, Instant::now()) else {
                                ended.store(true, Ordering::SeqCst);
                                in_flight.give(size);
                                break;
                            };
                            (deadline, reserved)
                        };
                        let (deadline, reserved) = deadline;
                        let mut films = Films::new(root, create, dry_run, &mine);
                        films.until = until;
                        films.shares = Arc::clone(shares);
                        let shown = films.shown(&path);
                        let step = if costs == CheckLevel::Changed {
                            "facts".to_string()
                        } else {
                            format!("{} check", read.name())
                        };
                        if start_line {
                            let said = format!("{shown}  started · {} · {step}", show::size(size));
                            mine.log(Level::Info, Mark::Changing, &said);
                        }
                        films.meter.step(&step);
                        let meter = Arc::clone(&films.meter);
                        let _ = tell.send(News::Begun(shown.clone(), size, step, meter));
                        let stop = move || {
                            copies::interrupted()
                                || deadline.is_some_and(|end| Instant::now() >= end)
                        };
                        let mut tally = Tally::default();
                        let began = Instant::now();
                        let done = measure(&path, read, again, &stop, &mut films, &mut tally);
                        in_flight.give(size);
                        // Its share of the time where it was read beside others.
                        let seconds = films.charged.unwrap_or(began.elapsed().as_secs_f64());
                        let mut budget = budget.lock().expect("held");
                        budget.end(
                            costs,
                            size,
                            reserved,
                            if done == Ok(true) { seconds } else { 0.0 },
                        );
                        drop(budget);
                        if done != Ok(true) {
                            ended.store(true, Ordering::SeqCst);
                        }
                        let read = Read {
                            shown,
                            lines: mine.take_kept(),
                            findings: films.findings,
                            created: films.created,
                            leads: films.leads,
                            tally,
                            done,
                        };
                        let _ = tell.send(News::Read(index, read));
                    }
                });
            }
        }
        drop(tell);
        for told in news {
            match told {
                News::Begun(shown, size, step, meter) => output.begun(&shown, size, &step, meter),
                News::Read(index, read) => {
                    output.ended(&read.shown);
                    kept.insert(if in_order { index } else { next }, read);
                }
            }
            while let Some(read) = kept.remove(&next) {
                take(read, films, tally);
                next += 1;
            }
        }
    });
    // Behind a film that never started, the rest is written once all are done.
    for (_, read) in std::mem::take(&mut kept) {
        take(read, films, tally);
    }
    drop(take);
    match stopped {
        Some(why) => Err(why),
        None => Ok(through),
    }
}

/// The bytes of the films being read, kept within the memory they may take together: a film's
/// pages are touched three times – by the checksum, the codec's look over all its samples and
/// the check – and come from the disk once only while they stay cached. Films that do not fit
/// together were measured to be read two or three times over, on a share across the network.
struct InFlight {
    room: u64,
    bytes: Mutex<u64>,
    done: Condvar,
}

impl InFlight {
    fn new(room: u64) -> InFlight {
        InFlight {
            room,
            bytes: Mutex::new(0),
            done: Condvar::new(),
        }
    }

    /// Waits until a film of `size` fits beside those being read, and counts it in.
    fn take(&self, size: u64) {
        let bytes = self.bytes.lock().expect("held");
        let mut bytes = self
            .done
            .wait_while(bytes, |bytes| !fits(*bytes, size, self.room))
            .expect("held");
        *bytes += size;
    }

    fn give(&self, size: u64) {
        *self.bytes.lock().expect("held") -= size;
        self.done.notify_all();
    }
}

/// Whether a film of `size` may begin beside films of `in_flight` bytes within `room`. One
/// alone always may, however big.
fn fits(in_flight: u64, size: u64, room: u64) -> bool {
    in_flight == 0 || in_flight.saturating_add(size) <= room
}

/// Half of the memory reel can have, room for the films read at once with some to spare for
/// everything else: what the system has available, or less where a cgroup – a container, a
/// systemd unit – limits it.
fn room_for_films() -> u64 {
    let system = fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|text| available(&text));
    [system, cgroup_left()]
        .into_iter()
        .flatten()
        .min()
        .map_or(u64::MAX, |bytes| bytes / 2)
}

/// The least memory any cgroup on the way up from reel's own still leaves it (cgroup v2).
fn cgroup_left() -> Option<u64> {
    let own = fs::read_to_string("/proc/self/cgroup").ok()?;
    let path = own.lines().find_map(|line| line.strip_prefix("0::"))?;
    let root = Path::new("/sys/fs/cgroup");
    let mut group = root.join(path.trim_start_matches('/'));
    let mut least: Option<u64> = None;
    while group.starts_with(root) && group != root {
        let read = |name: &str| fs::read_to_string(group.join(name)).unwrap_or_default();
        if let Some(left) = left(&read("memory.max"), &read("memory.current")) {
            least = Some(least.map_or(left, |least| least.min(left)));
        }
        group.pop();
    }
    least
}

/// What a cgroup's `memory.max` leaves beside its `memory.current`; `None` without a limit.
fn left(max: &str, current: &str) -> Option<u64> {
    let max: u64 = max.trim().parse().ok()?;
    let current: u64 = current.trim().parse().unwrap_or(0);
    Some(max.saturating_sub(current))
}

/// `MemAvailable` in bytes, from the text of `/proc/meminfo`.
fn available(meminfo: &str) -> Option<u64> {
    let line = meminfo
        .lines()
        .find_map(|line| line.strip_prefix("MemAvailable:"))?;
    let kilobytes: u64 = line.trim().strip_suffix("kB")?.trim().parse().ok()?;
    Some(kilobytes * 1024)
}

/// Counts a film with nothing due, which costs the run nothing more.
fn pass(video: &Path, data: &Value, films: &mut Films, tally: &mut Tally) {
    let health = data.get(HEALTH);
    let finding = health.is_some_and(|entry| entry.get("error").is_some());
    if !finding && let Some(tracks) = health.and_then(unchecked) {
        tally.partly += 1;
        let said = format!("{}  not fully checked · {tracks}", films.shown(video));
        films.output.log(Level::Debug, Mark::Unchecked, &said);
        return;
    }
    tally.skipped += 1;
    if finding {
        tally.known += 1;
        tally.leads.note(video, health);
    }
    let standing = if finding {
        "has a finding"
    } else {
        "unchanged"
    };
    let said = format!("{}  {standing}", films.shown(video));
    films.output.log(Level::Debug, Mark::Skipped, &said);
}

/// Takes the measurements this film, or this copy, is still missing, and says whether it got
/// through: a read given up on `stop` leaves the sidecar as it was, for the next run to start
/// over.
pub fn measure(
    video: &Path,
    level: CheckLevel,
    again: bool,
    stop: &Stop,
    films: &mut Films,
    tally: &mut Tally,
) -> Result<bool, Stopped> {
    let dry_run = films.dry_run;
    let output = films.output;
    let shown = films.shown(video);
    let created = films.created;
    let Some((data, facts)) = films.take(video)? else {
        return Ok(true);
    };
    let created = films.created > created;
    let target = sidecar::path_for(video);
    let deep = level == CheckLevel::Full;
    let mut open = still_open(&data, &facts, deep, again);
    if level < CheckLevel::Structure {
        if open.contains(&HEALTH) {
            let why = sidecar::why_it_says_nothing(&data, HEALTH, verify::VERSION, &facts);
            let outdated = why.as_deref().is_some_and(sidecar::is_older_check);
            let why = match why {
                _ if outdated => OUTDATED,
                Some(why) if why.ends_with("describes a different file") => {
                    "changed since its last check"
                }
                _ => "not checked yet",
            };
            output.log(Level::Info, Mark::Waiting, &format!("{shown}  {why}"));
            if outdated {
                tally.outdated += 1;
            } else {
                tally.waiting += 1;
            }
            return Ok(true);
        }
        // Facts are not what these levels look at.
        open.clear();
    }
    if open.is_empty() {
        let finding = data
            .get(HEALTH)
            .is_some_and(|entry| entry.get("error").is_some());
        if !finding && level == CheckLevel::Bitrot {
            return compare(video, &data, &facts, stop, films, tally);
        }
        pass(video, &data, films, tally);
        return Ok(true);
    }

    let mut done = Vec::new();
    let mut took = String::new();
    // Told from the entry that stands in the end; what a dry run would find it cannot know.
    let mut partly = data
        .get(HEALTH)
        .filter(|_| !open.contains(&HEALTH))
        .and_then(unchecked);
    if open.contains(&HEALTH) {
        if !dry_run {
            let meter = &films.meter;
            meter.step(&format!("{} check", level.name()));
            // Both read the same pages: the checksum costs no second trip to the disk. It runs
            // ahead of the check, so only the check tells how far the film got.
            let began = Instant::now();
            let mark = films.shares.begin(began);
            let (looked, sum) = rayon::join(
                || verify::check_until(video, deep, stop, &meter.read),
                || checksum::until(video, stop, &AtomicU64::new(0)),
            );
            let charged = films.shares.end(Instant::now(), mark);
            // The check may be through before the checksum is given up, which is no damage.
            let cut_short =
                matches!(&sum, Err(error) if error.kind() == std::io::ErrorKind::Interrupted);
            let Some((verdict, skipped)) = looked.filter(|_| !cut_short) else {
                return Ok(given_up(&shown, output));
            };
            took = pace(began.elapsed(), facts.size);
            films.charged = Some(charged);
            // To the tenth: `reel status` estimates the checks still due from it. The share of
            // the time, not the time: films read at once would each count the same minutes.
            let seconds = (charged * 10.0).round() / 10.0;
            let finding = match verdict {
                Verdict::Found(finding) => Some(finding),
                Verdict::Clean => None,
            };
            let (entry, standing) = amend(&target, |data| {
                let before = recorded_checksum(data, &facts);
                // A checksum that still matches keeps the time it was taken: what it vouches for
                // starts there.
                let fresh = before.is_none();
                let mut entry = checked(finding, &skipped, &sum, before, level);
                if let Value::Map(pairs) = &mut entry {
                    // Beside the level it belongs to, before the findings.
                    let after = pairs
                        .iter()
                        .position(|(key, _)| matches!(key, Value::Str(name) if name == "level"));
                    let at = after.map_or(pairs.len(), |index| index + 1);
                    pairs.insert(at, (Value::Str("seconds".into()), Value::Float(seconds)));
                }
                // A shallower check due again, finding nothing, leaves the deeper entry standing
                // and only its line in `history`.
                let deeper = data.get(HEALTH).and_then(due::level_of) > Some(level)
                    && sidecar::why_it_says_nothing(data, HEALTH, verify::VERSION, &facts)
                        .is_none();
                if deeper && entry.get("error").is_none() {
                    sidecar::remember(data, &entry, "check");
                } else {
                    sidecar::put(data, &facts, HEALTH, entry.clone());
                }
                // `put` has left a `file` describing the file lying there.
                if let (Ok(value), None, true, Some(mut film)) =
                    (sum, entry.get("error"), fresh, data.get(FILE).cloned())
                {
                    film.set("checksum", checksum_entry(value));
                    data.set(FILE, film);
                }
                (entry, data.get(HEALTH).and_then(unchecked))
            })?;
            partly = standing;
            if films.failed(&entry, video, &took) {
                return Ok(true);
            }
        }
        tally.verified += usize::from(partly.is_none());
        done.push(format!("{} check", level.name()));
    }

    if open.contains(&FACTS) {
        if !dry_run {
            films.meter.step("facts");
            let entry = read_out(video);
            update(&target, &facts, FACTS, entry.clone())?;
            if films.failed(&entry, video, "") {
                return Ok(true);
            }
        }
        // A dry run reads nothing of a film, so it cannot know.
        let unread = !dry_run && probe::unread(video).is_some();
        tally.probed += usize::from(!unread);
        done.push(if unread { "no facts" } else { "facts" }.to_string());
    }
    if created {
        done.push("new sidecar".to_string());
    }
    let done = done.join(", ");
    tally.partly += usize::from(partly.is_some());
    if dry_run {
        output.log(
            Level::Info,
            Mark::Changing,
            &format!("{shown}  would do: {done}"),
        );
    } else if let Some(tracks) = partly {
        output.log(
            Level::Info,
            Mark::Unchecked,
            &format!("{shown}  not fully checked ({done}) · {tracks}{took}"),
        );
    } else {
        output.log(
            Level::Info,
            Mark::Healthy,
            &format!("{shown}  healthy ({done}){took}"),
        );
    }
    Ok(true)
}

/// How long a read of `bytes` took and how fast it went, as it follows a film's line:
/// ` · 9 min 36 s · 5.7 MB/s`.
fn pace(took: Duration, bytes: u64) -> String {
    let rate = bytes as f64 / 1e6 / took.as_secs_f64().max(0.001);
    format!(" · {} · {rate:.1} MB/s", span(took))
}

/// Says that the read of this film was given up, and why; always `false`, for not got through.
fn given_up(shown: &str, output: &Output) -> bool {
    let why = if copies::interrupted() {
        "interrupted"
    } else {
        "budget reached"
    };
    let said = format!("{shown}  {why} – checked again by the next run");
    output.log(Level::Info, Mark::Skipped, &said);
    false
}

/// The health entry of a read of the whole film: what the check found, behind a content that no
/// longer matches the checksum taken before, or a file that could not be read through.
fn checked(
    finding: Option<verify::Finding>,
    unchecked: &[Unchecked],
    sum: &std::io::Result<String>,
    before: Option<(String, String)>,
    level: CheckLevel,
) -> Value {
    let first = match (sum, before) {
        (Ok(now), Some((was, at))) if *now != was => Some(rot(&at)),
        (Err(error), _) => Some(format!("[reel] {error}")),
        _ => None,
    };
    let Some(first) = first else {
        return decoded(finding, unchecked, level);
    };
    let mut finding = finding.unwrap_or(verify::Finding {
        error: String::new(),
        messages: Vec::new(),
    });
    finding.messages.insert(0, (1, first.clone()));
    finding.error = first;
    decoded(Some(finding), unchecked, level)
}

/// Reads the whole film and compares it with its checksum, the one thing `bitrot` does. A film
/// without one gets it from the same read and is guarded from then on,
/// without waiting for a full check of minutes.
fn compare(
    video: &Path,
    data: &Value,
    facts: &Facts,
    stop: &Stop,
    films: &mut Films,
    tally: &mut Tally,
) -> Result<bool, Stopped> {
    let output = films.output;
    let shown = films.shown(video);
    let recorded = recorded_checksum(data, facts);
    // The comparison covers every track, but the film is no healthier for it.
    let partly = data.get(HEALTH).and_then(unchecked).is_some();
    if films.dry_run {
        tally.partly += usize::from(partly);
        let doing = if recorded.is_some() {
            tally.verified += 1;
            "bitrot check"
        } else {
            tally.summed += 1;
            "take the checksum"
        };
        output.log(
            Level::Info,
            Mark::Changing,
            &format!("{shown}  would do: {doing}"),
        );
        return Ok(true);
    }
    films.meter.step(if recorded.is_some() {
        "bitrot check"
    } else {
        "checksum"
    });
    let sum = checksum::until(video, stop, &films.meter.read);
    if stop() {
        return Ok(given_up(&shown, output));
    }
    // A film written to while it was read has changed, not rotted.
    if sidecar::video_facts(video).ok().as_ref() != Some(facts) {
        tally.waiting += 1;
        let said = format!("{shown}  changed since its last check");
        output.log(Level::Info, Mark::Waiting, &said);
        return Ok(true);
    }
    let target = sidecar::path_for(video);
    let Some((value, at)) = recorded else {
        if let Ok(value) = sum {
            amend(&target, |data| {
                if let Some(mut film) = data.get(FILE).cloned() {
                    film.set("checksum", checksum_entry(value));
                    data.set(FILE, film);
                }
            })?;
            tally.summed += 1;
            tally.partly += usize::from(partly);
            let said = format!("{shown}  checksum taken, guarded against bitrot from now on");
            output.log(Level::Info, Mark::Healthy, &said);
            return Ok(true);
        }
        let entry = checked(None, &[], &sum, None, CheckLevel::Bitrot);
        update(&target, facts, HEALTH, entry.clone())?;
        films.failed(&entry, video, "");
        return Ok(true);
    };
    tally.verified += 1;
    if sum.as_ref().is_ok_and(|now| *now == value) {
        amend(&target, |data| {
            let line = Value::Map(vec![
                (Value::Str("at".into()), Value::Str(sidecar::now())),
                (Value::Str("level".into()), Value::Str("bitrot".into())),
            ]);
            sidecar::remember(data, &line, "check");
        })?;
        tally.partly += usize::from(partly);
        let standing = if partly { "unchanged" } else { "healthy" };
        output.log(
            Level::Info,
            Mark::Healthy,
            &format!("{shown}  {standing} (bitrot check)"),
        );
        return Ok(true);
    }
    let entry = checked(None, &[], &sum, Some((value, at)), CheckLevel::Bitrot);
    update(&target, facts, HEALTH, entry.clone())?;
    films.failed(&entry, video, "");
    Ok(true)
}

/// The closing summary, after the reason the run stopped early where there is one: how far a
/// run got is worth telling even when it does not reach the end. A run stopped early failed,
/// whatever `news` it has.
pub fn done(output: &Output, summary: &Summary, stopped: Option<Stopped>, news: Exit) -> Exit {
    if let Some(Stopped(reason)) = &stopped {
        output.log(Level::Error, Mark::Broken, reason);
    }
    output.summary(summary, stopped.is_some());
    if stopped.is_some() {
        Exit::Failed
    } else {
        news
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collection::tests::scratch;

    const FILE: &str = "file:\n  size: 17\n  mtime: '2026-12-22T15:24:20Z'\n";

    fn facts() -> Facts {
        Facts {
            size: 17,
            mtime: "2026-12-22T15:24:20Z".to_string(),
        }
    }

    fn data(text: &str) -> Value {
        crate::yaml::load(text).unwrap()
    }

    #[test]
    fn a_film_begins_beside_others_only_where_they_fit_together_and_alone_always() {
        assert!(fits(0, 50, 10), "alone, however big");
        assert!(fits(4, 6, 10));
        assert!(!fits(5, 6, 10));
        assert!(fits(u64::MAX - 1, 1, u64::MAX));
    }

    #[test]
    fn the_memory_available_is_read_from_meminfo() {
        let meminfo = "MemTotal:       20482048 kB\nMemFree:          229376 kB\n\
                       MemAvailable:   16777216 kB\nBuffers:            1024 kB\n";

        assert_eq!(available(meminfo), Some(16 << 30));
        assert_eq!(available("MemTotal: 1 kB\n"), None);
    }

    #[test]
    fn a_cgroup_leaves_its_limit_less_what_it_holds_and_without_one_nothing_to_say() {
        assert_eq!(left("1572864000\n", "921600\n"), Some(1_571_942_400));
        assert_eq!(left("max\n", "921600\n"), None);
        assert_eq!(left("100\n", "200\n"), Some(0));
    }

    #[test]
    fn reads_side_by_side_share_their_time_and_add_up_to_it() {
        let shares = Shares::default();
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);

        let a = shares.begin(at(0));
        let b = shares.begin(at(10));
        let a = shares.end(at(30), a);
        let b = shares.end(at(40), b);

        // a alone for 10 s, then 20 s shared: 10 + 10; b 10 s shared, then 10 s alone
        assert_eq!((a, b), (20.0, 20.0));
        let alone = shares.begin(at(100));
        assert_eq!(shares.end(at(105), alone), 5.0);
    }

    #[test]
    fn the_pace_of_a_read_tells_its_time_and_megabytes_a_second() {
        let took = Duration::from_secs(576);

        assert_eq!(pace(took, 3_283_200_000), " · 9 min 36 s · 5.7 MB/s");
        assert_eq!(pace(Duration::ZERO, 0), " · 0.0 s · 0.0 MB/s");
    }

    #[test]
    fn a_read_given_up_leaves_no_entry_and_a_read_let_through_writes_one() {
        let root = scratch("check_given_up");
        let video = root.join("a.mp4");
        let film = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/one-second.mp4");
        fs::copy(film, &video).unwrap();
        let output = Output::new(false, true, crate::output::Color::Never);
        let mut films = Films::new(&root, true, false, &output);
        let mut tally = Tally::default();

        let target = sidecar::path_for(&video);

        let given_up = measure(
            &video,
            CheckLevel::Full,
            false,
            &|| true,
            &mut films,
            &mut tally,
        );

        assert_eq!(given_up, Ok(false));
        assert_eq!(sidecar::contents(&target).unwrap().get(HEALTH), None);
        let done = measure(
            &video,
            CheckLevel::Full,
            false,
            &|| false,
            &mut films,
            &mut tally,
        );
        assert_eq!(done, Ok(true));
        assert_eq!(tally.verified, 1);
        let checked = fs::read_to_string(&target).unwrap();
        let compared = measure(
            &video,
            CheckLevel::Bitrot,
            false,
            &|| true,
            &mut films,
            &mut tally,
        );
        assert_eq!(compared, Ok(false));
        assert_eq!(fs::read_to_string(&target).unwrap(), checked);
    }

    #[test]
    fn a_checksum_given_up_behind_a_finished_check_is_no_finding() {
        let root = scratch("check_sum_given_up");
        // Nothing in an AVI is checked, so the check asks once and is through.
        let video = root.join("a.avi");
        let film = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/one-second.avi");
        fs::copy(film, &video).unwrap();
        let output = Output::new(false, true, crate::output::Color::Never);
        let mut films = Films::new(&root, true, false, &output);
        let asked = AtomicU64::new(0);
        let stop = move || asked.fetch_add(1, Ordering::SeqCst) >= 2;

        let done = measure(
            &video,
            CheckLevel::Full,
            false,
            &stop,
            &mut films,
            &mut Tally::default(),
        );

        assert_eq!(done, Ok(false));
        let sidecar = sidecar::contents(&sidecar::path_for(&video)).unwrap();
        assert_eq!(sidecar.get(HEALTH), None);
    }

    #[test]
    fn findings_lead_to_repair_once_a_recipe_fits_one_and_to_show_the_first_otherwise() {
        let root = Path::new("/films");
        let rot = data(
            "error: bent\nmessages:\n- count: 1\n  text: '[h264] Invalid NAL unit size (9 > 3).'\n",
        );
        let cover =
            data("error: x\nmessages:\n- count: 1\n  text: '[mjpeg] EOI missing, emulating'\n");
        let mut leads = Leads::default();
        assert_eq!(leads.next("/films", "none"), None);

        leads.note(&root.join("a b.mp4"), None);
        leads.note(&root.join("c.mp4"), Some(&rot));
        assert_eq!(
            leads.next("/films", "2 new findings").as_deref(),
            Some("reel show '/films/a b.mp4'  (2 new findings)")
        );

        leads.note(&root.join("d.mp4"), Some(&cover));
        assert_eq!(
            leads.next("/films", "3 new findings").as_deref(),
            Some("reel repair /films  (3 new findings)")
        );
    }

    #[test]
    fn a_finding_whose_repaired_copy_waits_leads_to_review_and_a_mended_one_nowhere() {
        let root = scratch("leads_review");
        let cover = "error: x\nmessages:\n- count: 1\n  text: '[mjpeg] EOI missing, emulating'\n";
        let film = root.join("a.mp4");
        fs::write(&film, "video file").unwrap();
        let mut leads = Leads::default();
        leads.note(&film, Some(&data(cover)));
        fs::create_dir(root.join(".repair")).unwrap();
        fs::write(root.join(".repair/a.mp4"), "copy").unwrap();

        assert_eq!(
            leads.next(&root.display().to_string(), "1 finding"),
            Some(format!("reel review {}  (1 finding)", root.display()))
        );
        // healed since: the sidecar describes the film and holds no finding
        let facts = sidecar::video_facts(&film).unwrap();
        let mut healed = sidecar::initial_metadata();
        sidecar::put(&mut healed, &facts, HEALTH, data("version: 2\n"));
        save(&sidecar::path_for(&film), &healed).unwrap();
        assert_eq!(leads.mended(), 1);
        assert_eq!(leads.next(&root.display().to_string(), "none"), None);
    }

    #[test]
    fn update_keeps_what_was_written_meanwhile() {
        let target = scratch("update_meanwhile").join("a.mp4.reel");
        fs::write(
            &target,
            format!("reel: 1\nrating: 5\n{FILE}facts:\n  version: 1\n"),
        )
        .unwrap();

        update(&target, &facts(), FACTS, data("version: 2\n")).unwrap();

        assert_eq!(
            fs::read_to_string(&target).unwrap(),
            format!("reel: 1\n{FILE}facts:\n  version: 2\nrating: 5\n")
        );
    }

    #[test]
    fn update_stops_rather_than_writing_over_a_sidecar_gone_bad() {
        let target = scratch("update_bad").join("a.mp4.reel");
        fs::write(&target, "reel: 99\n").unwrap();

        let outcome = update(&target, &facts(), HEALTH, data("version: 2\n"));

        assert_eq!(
            outcome,
            Err(Stopped(format!("{}: {}", target.display(), sidecar::NEWER)))
        );
        assert_eq!(fs::read_to_string(&target).unwrap(), "reel: 99\n");
    }

    #[test]
    fn health_comes_first_and_a_finding_ends_the_chain() {
        let health = |extra: &str| format!("health:\n  version: 3\n  level: quick\n{extra}");
        let measured = "facts:\n  version: 1\n";

        assert_eq!(
            still_open(&data("reel: 1\n"), &facts(), false, false),
            [HEALTH, FACTS]
        );
        let checked = format!("reel: 1\n{FILE}{}", health(""));
        assert_eq!(still_open(&data(&checked), &facts(), false, false), [FACTS]);
        assert!(
            still_open(
                &data(&format!("{checked}{measured}")),
                &facts(),
                false,
                false
            )
            .is_empty()
        );
        let found = format!("reel: 1\n{FILE}{}", health("  error: bent\n"));
        assert!(still_open(&data(&found), &facts(), false, false).is_empty());
        let failed_facts = format!("{checked}{measured}  error: no\n");
        assert_eq!(
            still_open(&data(&failed_facts), &facts(), false, false),
            [FACTS]
        );
        let other_file = checked.replace("size: 17", "size: 18");
        assert_eq!(
            still_open(&data(&other_file), &facts(), false, false),
            [HEALTH, FACTS]
        );
    }

    #[test]
    fn only_a_deep_run_takes_an_entry_of_another_level_for_one_still_to_make() {
        let entry = |level: &str| {
            format!("reel: 1\n{FILE}health:\n  version: 3\n{level}facts:\n  version: 1\n")
        };
        let quick = entry("  level: quick\n");
        let quick_finding = entry("  level: quick\n  error: bent\n");
        let deep = entry("  level: deep\n");

        assert!(still_open(&data(&quick), &facts(), false, false).is_empty());
        assert!(still_open(&data(&quick_finding), &facts(), false, false).is_empty());
        assert_eq!(still_open(&data(&quick), &facts(), true, false), [HEALTH]);
        assert_eq!(
            still_open(&data(&quick_finding), &facts(), true, false),
            [HEALTH]
        );
        assert_eq!(
            still_open(&data(&entry("")), &facts(), true, false),
            [HEALTH]
        );
        assert!(still_open(&data(&deep), &facts(), true, false).is_empty());
        assert!(still_open(&data(&entry("  level: full\n")), &facts(), true, false).is_empty());
        assert_eq!(
            still_open(&data(&entry("  level: structure\n")), &facts(), true, false),
            [HEALTH]
        ); // due again: the entry it has is taken for one still to make, at any level
        assert_eq!(still_open(&data(&deep), &facts(), false, true), [HEALTH]);
    }

    #[test]
    fn a_read_whose_content_left_its_checksum_puts_that_first_and_keeps_what_was_found() {
        let before = Some(("old".to_string(), "2026-12-22T15:29:30Z".to_string()));
        let finding = verify::Finding {
            error: "[h264] bent".to_string(),
            messages: vec![(2, "[h264] bent".to_string())],
        };
        let rot = rot("2026-12-22T15:29:30Z");

        let entry = checked(
            Some(finding),
            &[],
            &Ok("new".into()),
            before.clone(),
            CheckLevel::Full,
        );
        assert_eq!(entry.get("error"), Some(&Value::Str(rot.clone())));
        let Some(Value::Seq(messages)) = entry.get("messages") else {
            panic!("no messages");
        };
        assert_eq!(messages.len(), 2);

        let same = checked(None, &[], &Ok("old".into()), before, CheckLevel::Structure);
        assert_eq!(same.get("error"), None);
        let unread = checked(
            None,
            &[],
            &Err(std::io::Error::other("Input/output error")),
            None,
            CheckLevel::Structure,
        );
        assert_eq!(
            unread.get("error"),
            Some(&Value::Str("[reel] Input/output error".into()))
        );
    }

    #[test]
    fn a_health_entry_names_its_level_behind_the_fields_every_entry_starts_with() {
        let mut entry = decoded(None, &[], CheckLevel::Structure);
        entry.set("at", Value::Str("2026-12-22T15:29:30Z".into()));

        assert_eq!(
            crate::yaml::dump(&entry),
            format!("at: '2026-12-22T15:29:30Z'\nversion: 3\ntool: {TOOL}\nlevel: structure\n")
        );
    }

    #[test]
    fn a_finding_is_written_with_error_and_counted_messages() {
        let finding = verify::Finding {
            error: "[h264] bent".to_string(),
            messages: vec![(2, "[h264] bent".to_string()), (1, "other".to_string())],
        };
        let mut entry = decoded(Some(finding), &[], CheckLevel::Full);
        entry.set("at", Value::Str("2026-12-22T15:29:30Z".into()));

        assert_eq!(
            crate::yaml::dump(&entry),
            format!(
                "at: '2026-12-22T15:29:30Z'\nversion: 3\ntool: {TOOL}\nlevel: full\n\
                 error: '[h264] bent'\nmessages:\n- count: 2\n  text: '[h264] bent'\n\
                 - count: 1\n  text: other\n"
            )
        );
    }
}

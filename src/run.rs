//! `reel run [PATH]`: everything due in one run, for cron or a systemd timer. Each film is
//! checked first, then healed, then given chapters, by the config of the collection and the
//! options; old originals past `keep-originals` are deleted. A lock in `.reel/` keeps a second
//! run out, and every run leaves its report in `.reel/reports/`.

use std::fs::{self, File, OpenOptions};
use std::io::{self, IsTerminal, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chrono::{DateTime, Local, Utc};
use clap::ValueEnum;
use rayon::prelude::*;

use crate::check::{self, Films, Plan, Stopped, Tally};
use crate::cli::{self, CheckLevel};
use crate::collection::{self, folder_of, videos_at};
use crate::config::{self, Config, Mode, Priority, Setting, Source};
use crate::copies::{self, Counts};
use crate::output::{Exit, Level, Mark, Output, Summary, counted, json_text, span};
use crate::show::{Condition, OUTDATED};
use crate::sidecar::{self, HEALTH, Looked};
use crate::yaml::Value;
use crate::{chapters, repair, review, show, status, undo};

const LOCK: &str = "lock";
const REPORTS: &str = "reports";

/// What the run is set to do, each setting with where it came from.
struct Settings {
    check: Setting<Option<CheckLevel>>,
    chapters: Setting<Mode>,
    repair: Setting<Mode>,
    budget: Setting<Option<Duration>>,
    jobs: Setting<usize>,
    priority: Setting<Priority>,
    ext: Setting<Vec<String>>,
}

impl Settings {
    fn new(args: &cli::Run, config: &Config) -> Settings {
        let check = match &args.check {
            Some(name) => Setting {
                value: CheckLevel::from_str(name, false).ok(),
                source: Source::Option,
            },
            // A run is the one to do everything due: each film is checked in full once, and
            // again only once it changes or its interval has passed.
            None if config.check.source == Source::Default => Setting {
                value: Some(CheckLevel::Full),
                source: Source::Default,
            },
            None => config.check.clone(),
        };
        Settings {
            check,
            chapters: config.chapters.or_option(args.chapters),
            repair: config.repair.or_option(args.repair),
            budget: config.budget.or_option(args.budget.map(Some)),
            jobs: config.jobs.or_option(args.jobs),
            priority: config.priority.or_option(args.priority),
            ext: config.ext.or_option(args.extensions.wanted.clone()),
        }
    }

    fn pairs(&self) -> Vec<(&'static str, String, Source)> {
        let name = |value: Option<clap::builder::PossibleValue>| {
            value.expect("named").get_name().to_string()
        };
        let mode = |mode: Mode| name(mode.to_possible_value());
        vec![
            (
                "check",
                self.check.value.map_or("off", CheckLevel::name).to_string(),
                self.check.source,
            ),
            ("chapters", mode(self.chapters.value), self.chapters.source),
            ("repair", mode(self.repair.value), self.repair.source),
            (
                "budget",
                self.budget.value.map_or("none".into(), status::written),
                self.budget.source,
            ),
            ("jobs", self.jobs.value.to_string(), self.jobs.source),
            (
                "priority",
                name(self.priority.value.to_possible_value()),
                self.priority.source,
            ),
            ("ext", self.ext.value.join(","), self.ext.source),
        ]
    }

    /// `check=full (default) · chapters=copy (config) · …`
    fn line(&self) -> String {
        let pairs: Vec<String> = self
            .pairs()
            .into_iter()
            .map(|(key, value, source)| format!("{key}={value} ({})", source.name()))
            .collect();
        pairs.join(" · ")
    }

    fn json(&self) -> String {
        let pairs: Vec<String> = self
            .pairs()
            .into_iter()
            .map(|(key, value, source)| {
                format!(
                    r#""{key}":{{"value":{},"source":"{}"}}"#,
                    json_text(&value),
                    source.name()
                )
            })
            .collect();
        format!("{{{}}}", pairs.join(","))
    }

    /// What this run does to the originals, and the way back from it.
    fn originals(&self, keep: Duration) -> (Mark, String) {
        let mut changed = Vec::new();
        let mut copied = Vec::new();
        for (name, folder, mode) in [
            ("chapters", chapters::FOLDER, self.chapters.value),
            ("repair", repair::FOLDER, self.repair.value),
        ] {
            match mode {
                Mode::InPlace => changed.push(name),
                Mode::Copy => copied.push(format!("{folder}/")),
                Mode::Off => {}
            }
        }
        let copies = (!copied.is_empty())
            .then(|| format!("copies wait in {} for reel review", copied.join(" and ")));
        if changed.is_empty() {
            let mut text = "the originals stay as they are".to_string();
            if let Some(copies) = copies {
                text += &format!(" · {copies}");
            }
            return (Mark::Skipped, text);
        }
        let mut text = format!("{} in-place changes the originals", changed.join(" and "));
        if self.repair.value == Mode::InPlace {
            text += &format!(
                " · the old ones wait in .reel/originals/ for {} (keep-originals)",
                status::written(keep)
            );
        }
        text += " · the way back: reel undo FILE";
        if let Some(copies) = copies {
            text += &format!(" · {copies}");
        }
        (Mark::Changing, text)
    }
}

pub fn run(args: &cli::Run, output: &Output) -> Exit {
    let started = Utc::now();
    match go(args, output, started) {
        Ok(code) => code,
        Err(why) => {
            output.log(Level::Error, Mark::Broken, &why);
            Exit::Failed
        }
    }
}

fn go(args: &cli::Run, output: &Output, started: DateTime<Utc>) -> Result<Exit, String> {
    let path = match &args.path {
        Some(path) => path.clone(),
        None => match config::find_root(Path::new(".")) {
            Ok(Some(root)) => root,
            Ok(None) => return Err(status::NO_ROOT.into()),
            Err(error) => return Err(format!(".: {error}")),
        },
    };
    let found = config::find_root(&path).map_err(|error| format!("{}: {error}", path.display()))?;
    let first = found.is_none();
    // Without `.reel/` yet, PATH becomes the root of the collection.
    let home = found.unwrap_or_else(|| folder_of(&path).to_path_buf());
    let config = config::for_path(&path)?;
    let settings = Settings::new(args, &config);
    if settings.priority.value == Priority::Low {
        // Before the first thread is started: each one takes the priority of the one that
        // starts it.
        step_aside();
    }
    let wanted = config.wanted(&args.extensions);
    let reel = home.join(config::FOLDER);
    let mut lock = None;
    // Until there is a lock to clear away, Ctrl-C ends the run on the spot.
    if !first && !args.dry_run {
        copies::catch_interruptions();
        lock = Some(Lock::take(&reel, output)?);
    }

    let mut films = Films::new(folder_of(&path), true, args.dry_run, output);
    let mut tally = Tally::default();
    let plan = settings.check.value.map(|level| Plan {
        level,
        jobs: settings.jobs.value,
        intervals: &config.intervals,
        budget: &settings.budget,
    });
    let due = plan
        .as_ref()
        .map(|plan| check::look(&path, &wanted, plan, &mut tally));
    if copies::interrupted() {
        return Err("interrupted — stopping here".into());
    }
    if due.is_none() {
        let videos = videos_at(&path, &wanted);
        tally.films = videos.len();
        tally.partly = videos.par_iter().filter(|video| partly(video)).count();
    }

    output.log(Level::Info, Mark::Skipped, &settings.line());
    let (mark, originals) = settings.originals(config.keep_originals.value);
    output.log(Level::Info, mark, &originals);
    let limit = settings.budget.value.filter(|_| !args.dry_run);
    output.log(
        Level::Info,
        Mark::Skipped,
        &estimate(tally.films, due.as_ref(), limit),
    );

    if first && !args.dry_run {
        let films = counted(tally.films, "video file", "video files");
        let what = format!(
            "{} has no .reel/ yet: this first run creates it and a sidecar beside every video file · {films}",
            home.display()
        );
        output.log(Level::Info, Mark::Waiting, &what);
        let start_it = format!("reel run --yes {}", args.extensions.before(&path));
        let yes = if args.yes {
            true
        } else if io::stdin().is_terminal() {
            review::confirm(&mut io::stdin().lock(), "Start?", false)
                .map_err(|error| error.to_string())?
        } else {
            // Unattended there is nobody to answer, and no config yet to speak for anybody.
            return Err(format!(
                "no terminal to ask and no .reel/ to follow — nothing written. To start: {start_it}"
            ));
        };
        if !yes {
            output.log(Level::Info, Mark::Skipped, "Nothing written.");
            return Ok(Exit::Quiet);
        }
        copies::catch_interruptions();
        fs::create_dir(&reel).map_err(|error| format!("{}: {error}", reel.display()))?;
        lock = Some(Lock::take(&reel, output)?);
    }

    films.until = limit.map(|limit| Instant::now() + limit);
    let mut stopped = None;
    if let (Some(plan), Some(due)) = (&plan, due) {
        stopped = check::work(&path, &wanted, due, plan, &mut films, &mut tally).err();
    }
    // A film is given chapters or healed only once its sidecar tells what it is.
    films.create = false;
    let videos = videos_at(&path, &wanted);
    let mut repaired = Counts::default();
    let mut chaptered = Counts::default();
    let mut standing = Vec::new();
    let repair = settings.repair.value;
    if repair != Mode::Off && stopped.is_none() {
        let work;
        (work, standing) = to_do(&videos, &repair::WRITER);
        let in_place = repair == Mode::InPlace;
        let walked = copies::walk(
            work,
            &config,
            &mut films,
            &mut repaired,
            &repair::WRITER,
            in_place,
        );
        stopped = walked.err();
    }
    let chapters = settings.chapters.value;
    if chapters != Mode::Off && stopped.is_none() {
        let work;
        (work, standing) = to_do(&videos, &chapters::WRITER);
        let in_place = chapters == Mode::InPlace;
        let walked = copies::walk(
            work,
            &config,
            &mut films,
            &mut chaptered,
            &chapters::WRITER,
            in_place,
        );
        stopped = walked.err();
    }
    if repaired.waiting + chaptered.waiting > 0 && stopped.is_none() && !args.dry_run {
        stopped = measure_copies(&videos, &mut films, &mut tally).err();
    }
    let mut deleted = 0;
    if stopped.is_none() {
        let keep = config.keep_originals.value;
        match delete_old_originals(&home, keep, Utc::now(), args.dry_run, output) {
            Ok(count) => deleted = count,
            Err(why) => stopped = Some(Stopped(why)),
        }
    }
    if stopped.is_none() && copies::interrupted() {
        stopped = Some(Stopped("interrupted — stopping here".into()));
    }

    let dry_run = args.dry_run;
    let label = |done: &str, todo: &str| if dry_run { todo } else { done }.to_string();
    let waiting = repaired.waiting + chaptered.waiting;
    let in_place = |counts: &Counts| counts.written - counts.waiting;
    let healed = in_place(&repaired);
    let chapters_written = in_place(&chaptered);
    // Without a check, the last walk over the films has seen the findings standing.
    let (mut known, known_leads) = if plan.is_some() {
        (tally.known, &mut tally.leads)
    } else {
        for (film, health) in &standing {
            repaired.leads.note(film, health.as_ref());
        }
        (standing.len(), &mut repaired.leads)
    };
    if healed > 0 && !dry_run {
        known -= known_leads.mended();
        films.leads.mended();
    }
    let shown = args.extensions.before(&path);
    // Both walks leave the same films alone for the same reason.
    let unchecked = repaired.unchecked.max(chaptered.unchecked);
    let next = if dry_run {
        let would = films.created
            + tally.verified
            + tally.probed
            + tally.removed
            + tally.summed
            + repaired.written
            + chaptered.written
            + deleted;
        (would > 0).then(|| {
            let yes = if first { "--yes " } else { "" };
            format!("reel run {yes}{shown}  (to write it)")
        })
    } else if films.findings > 0 {
        let findings = counted(films.findings, "new finding", "new findings");
        films.leads.next(&shown, &findings)
    } else if waiting > 0 {
        let copies = counted(waiting, "copy", "copies");
        Some(format!("reel review {shown}  ({copies} waiting for you)"))
    } else if known > 0 {
        let findings = counted(known, "known finding", "known findings");
        known_leads.next(&shown, &findings)
    } else if unchecked > 0 {
        let films = counted(unchecked, "video file", "video files");
        Some(format!("reel check {shown}  ({films} to check first)"))
    } else {
        None
    };
    let summary = Summary {
        headline: format!(
            "{} {}",
            label("Ran over", "Would run over"),
            counted(tally.films, "video file", "video files")
        ),
        rows: vec![
            (Mark::Broken, "new findings".into(), films.findings),
            (
                Mark::Waiting,
                label("new copies waiting for you", "copies to write for you"),
                waiting,
            ),
            (
                Mark::Changing,
                label("healed in the original", "to heal in the original"),
                healed,
            ),
            (
                Mark::Changing,
                label("chapters written into the original", "chapters to write"),
                chapters_written,
            ),
            (
                Mark::Changing,
                label("old originals deleted", "old originals to delete"),
                deleted,
            ),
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
            (Mark::Healthy, label("checked", "to check"), tally.verified),
            (
                Mark::Healthy,
                label("facts read", "facts to read"),
                tally.probed,
            ),
            (
                Mark::Healthy,
                label("checksums taken", "checksums to take"),
                tally.summed,
            ),
            (
                Mark::Waiting,
                "changed or new, not checked".into(),
                tally.waiting + unchecked,
            ),
            (Mark::Waiting, OUTDATED.into(), tally.outdated),
            (Mark::Unchecked, "not fully checked".into(), tally.partly),
            (
                Mark::Skipped,
                "still due – the next run goes on".into(),
                tally.left + repaired.left.max(chaptered.left),
            ),
            (
                Mark::Skipped,
                "unchanged".into(),
                tally.skipped - tally.known,
            ),
            // Old news goes last: it was told when it was found.
            (Mark::Broken, "known findings".into(), known),
        ],
        next,
    };
    let code = if stopped.is_some() {
        Exit::Failed
    } else {
        Exit::news(films.findings + waiting, dry_run)
    };
    let reason = stopped.as_ref().map(|Stopped(reason)| reason.clone());
    let json = summary.json(&[
        ("settings", settings.json()),
        ("started", json_text(&sidecar::as_timestamp(started))),
        ("ended", json_text(&sidecar::now())),
        (
            "stopped",
            reason.as_deref().map_or("null".into(), json_text),
        ),
        ("exit", (code as u8).to_string()),
    ]);
    let mut code = code;
    if !dry_run && let Err(why) = report(&home, started, &json) {
        output.log(Level::Error, Mark::Broken, &why);
        code = Exit::Failed;
    }
    drop(lock);
    if args.json {
        if let Some(reason) = &reason {
            output.log(Level::Error, Mark::Broken, reason);
        }
        // Straight to stdout: the time in front of each line of a log would break the JSON.
        println!("{json}");
    } else {
        check::done(output, &summary, stopped, code);
    }
    Ok(code)
}

/// Leaves the processor and the disk to every other program first: the highest nice value, and
/// the lowest level of the I/O class every program is in, not the idle class, which a disk
/// that is never idle would leave the run waiting in for good. Holds for the calling thread
/// and every thread started from it afterwards; where the system refuses or has no I/O
/// priorities, the run goes on as it is.
fn step_aside() {
    // SAFETY: both calls only change how the calling thread is scheduled.
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, 0, 19);
        #[cfg(target_os = "linux")]
        libc::syscall(
            libc::SYS_ioprio_set,
            IOPRIO_WHO_PROCESS,
            0,
            LOWEST_BEST_EFFORT,
        );
    }
}

#[cfg(target_os = "linux")]
const IOPRIO_WHO_PROCESS: libc::c_int = 1;
/// Class 2 (best effort) in the upper bits, its level 7 (the lowest) in the lower ones.
#[cfg(target_os = "linux")]
const LOWEST_BEST_EFFORT: libc::c_int = (2 << 13) | 7;

/// Gives the copies this run wrote their sidecar, so `reel review` can offer them right away. A
/// `structure` check takes a second or two and proves what a copy that only moved the media
/// data can get wrong; it is not held to the budget, which the copies were written within.
fn measure_copies(videos: &[PathBuf], films: &mut Films, tally: &mut Tally) -> Result<(), Stopped> {
    films.create = true;
    for video in videos {
        if copies::interrupted() {
            break;
        }
        for folder in [repair::FOLDER, chapters::FOLDER] {
            let copy = copies::copy_path(video, folder);
            if copy.is_file() && !sidecar::path_for(&copy).exists() {
                let stop = &copies::interrupted;
                check::measure(&copy, CheckLevel::Structure, false, stop, films, tally)?;
            }
        }
    }
    Ok(())
}

/// Whether the sidecar tells of a film without a finding that has a track reel cannot check.
fn partly(video: &Path) -> bool {
    matches!(sidecar::look_at(video), Looked::Found { data, facts }
        if matches!(show::condition(&data, &facts), Condition::Partly(_)))
}

/// Films with a finding and their `health` entry.
type Standing = Vec<(PathBuf, Option<Value>)>;

/// The films `writer` has something to do for, told from their sidecars one per core so that
/// an unchanged collection costs no more than its check, and those it leaves alone with a
/// finding nobody has answered with a copy yet. A film the check has not got to is neither.
fn to_do<T>(videos: &[PathBuf], writer: &copies::Writer<T>) -> (Vec<PathBuf>, Standing) {
    let told: Vec<_> = videos
        .par_iter()
        .filter(|_| !copies::interrupted())
        .filter_map(|video| {
            let Looked::Found { data, facts } = sidecar::look_at(video) else {
                return None;
            };
            let target = copies::copy_path(video, writer.folder);
            if (writer.left_alone)(&data, &facts, &target).is_ok() {
                return Some((video.clone(), None));
            }
            let finding = copies::recorded_finding(&data).is_some() && !target.exists();
            finding.then(|| (video.clone(), Some(data.get(HEALTH).cloned())))
        })
        .collect();
    let mut work = Vec::new();
    let mut standing = Vec::new();
    for (video, finding) in told {
        match finding {
            None => work.push(video),
            Some(health) => standing.push((video, health)),
        }
    }
    (work, standing)
}

/// The line that tells what the run has before it: films, those due, how long they take and
/// when the budget ends.
fn estimate(films: usize, due: Option<&check::Due>, limit: Option<Duration>) -> String {
    let mut text = counted(films, "video file", "video files");
    if let Some(due) = due {
        let (bytes, takes) = due.estimate();
        text += &match (due.films(), takes) {
            (0, _) => " · nothing to check".into(),
            (count, Some(takes)) => format!(
                " · {count} to check ({}) · about {}",
                show::size(bytes),
                span(takes)
            ),
            (count, None) => format!(
                " · {count} to check ({}) · how long shows once reel has timed a check",
                show::size(bytes)
            ),
        };
    }
    if let Some(limit) = limit {
        let ends = Local::now() + limit;
        text += &format!(" · budget ends {}", ends.format("%H:%M"));
    }
    text
}

/// The lock of a run on its collection, held as long as the run lives. The kernel lets go of
/// it when the process ends, however it ends, so a lock left by a run that died is told apart
/// from one held by a run still working, without trusting a process id that may be reused.
struct Lock {
    file: File,
}

impl Lock {
    fn take(reel: &Path, output: &Output) -> Result<Lock, String> {
        let target = reel.join(LOCK);
        let failed = |error: io::Error| format!("{}: {error}", target.display());
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&target)
            .map_err(failed)?;
        let mut held = String::new();
        file.read_to_string(&mut held).map_err(failed)?;
        let held = held.split_whitespace().collect::<Vec<_>>().join(" ");
        // SAFETY: `flock` only acts on the descriptor handed to it, which `file` keeps open.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::WouldBlock {
                return Err(format!(
                    "another reel run is working on this collection ({held}) — this one stops"
                ));
            }
            return Err(failed(error));
        }
        if !held.is_empty() {
            let said =
                format!("the last run ended without clearing up ({held}) — its lock is taken over");
            output.log(Level::Warning, Mark::Waiting, &said);
        }
        file.set_len(0).map_err(failed)?;
        let mine = format!("pid {}, started {}\n", std::process::id(), sidecar::now());
        file.write_all_at(mine.as_bytes(), 0).map_err(failed)?;
        Ok(Lock { file })
    }
}

impl Drop for Lock {
    /// An empty lock is the sign of a run that cleared up; closing the file lets go of it.
    fn drop(&mut self) {
        let _ = self.file.set_len(0);
    }
}

/// Since when a run is at work on this machine, by what its lock says. The lock itself is not
/// tried: holding it for a moment would turn away a run that starts right then.
///
/// shortcut: a run on another machine that shares the collection is not seen; its process
/// cannot be looked up from here.
pub fn running(reel: &Path) -> Option<String> {
    let held = fs::read_to_string(reel.join(LOCK)).ok()?;
    let (pid, since) = held.trim().strip_prefix("pid ")?.split_once(", started ")?;
    let pid: u32 = pid.parse().ok()?;
    // A run that died leaves its lock, and its number may be another program's by now, this
    // one's included.
    let name = fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
    (pid != std::process::id() && name.starts_with("reel")).then(|| since.to_string())
}

/// The last `count` reports of runs as they were written, newest first.
pub fn reports(reel: &Path, count: usize) -> Vec<String> {
    let Ok(entries) = fs::read_dir(reel.join(REPORTS)) else {
        return Vec::new();
    };
    let mut files: Vec<_> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|file| file.extension().is_some_and(|kind| kind == "json"))
        .collect();
    // Named by the moment the run started.
    files.sort_unstable_by(|a, b| b.cmp(a));
    files
        .iter()
        .take(count)
        .filter_map(|file| fs::read_to_string(file).ok())
        .collect()
}

/// Writes the run's report as `.reel/reports/<moment>.json`, `<moment>-2.json` for a second run
/// within the same second.
fn report(home: &Path, started: DateTime<Utc>, json: &str) -> Result<(), String> {
    let folder = home.join(config::FOLDER).join(REPORTS);
    let moment = started.format("%Y-%m-%dT%H-%M-%SZ");
    let failed = |target: &Path, error: io::Error| format!("{}: {error}", target.display());
    fs::create_dir_all(&folder).map_err(|error| failed(&folder, error))?;
    for n in 1.. {
        let name = match n {
            1 => format!("{moment}.json"),
            n => format!("{moment}-{n}.json"),
        };
        let target = folder.join(name);
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)
        {
            Ok(mut file) => {
                return io::Write::write_all(&mut file, format!("{json}\n").as_bytes())
                    .map_err(|error| failed(&target, error));
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(failed(&target, error)),
        }
    }
    unreachable!("a free name is found")
}

/// Deletes every old original in `.reel/originals/` that has waited `keep` long by `now`, and
/// says so; the film's way back to it goes too, and every older one, which led only through it.
fn delete_old_originals(
    home: &Path,
    keep: Duration,
    now: DateTime<Utc>,
    dry_run: bool,
    output: &Output,
) -> Result<usize, String> {
    let folder = home.join(config::FOLDER).join(repair::ORIGINALS);
    let mut files = collection::walk(&folder);
    files.sort();
    let mut deleted = 0;
    for file in files {
        if copies::interrupted() {
            return Err("interrupted — stopping here".into());
        }
        let Ok(meta) = fs::symlink_metadata(&file) else {
            continue;
        };
        if file.file_name() == Some(".ignore".as_ref()) || !meta.is_file() {
            continue;
        }
        let Some(expires) = status::expires(&meta, keep) else {
            continue;
        };
        if expires > now {
            continue;
        }
        let below = file.strip_prefix(home).unwrap_or(&file);
        let deleting = if dry_run {
            "would be deleted"
        } else {
            "deleted"
        };
        let said = format!(
            "{}  past keep-originals {}, {deleting} ({}) – that way back is given up",
            below.display(),
            status::written(keep),
            show::size(meta.len())
        );
        output.log(Level::Info, Mark::Changing, &said);
        deleted += 1;
        if !dry_run {
            forget_way(home, below)?;
            fs::remove_file(&file).map_err(|error| format!("{}: {error}", file.display()))?;
        }
    }
    Ok(deleted)
}

/// Takes the way back to the old original `kept` out of its film's sidecar, with every way
/// older than it. The film lies where the original lies below `.reel/originals/`, under the
/// same name or the one before `.2`, `.3` was added; a film moved since keeps its way, which
/// `reel undo` then tells is given up.
fn forget_way(home: &Path, kept: &Path) -> Result<(), String> {
    let Ok(below) = kept.strip_prefix(Path::new(config::FOLDER).join(repair::ORIGINALS)) else {
        return Ok(());
    };
    let mut candidates = vec![home.join(below)];
    let stem = below.file_stem().unwrap_or_default().to_string_lossy();
    if let Some((name, number)) = stem.rsplit_once('.')
        && number.parse::<u32>().is_ok()
    {
        let mut film = name.to_string();
        if let Some(extension) = below.extension() {
            film += &format!(".{}", extension.to_string_lossy());
        }
        candidates.push(home.join(below.with_file_name(film)));
    }
    let named = Value::Str(kept.display().to_string());
    for film in candidates {
        let target = sidecar::path_for(&film);
        if !target.is_file() {
            continue;
        }
        let Ok(mut data) = sidecar::contents(&target) else {
            continue;
        };
        let ways = undo::ways_back(&data);
        let Some(at) = ways.iter().position(|way| {
            way.get("did") == Some(&Value::Str(repair::BLOCK.into()))
                && way.get("original") == Some(&named)
        }) else {
            continue;
        };
        undo::keep(&mut data, ways[at + 1..].to_vec());
        return sidecar::write(&target, &data)
            .map_err(|error| format!("{}: {error}", target.display()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collection::tests::scratch;
    use crate::output::Color;

    fn quiet() -> Output {
        Output::new(false, true, Color::Never)
    }

    #[test]
    fn stepping_aside_lowers_the_processor_and_disk_priority_of_the_threads_started_after() {
        std::thread::spawn(|| {
            step_aside();
            std::thread::spawn(|| {
                // SAFETY: both only read how the calling thread is scheduled.
                let (nice, io) = unsafe {
                    (
                        libc::getpriority(libc::PRIO_PROCESS, 0),
                        libc::syscall(libc::SYS_ioprio_get, IOPRIO_WHO_PROCESS, 0),
                    )
                };
                assert_eq!((nice, io), (19, LOWEST_BEST_EFFORT as libc::c_long));
            })
            .join()
            .unwrap();
        })
        .join()
        .unwrap();
    }

    #[test]
    fn a_second_run_is_kept_out_and_a_lock_left_behind_is_taken_over() {
        let reel = scratch("run_lock");

        let held = Lock::take(&reel, &quiet()).unwrap();
        let second = Lock::take(&reel, &quiet());
        let Err(why) = second else {
            panic!("a second lock was taken");
        };
        assert!(why.starts_with("another reel run is working on this collection (pid "));
        drop(held);
        assert_eq!(fs::read_to_string(reel.join(LOCK)).unwrap(), "");

        // a run that died leaves its words in the file but no hold on it
        fs::write(reel.join(LOCK), "pid 1, started 2026-12-23T10:00:00Z\n").unwrap();
        let taken = Lock::take(&reel, &quiet()).unwrap();
        let mine = fs::read_to_string(reel.join(LOCK)).unwrap();
        assert!(mine.starts_with(&format!("pid {}, started ", std::process::id())));
        drop(taken);
    }

    #[test]
    fn a_lock_says_a_run_is_at_work_only_while_its_process_is_a_reel() {
        let reel = scratch("run_running");
        assert_eq!(running(&reel), None);
        let lock = |text: &str| fs::write(reel.join(LOCK), text).unwrap();
        // The lock of a run that cleared up, one that is no lock, and this very process.
        lock("");
        assert_eq!(running(&reel), None);
        lock("pid x, started 2026-12-23T02:00:00Z\n");
        assert_eq!(running(&reel), None);
        lock(&format!(
            "pid {}, started 2026-12-23T02:00:00Z\n",
            std::process::id()
        ));
        assert_eq!(running(&reel), None);
    }

    #[test]
    fn the_newest_reports_come_first_and_no_more_than_asked_for() {
        let reel = scratch("run_reports");
        assert!(reports(&reel, 2).is_empty());
        fs::create_dir(reel.join(REPORTS)).unwrap();
        for day in ["01", "03", "02"] {
            let name = format!("2026-12-{day}T02-00-00Z.json");
            fs::write(reel.join(REPORTS).join(name), day).unwrap();
        }
        fs::write(reel.join(REPORTS).join("notes.txt"), "mine").unwrap();

        assert_eq!(reports(&reel, 2), ["03", "02"]);
    }

    #[test]
    fn an_old_original_goes_once_it_has_waited_and_takes_its_way_back_and_the_older_ones_along() {
        let home = scratch("run_originals");
        let kept = home.join(".reel/originals/Film/a.2.mp4");
        fs::create_dir_all(kept.parent().unwrap()).unwrap();
        fs::write(&kept, "old").unwrap();
        fs::write(home.join(".reel/originals/.ignore"), "").unwrap();
        fs::create_dir_all(home.join("Film")).unwrap();
        fs::write(home.join("Film/a.mp4"), "video file").unwrap();
        let sidecar = home.join("Film/a.mp4.reel");
        fs::write(
            &sidecar,
            "reel: 1\nundo:\n\
             - did: chapters\n  at: '2026-11-01T00:00:00Z'\n\
             - did: repair\n  at: '2026-11-02T00:00:00Z'\n  original: .reel/originals/Film/a.2.mp4\n\
             - did: chapters\n  at: '2026-11-03T00:00:00Z'\n",
        )
        .unwrap();
        let keep = Duration::from_secs(30 * 86_400);
        let expires = status::expires(&fs::metadata(&kept).unwrap(), keep).unwrap();
        let second = chrono::Duration::seconds(1);

        let early = delete_old_originals(&home, keep, expires - second, false, &quiet());
        assert_eq!(early, Ok(0));
        let dry = delete_old_originals(&home, keep, expires, true, &quiet());
        assert_eq!(dry, Ok(1));
        assert!(kept.exists());

        let done = delete_old_originals(&home, keep, expires, false, &quiet());

        assert_eq!(done, Ok(1));
        assert!(!kept.exists());
        assert!(home.join(".reel/originals/.ignore").exists());
        assert_eq!(
            fs::read_to_string(&sidecar).unwrap(),
            "reel: 1\nundo:\n- did: chapters\n  at: '2026-11-03T00:00:00Z'\n"
        );
    }

    #[test]
    fn the_head_tells_what_changes_the_originals_and_the_way_back() {
        let setting = |mode| Setting {
            value: mode,
            source: Source::Default,
        };
        let settings = |chapters, repair| Settings {
            check: Setting {
                value: Some(CheckLevel::Full),
                source: Source::Default,
            },
            chapters: setting(chapters),
            repair: setting(repair),
            budget: Setting {
                value: Some(Duration::from_secs(7200)),
                source: Source::Option,
            },
            jobs: Setting {
                value: 2,
                source: Source::Config,
            },
            priority: Setting {
                value: Priority::Low,
                source: Source::Default,
            },
            ext: Setting {
                value: vec!["mp4".into(), "mkv".into()],
                source: Source::Config,
            },
        };
        let keep = Duration::from_secs(30 * 86_400);
        assert_eq!(
            settings(Mode::Copy, Mode::Copy).line(),
            "check=full (default) · chapters=copy (default) · repair=copy (default) · budget=2h (option) · jobs=2 (config) · \
             priority=low (default) · ext=mp4,mkv (config)"
        );
        assert_eq!(
            settings(Mode::Copy, Mode::Off).originals(keep),
            (
                Mark::Skipped,
                "the originals stay as they are · copies wait in .chapters/ for reel review".into()
            )
        );
        assert_eq!(
            settings(Mode::InPlace, Mode::InPlace).originals(keep),
            (
                Mark::Changing,
                "chapters and repair in-place changes the originals · the old ones wait in \
                 .reel/originals/ for 30d (keep-originals) · the way back: reel undo FILE"
                    .into()
            )
        );
    }
}

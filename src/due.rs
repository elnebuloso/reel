//! When a film is due for a check, in which order the due ones come, and how many of them a
//! budget lets a run start: the one rule `reel status` counts by and `reel check` works by, so
//! the two never disagree.

use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use clap::ValueEnum;

use crate::check::{checked_at, recorded_checksum};
use crate::cli::CheckLevel;
use crate::config::Intervals;
use crate::sidecar::{self, FACTS, Facts, HEALTH, HISTORY, Looked};
use crate::yaml::Value;
use crate::{mp4, verify};

/// The level a health entry or a line of `history` names, where it names one.
pub fn level_of(entry: &Value) -> Option<CheckLevel> {
    checked_at(entry).and_then(|name| CheckLevel::from_str(name, false).ok())
}

/// When the file lying there was last checked at `level` or deeper. `health` holds the last
/// check that wrote it; a check that left `health` as it was (a `bitrot` comparison, or one
/// shallower than `health`) leaves only a line in `history`, which counts when it is newer.
pub fn last_checked(data: &Value, level: CheckLevel) -> Option<&str> {
    let health = data.get(HEALTH)?;
    let Some(Value::Str(at)) = health.get("at") else {
        return None;
    };
    let mut last = level_of(health)
        .is_some_and(|checked| checked >= level)
        .then_some(at.as_str());
    if let Some(Value::Seq(lines)) = data.get(HISTORY) {
        for line in lines {
            if let (Some(checked), Some(Value::Str(when)), None) =
                (level_of(line), line.get("at"), line.get("error"))
                && checked >= level
                && when > at
            {
                last = last.max(Some(when.as_str()));
            }
        }
    }
    last
}

/// When the content of the file lying there was last vouched for: compared with its checksum,
/// or read through by a deeper check. A film without a checksum has never been, whatever its
/// health says; taking the checksum starts it.
pub fn last_compared(data: &Value, facts: &Facts) -> Option<String> {
    let (_, taken) = recorded_checksum(data, facts)?;
    let last = last_checked(data, CheckLevel::Bitrot).map(String::from);
    Some(last.map_or(taken.clone(), |last| last.max(taken)))
}

/// Whether a film last checked `at` is due again, `every` that long after; one never checked at
/// the level is. Without an interval a checked film is due only once it changes.
pub fn due(at: Option<&str>, every: Option<Duration>, now: DateTime<Utc>) -> bool {
    let Some(at) = at else {
        return true;
    };
    let Some(every) = every else {
        return false;
    };
    match DateTime::parse_from_rfc3339(at) {
        Ok(at) => now
            .signed_duration_since(at)
            .to_std()
            .is_ok_and(|age| age >= every),
        Err(_) => true,
    }
}

/// What a check at some level has to do for one film.
#[derive(Clone, Debug, PartialEq)]
pub enum Need {
    /// Nothing: unchanged and not due. Costs the `stat` that told so.
    Nothing,
    /// A finding stands; nothing is read until the film changes.
    Finding,
    /// Measured the way `check` measures a film it has no current entry for: without a sidecar,
    /// without health, changed since, or only its facts missing.
    Measure(Why),
    /// Due again at this level, last checked there at that time, or never.
    Again(CheckLevel, Option<String>),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Why {
    /// Never checked: no sidecar, one that cannot be used, or no health entry.
    New,
    /// Checked, but the health entry describes a different file or an older check.
    Changed,
    /// Healthy and not due, only the facts are missing or from an older reel.
    Facts,
}

impl Need {
    /// Where the film stands in the order of a run: never checked, then changed, then the one
    /// longest without a check at the level due. Sorted stably, the walk breaks a tie.
    pub fn order(&self) -> (u8, Option<&str>) {
        match self {
            Need::Measure(Why::New) => (0, None),
            Need::Measure(Why::Changed) => (1, None),
            Need::Again(_, last) => (2, last.as_deref()),
            Need::Measure(Why::Facts) => (3, None),
            Need::Nothing | Need::Finding => (4, None),
        }
    }
}

/// What a check at `level` has to do for this film at `now`. The deepest level due wins: a
/// deeper read vouches for everything a shallower one would.
pub fn need(looked: &Looked, level: CheckLevel, intervals: &Intervals, now: DateTime<Utc>) -> Need {
    let Looked::Found { data, facts } = looked else {
        return Need::Measure(Why::New);
    };
    if let Some(why) = sidecar::why_it_says_nothing(data, HEALTH, verify::VERSION, facts) {
        return Need::Measure(if why.starts_with("no ") {
            Why::New
        } else {
            Why::Changed
        });
    }
    let health = data.get(HEALTH).expect("a current health entry is there");
    if health.get("error").is_some() {
        // What a shallower check found, a full check looks into to the last syntax element.
        if level == CheckLevel::Full && level_of(health) != Some(CheckLevel::Full) {
            return Need::Again(CheckLevel::Full, None);
        }
        return Need::Finding;
    }
    for candidate in [CheckLevel::Full, CheckLevel::Structure, CheckLevel::Bitrot] {
        if candidate > level {
            continue;
        }
        let last = match candidate {
            CheckLevel::Bitrot => last_compared(data, facts),
            _ => last_checked(data, candidate).map(String::from),
        };
        if due(last.as_deref(), intervals.every(candidate), now) {
            return Need::Again(candidate, last);
        }
    }
    if level >= CheckLevel::Structure && !sidecar::is_current(data, facts, FACTS, mp4::VERSION) {
        return Need::Measure(Why::Facts);
    }
    Need::Nothing
}

/// Seconds per byte of the reads at each level, from the checks timed so far.
#[derive(Debug, Default)]
pub struct Pace {
    /// Bytes and seconds at `bitrot`, `structure` and `full`.
    timed: [(u64, f64); 3],
}

impl Pace {
    fn slot(level: CheckLevel) -> Option<usize> {
        match level {
            CheckLevel::Changed => None,
            CheckLevel::Bitrot => Some(0),
            CheckLevel::Structure => Some(1),
            CheckLevel::Full => Some(2),
        }
    }

    /// A read of `bytes` at `level` that took `seconds`.
    pub fn add(&mut self, level: CheckLevel, bytes: u64, seconds: f64) {
        if let Some(slot) = Self::slot(level)
            && bytes > 0
            && seconds > 0.0
        {
            self.timed[slot].0 += bytes;
            self.timed[slot].1 += seconds;
        }
    }

    /// The time a health entry took, where it was timed.
    pub fn add_entry(&mut self, entry: &Value, bytes: u64) {
        if let (Some(level), Some(Value::Float(seconds))) = (level_of(entry), entry.get("seconds"))
        {
            self.add(level, bytes, *seconds);
        }
    }

    /// How long a read of `bytes` at `level` takes. A `bitrot` read not timed yet is taken for
    /// a `structure` one, which reads every byte too and does more besides.
    pub fn estimate(&self, level: CheckLevel, bytes: u64) -> Option<Duration> {
        let of = |slot: usize| {
            let (timed, seconds) = self.timed[slot];
            (timed > 0).then(|| Duration::from_secs_f64(bytes as f64 * seconds / timed as f64))
        };
        match Self::slot(level)? {
            0 => of(0).or_else(|| of(1)),
            slot => of(slot),
        }
    }
}

/// How long a run may still start films. A film is never stopped halfway: the run ends between
/// two films, once the budget is used up or the next one would not fit in what is left.
#[derive(Debug)]
pub struct Budget {
    pub deadline: Option<Instant>,
    pub pace: Pace,
    /// Whether the first read of the run has started.
    pub started: bool,
    /// What the reads started and not yet ended are still expected to take: films read at once
    /// share the cores, so each one started waits for those before it.
    reserved: Duration,
}

impl Budget {
    pub fn new(budget: Option<Duration>, began: Instant) -> Budget {
        Budget {
            deadline: budget.map(|budget| began + budget),
            pace: Pace::default(),
            started: false,
            reserved: Duration::ZERO,
        }
    }

    /// Whether a read of `bytes` at `level` may start at `now`, beside the reads still running,
    /// and counts it as started if so: `Some` with the time it is expected to take, for `end`.
    /// The first read of a run always starts, so a film that takes longer than the whole budget
    /// still has its turn and the next run gets past it. One that cannot be told how long it
    /// takes starts while time is left.
    pub fn start(&mut self, level: CheckLevel, bytes: u64, now: Instant) -> Option<Duration> {
        let takes = self.pace.estimate(level, bytes).unwrap_or_default();
        let fits = match self.deadline {
            None => true,
            Some(_) if !self.started => true,
            Some(deadline) => {
                let left = deadline.saturating_duration_since(now);
                !left.is_zero() && self.reserved + takes <= left
            }
        };
        self.started |= fits;
        fits.then(|| {
            self.reserved += takes;
            takes
        })
    }

    /// A read `start` let begin, expected to take `reserved`, that got through in `seconds`.
    pub fn end(&mut self, level: CheckLevel, bytes: u64, reserved: Duration, seconds: f64) {
        self.reserved = self.reserved.saturating_sub(reserved);
        self.pace.add(level, bytes, seconds);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Setting, Source};
    use crate::yaml;

    const NOW: &str = "2026-12-23T10:00:00Z";
    const FILE: &str = "reel: 1\nfile:\n  size: 1000\n  mtime: '2026-12-01T00:00:00Z'\n";
    const SUM: &str = "  checksum:\n    algorithm: xxh3-128\n    value: 0123456789abcdef0123456789abcdef\n    at: '2026-12-01T00:00:00Z'\n";
    const FACTS_OK: &str = "facts:\n  version: 1\n  chapters: 0\n";

    fn now() -> DateTime<Utc> {
        NOW.parse().unwrap()
    }

    fn facts() -> Facts {
        Facts {
            size: 1000,
            mtime: "2026-12-01T00:00:00Z".into(),
        }
    }

    fn health(level: &str, at: &str, more: &str) -> String {
        format!("health:\n  at: '{at}'\n  version: 3\n  level: {level}\n{more}")
    }

    fn found(text: &str) -> Looked {
        Looked::Found {
            data: yaml::load(text).unwrap(),
            facts: facts(),
        }
    }

    fn intervals(bitrot: Option<u64>, structure: Option<u64>, full: Option<u64>) -> Intervals {
        let days = |count: Option<u64>| Setting {
            value: count.map(|count| Duration::from_secs(count * 86_400)),
            source: Source::Config,
        };
        Intervals {
            bitrot: days(bitrot),
            structure: days(structure),
            full: days(full),
        }
    }

    #[test]
    fn due_takes_never_as_due_and_no_interval_as_not_again() {
        let day = Some(Duration::from_secs(86_400));
        assert!(due(None, None, now()));
        assert!(!due(Some("2020-01-01T00:00:00Z"), None, now()));
        assert!(due(Some("2026-12-22T10:00:00Z"), day, now()));
        assert!(!due(Some("2026-12-22T10:00:01Z"), day, now()));
        // a clock set wrong puts a check in the future: not due
        assert!(!due(Some("2027-01-01T00:00:00Z"), day, now()));
        assert!(due(Some("not a time"), day, now()));
    }

    #[test]
    fn a_check_that_left_health_alone_counts_from_history_when_it_is_newer() {
        let text = format!(
            "{FILE}{SUM}{}history:\n\
             - at: '2026-11-01T00:00:00Z'\n  did: check\n  level: structure\n\
             - at: '2026-12-20T00:00:00Z'\n  did: check\n  level: bitrot\n\
             - at: '2026-12-21T00:00:00Z'\n  did: check\n  level: structure\n\
             - at: '2026-12-22T00:00:00Z'\n  did: check\n  level: full\n  error: bent\n",
            health("full", "2026-12-01T00:00:00Z", "")
        );
        let data = yaml::load(&text).unwrap();

        assert_eq!(
            last_checked(&data, CheckLevel::Bitrot),
            Some("2026-12-21T00:00:00Z")
        );
        assert_eq!(
            last_checked(&data, CheckLevel::Structure),
            Some("2026-12-21T00:00:00Z")
        );
        // the line with a finding, and the one older than health, do not count
        assert_eq!(
            last_checked(&data, CheckLevel::Full),
            Some("2026-12-01T00:00:00Z")
        );
    }

    #[test]
    fn a_film_without_a_checksum_was_never_compared_and_taking_one_starts_it() {
        let unsummed = yaml::load(&format!(
            "{FILE}{}",
            health("full", "2026-12-20T00:00:00Z", "")
        ))
        .unwrap();
        assert_eq!(last_compared(&unsummed, &facts()), None);

        // taken on the 1st, the film checked at full on the 20th
        let summed = yaml::load(&format!(
            "{FILE}{SUM}{}",
            health("full", "2026-12-20T00:00:00Z", "")
        ))
        .unwrap();
        assert_eq!(
            last_compared(&summed, &facts()).as_deref(),
            Some("2026-12-20T00:00:00Z")
        );
        // taken on the 22nd, after a check without a checksum
        let late = yaml::load(&format!(
            "{FILE}{}{}",
            SUM.replace("2026-12-01", "2026-12-22"),
            health("full", "2026-12-20T00:00:00Z", "")
        ))
        .unwrap();
        assert_eq!(
            last_compared(&late, &facts()).as_deref(),
            Some("2026-12-22T00:00:00Z")
        );
    }

    #[test]
    fn a_film_needs_the_deepest_level_due_up_to_the_one_asked_for() {
        let full = format!(
            "{FILE}{SUM}{FACTS_OK}{}",
            health("full", "2026-12-01T00:00:00Z", "")
        );
        let structure = format!(
            "{FILE}{SUM}{FACTS_OK}{}",
            health("structure", "2026-12-01T00:00:00Z", "")
        );
        let none = intervals(None, None, None);
        let monthly = intervals(Some(30), None, None);
        let weekly = intervals(Some(7), Some(14), Some(365));

        assert_eq!(
            need(&found(&full), CheckLevel::Full, &none, now()),
            Need::Nothing
        );
        assert_eq!(
            need(&found(&full), CheckLevel::Full, &monthly, now()),
            Need::Nothing
        );
        let since = Some("2026-12-01T00:00:00Z".to_string());
        assert_eq!(
            need(&found(&full), CheckLevel::Full, &weekly, now()),
            Need::Again(CheckLevel::Structure, since.clone())
        );
        assert_eq!(
            need(&found(&full), CheckLevel::Bitrot, &weekly, now()),
            Need::Again(CheckLevel::Bitrot, since)
        );
        assert_eq!(
            need(&found(&full), CheckLevel::Changed, &weekly, now()),
            Need::Nothing
        );
        assert_eq!(
            need(&found(&structure), CheckLevel::Full, &none, now()),
            Need::Again(CheckLevel::Full, None)
        );
        assert_eq!(
            need(&found(&structure), CheckLevel::Structure, &none, now()),
            Need::Nothing
        );
    }

    #[test]
    fn new_changed_found_and_unsummed_films_need_what_their_sidecar_tells() {
        let none = intervals(None, None, None);
        let level = CheckLevel::Structure;
        let missing = Looked::Empty {
            trouble: sidecar::Trouble::Missing,
            why: "no sidecar yet".into(),
        };
        assert_eq!(need(&missing, level, &none, now()), Need::Measure(Why::New));
        assert_eq!(
            need(&found(FILE), level, &none, now()),
            Need::Measure(Why::New)
        );
        let changed = format!(
            "{}{}",
            FILE.replace("1000", "999"),
            health("full", "2026-12-01T00:00:00Z", "")
        );
        assert_eq!(
            need(&found(&changed), level, &none, now()),
            Need::Measure(Why::Changed)
        );
        let bent = format!(
            "{FILE}{}",
            health("structure", "2026-12-01T00:00:00Z", "  error: bent\n")
        );
        assert_eq!(need(&found(&bent), level, &none, now()), Need::Finding);
        assert_eq!(
            need(&found(&bent), CheckLevel::Full, &none, now()),
            Need::Again(CheckLevel::Full, None)
        );
        let bent_full = bent.replace("level: structure", "level: full");
        assert_eq!(
            need(&found(&bent_full), CheckLevel::Full, &none, now()),
            Need::Finding
        );
        // checked at full, never given a checksum
        let unguarded = format!(
            "{FILE}{FACTS_OK}{}",
            health("full", "2020-01-01T00:00:00Z", "")
        );
        assert_eq!(
            need(&found(&unguarded), level, &none, now()),
            Need::Again(CheckLevel::Bitrot, None)
        );
        let without_facts = format!("{FILE}{SUM}{}", health("full", "2026-12-01T00:00:00Z", ""));
        assert_eq!(
            need(&found(&without_facts), level, &none, now()),
            Need::Measure(Why::Facts)
        );
        assert_eq!(
            need(&found(&without_facts), CheckLevel::Bitrot, &none, now()),
            Need::Nothing
        );
    }

    #[test]
    fn the_order_is_never_checked_then_changed_then_longest_without_a_check() {
        let mut needs = [
            Need::Nothing,
            Need::Again(CheckLevel::Bitrot, Some("2026-12-01T00:00:00Z".into())),
            Need::Measure(Why::Facts),
            Need::Again(CheckLevel::Full, None),
            Need::Measure(Why::Changed),
            Need::Again(CheckLevel::Bitrot, Some("2026-11-01T00:00:00Z".into())),
            Need::Measure(Why::New),
        ];
        needs.sort_by(|a, b| a.order().cmp(&b.order()));
        assert_eq!(
            needs,
            [
                Need::Measure(Why::New),
                Need::Measure(Why::Changed),
                Need::Again(CheckLevel::Full, None),
                Need::Again(CheckLevel::Bitrot, Some("2026-11-01T00:00:00Z".into())),
                Need::Again(CheckLevel::Bitrot, Some("2026-12-01T00:00:00Z".into())),
                Need::Measure(Why::Facts),
                Need::Nothing,
            ]
        );
    }

    #[test]
    fn the_pace_of_a_level_comes_from_its_timed_reads_and_bitrot_borrows_from_structure() {
        let mut pace = Pace::default();
        assert_eq!(pace.estimate(CheckLevel::Full, 1000), None);
        pace.add(CheckLevel::Structure, 1000, 2.0);
        assert_eq!(
            pace.estimate(CheckLevel::Bitrot, 500),
            Some(Duration::from_secs(1))
        );
        pace.add(CheckLevel::Bitrot, 1000, 1.0);
        assert_eq!(
            pace.estimate(CheckLevel::Bitrot, 500),
            Some(Duration::from_millis(500))
        );
        let entry = yaml::load("level: deep\nseconds: 60.0\n").unwrap();
        pace.add_entry(&entry, 1000);
        assert_eq!(
            pace.estimate(CheckLevel::Full, 3000),
            Some(Duration::from_secs(180))
        );
        assert_eq!(pace.estimate(CheckLevel::Changed, 3000), None);
    }

    #[test]
    fn a_budget_starts_the_first_film_always_and_the_next_only_when_it_fits() {
        let began = Instant::now();
        let at = |seconds| began + Duration::from_secs(seconds);
        let mut budget = Budget::new(Some(Duration::from_secs(60)), began);
        budget.pace.add(CheckLevel::Full, 1000, 100.0);

        // 100 s is more than the whole budget, and still the first film starts
        let first = budget.start(CheckLevel::Full, 1000, at(0)).unwrap();
        budget.end(CheckLevel::Full, 1000, first, 100.0);
        // 30 s left: a film of 20 s fits, one of 40 s does not, one never timed does
        assert!(budget.start(CheckLevel::Full, 200, at(30)).is_some());
        assert!(budget.start(CheckLevel::Full, 400, at(30)).is_none());
        assert!(budget.start(CheckLevel::Bitrot, 400, at(30)).is_some());
        // used up
        assert!(budget.start(CheckLevel::Bitrot, 1, at(60)).is_none());

        let mut unlimited = Budget::new(None, began);
        unlimited.pace.add(CheckLevel::Full, 1, 1e9);
        assert!(
            unlimited
                .start(CheckLevel::Full, 1000, at(1_000_000))
                .is_some()
        );
        assert!(
            unlimited
                .start(CheckLevel::Full, 1000, at(1_000_000))
                .is_some()
        );
    }

    #[test]
    fn films_read_at_once_fit_the_budget_together_and_an_ended_one_makes_room() {
        let began = Instant::now();
        let mut budget = Budget::new(Some(Duration::from_secs(100)), began);
        budget.pace.add(CheckLevel::Full, 1000, 20.0);
        let at = |seconds| began + Duration::from_secs(seconds);

        // 20 s each, side by side: five take the whole budget, a sixth does not fit
        let started: Vec<_> = (0..5)
            .map(|_| budget.start(CheckLevel::Full, 1000, at(0)).unwrap())
            .collect();
        assert!(budget.start(CheckLevel::Full, 1000, at(0)).is_none());
        // at 60 s three are through: 40 s left, the other two still take them
        for reserved in &started[..3] {
            budget.end(CheckLevel::Full, 1000, *reserved, 20.0);
        }
        assert!(budget.start(CheckLevel::Full, 1000, at(60)).is_none());
        // then one more: 20 s for the last of them and 20 s for a new one
        budget.end(CheckLevel::Full, 1000, started[3], 20.0);
        assert!(budget.start(CheckLevel::Full, 1000, at(60)).is_some());
    }
}

//! `.reel/config.toml`: the rules a collection keeps for itself, in the folder `.reel/` at its
//! root. Every key is named like the option of `reel run` it stands in for, and an option typed
//! on the command line goes before it. Without the file the defaults hold.

use std::borrow::Cow;
use std::collections::HashSet;
use std::fs;
use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

use clap::ValueEnum;
use regex::Regex;
use toml::Spanned;
use toml::de::{DeArray, DeTable, DeValue};

use crate::cli::{CheckLevel, Extensions};
use crate::collection::wanted_extensions;
use crate::copies::KEEP_FREE;
use crate::repair;

/// The folder at the root of a collection holding its config, and later its lock and reports.
pub const FOLDER: &str = ".reel";
pub const FILE: &str = "config.toml";

const KEEP_ORIGINALS: Duration = Duration::from_secs(30 * 86_400);
/// Once a month, as RAID and ZFS scrubs are commonly run: a rotten film is found while the
/// backups still hold it whole.
const BITROT_EVERY: Duration = Duration::from_secs(30 * 86_400);
/// Films read at once from one disk, unless chosen: one for each core the machine offers.
fn jobs_by_cores() -> usize {
    std::thread::available_parallelism().map_or(1, usize::from)
}

const KEYS: [&str; 11] = [
    "check",
    "intervals",
    "budget",
    "jobs",
    "priority",
    "chapters",
    "repair",
    "in-place-recipes",
    "keep-free",
    "keep-originals",
    "ext",
];
const INTERVALS: [&str; 3] = ["bitrot", "structure", "full"];

/// Where a setting's value came from, as the head of a run tells it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Source {
    Option,
    Config,
    Default,
}

impl Source {
    pub fn name(self) -> &'static str {
        match self {
            Source::Option => "option",
            Source::Config => "config",
            Source::Default => "default",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Setting<T> {
    pub value: T,
    pub source: Source,
}

impl<T: Clone> Setting<T> {
    fn default(value: T) -> Self {
        Setting {
            value,
            source: Source::Default,
        }
    }

    /// The option typed on the command line where there is one, this setting otherwise.
    pub fn or_option(&self, option: Option<T>) -> Setting<T> {
        match option {
            Some(value) => Setting {
                value,
                source: Source::Option,
            },
            None => self.clone(),
        }
    }
}

/// How `reel run` shares the machine: below everything else, or as any program.
#[derive(Clone, Copy, Debug, PartialEq, ValueEnum)]
pub enum Priority {
    Low,
    Normal,
}

/// How chapters or a repair reach a film: not at all, in the original, or as a waiting copy.
#[derive(Clone, Copy, Debug, PartialEq, ValueEnum)]
pub enum Mode {
    Off,
    InPlace,
    Copy,
}

/// How long after its last check at a level a film is due at that level again; `None`: only
/// once it changes.
#[derive(Clone, Debug, PartialEq)]
pub struct Intervals {
    pub bitrot: Setting<Option<Duration>>,
    pub structure: Setting<Option<Duration>>,
    pub full: Setting<Option<Duration>>,
}

impl Intervals {
    pub fn every(&self, level: CheckLevel) -> Option<Duration> {
        match level {
            CheckLevel::Changed => None,
            CheckLevel::Bitrot => self.bitrot.value,
            CheckLevel::Structure => self.structure.value,
            CheckLevel::Full => self.full.value,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    /// The file the settings were read from; `None` where the collection has none.
    pub file: Option<PathBuf>,
    /// The level a run checks at; `None` is `off`.
    pub check: Setting<Option<CheckLevel>>,
    pub intervals: Intervals,
    /// How long a run may take; `None`: as long as it needs.
    pub budget: Setting<Option<Duration>>,
    /// How many films a check reads at once from one disk.
    pub jobs: Setting<usize>,
    pub priority: Setting<Priority>,
    pub chapters: Setting<Mode>,
    pub repair: Setting<Mode>,
    /// The recipes `repair` may apply to an original, by their names in `repair.rs`.
    pub in_place_recipes: Setting<Vec<&'static str>>,
    /// Bytes that stay free on the disk when reel writes a copy.
    pub keep_free: Setting<u64>,
    /// How long an old original from `repair --in-place` waits in `.reel/originals/`.
    pub keep_originals: Setting<Duration>,
    /// The extensions of the films, lower case and without the dot.
    pub ext: Setting<Vec<String>>,
}

impl Default for Config {
    fn default() -> Self {
        let packaging = repair::recipe_names().filter(|(_, packaging)| *packaging);
        Config {
            file: None,
            check: Setting::default(Some(CheckLevel::Structure)),
            intervals: Intervals {
                bitrot: Setting::default(Some(BITROT_EVERY)),
                structure: Setting::default(None),
                full: Setting::default(None),
            },
            budget: Setting::default(None),
            jobs: Setting::default(jobs_by_cores()),
            priority: Setting::default(Priority::Low),
            chapters: Setting::default(Mode::InPlace),
            repair: Setting::default(Mode::Copy),
            in_place_recipes: Setting::default(packaging.map(|(name, _)| name).collect()),
            keep_free: Setting::default(KEEP_FREE),
            keep_originals: Setting::default(KEEP_ORIGINALS),
            ext: Setting::default(vec!["mp4".into()]),
        }
    }
}

impl Config {
    /// The level `reel check` checks at. Asked for by name, a check is never `off`: then the
    /// default level holds.
    pub fn level(&self, option: Option<CheckLevel>) -> Setting<CheckLevel> {
        let chosen = self.check.or_option(option.map(Some));
        match chosen.value {
            Some(value) => Setting {
                value,
                source: chosen.source,
            },
            None => Setting::default(CheckLevel::Structure),
        }
    }

    /// The extensions a command looks for: those typed, or else those of the collection.
    pub fn wanted(&self, typed: &Extensions) -> HashSet<String> {
        wanted_extensions(&self.ext.or_option(typed.wanted.clone()).value)
    }
}

/// The root of the collection `path` lies in: the nearest folder at or above it that holds
/// `.reel/`, as git looks for `.git/`.
pub fn find_root(path: &Path) -> io::Result<Option<PathBuf>> {
    let start = fs::canonicalize(path)?;
    let root = start
        .ancestors()
        .find(|folder| folder.join(FOLDER).is_dir());
    Ok(root.map(Path::to_path_buf))
}

/// The settings for a command working on `path`, from the config of the collection it lies in.
pub fn for_path(path: &Path) -> Result<Config, String> {
    let root = find_root(path).map_err(|error| format!("{}: {error}", path.display()))?;
    let Some(root) = root else {
        return Ok(Config::default());
    };
    let file = root.join(FOLDER).join(FILE);
    let text = match fs::read_to_string(&file) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Config::default()),
        Err(error) => return Err(format!("{}: {error}", file.display())),
    };
    let mut config =
        parse(&text).map_err(|(line, why)| format!("{}:{line}: {why}", file.display()))?;
    config.file = Some(file);
    Ok(config)
}

/// What is wrong with a config file: the line it stands on and what it is.
type Wrong = (usize, String);

/// The text of a config file, to tell a line and a value as typed by their place in it.
struct Doc<'t>(&'t str);

impl Doc<'_> {
    fn line(&self, span: Range<usize>) -> usize {
        self.0[..span.start].matches('\n').count() + 1
    }

    /// A value as it was typed, its first line where it runs over several.
    fn raw(&self, value: &Spanned<DeValue>) -> &str {
        self.0[value.span()].lines().next().unwrap_or_default()
    }

    /// A value's meaning, or what is wrong with it on its line.
    fn read<T>(&self, value: &Spanned<DeValue>, read: Result<T, String>) -> Result<T, Wrong> {
        read.map_err(|why| (self.line(value.span()), why))
    }
}

/// A word set without quotes, which TOML takes for a broken number: `chapters = in-place`.
static BARE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new("^ *([a-z-]+) *= *([A-Za-z][A-Za-z0-9 -]*?) *(?:#.*)?$").expect("BARE compiles")
});

/// The settings in a config file, or the first thing wrong with it.
fn parse(text: &str) -> Result<Config, Wrong> {
    let doc = Doc(text);
    let table = DeTable::parse(text).map_err(|error| {
        let line = error.span().map_or(1, |span| doc.line(span));
        let typed = text.lines().nth(line - 1).unwrap_or_default();
        let why = match BARE.captures(typed) {
            Some(parts) if &parts[1] == "ext" => {
                format!("`ext` is a list in quotes: ext = [\"{}\"]", &parts[2])
            }
            Some(parts) => format!(
                "`{}` takes a value in quotes: {} = \"{}\"",
                &parts[1], &parts[1], &parts[2]
            ),
            None => error.message().trim_end().to_string(),
        };
        (line, why)
    })?;
    let mut config = Config::default();
    for (key, value) in in_order(table.get_ref()) {
        let name = key.get_ref().as_ref();
        known(name, &KEYS, "").map_err(|why| (doc.line(key.span()), why))?;
        let raw = doc.raw(value);
        match name {
            "check" => {
                let mut names = vec!["off".to_string()];
                names.extend(choices::<CheckLevel>());
                let typed = doc.read(value, one_of(name, value, raw, &names))?;
                config.check = from_file(CheckLevel::from_str(typed, false).ok());
            }
            "priority" => {
                let typed = doc.read(value, one_of(name, value, raw, &choices::<Priority>()))?;
                config.priority =
                    from_file(Priority::from_str(typed, false).expect("one of its names"));
            }
            "chapters" | "repair" => {
                let typed = doc.read(value, one_of(name, value, raw, &choices::<Mode>()))?;
                let mode = from_file(Mode::from_str(typed, false).expect("one of its names"));
                if name == "chapters" {
                    config.chapters = mode;
                } else {
                    config.repair = mode;
                }
            }
            "budget" => {
                let read = quoted(name, value, raw, "\"2h\"").and_then(duration);
                config.budget = from_file(Some(doc.read(value, read)?));
            }
            "jobs" => config.jobs = from_file(doc.read(value, jobs(raw))?),
            "keep-originals" => {
                let read = quoted(name, value, raw, "\"30d\"").and_then(duration);
                config.keep_originals = from_file(doc.read(value, read)?);
            }
            "keep-free" => {
                let read = quoted(name, value, raw, "\"10GB\"").and_then(size);
                config.keep_free = from_file(doc.read(value, read)?);
            }
            "in-place-recipes" => {
                config.in_place_recipes = from_file(recipes(&doc, value)?);
            }
            "ext" => config.ext = from_file(extensions(&doc, value)?),
            _ => config.intervals = intervals(&doc, value)?,
        }
    }
    Ok(config)
}

fn from_file<T>(value: T) -> Setting<T> {
    Setting {
        value,
        source: Source::Config,
    }
}

type Entry<'a, 'i> = (&'a Spanned<Cow<'i, str>>, &'a Spanned<DeValue<'i>>);

/// A table's entries in the order they stand in the file, so the first mistake is told first.
fn in_order<'a, 'i>(table: &'a DeTable<'i>) -> Vec<Entry<'a, 'i>> {
    let mut entries: Vec<_> = table.iter().collect();
    entries.sort_by_key(|(key, _)| key.span().start);
    entries
}

fn intervals(doc: &Doc, value: &Spanned<DeValue>) -> Result<Intervals, Wrong> {
    let Some(table) = value.get_ref().as_table() else {
        let why =
            "`intervals` is a table: `[intervals]`, then `full = \"90d\"` below it".to_string();
        return Err((doc.line(value.span()), why));
    };
    let mut intervals = Config::default().intervals;
    for (key, value) in in_order(table) {
        let name = key.get_ref().as_ref();
        known(name, &INTERVALS, "intervals.").map_err(|why| (doc.line(key.span()), why))?;
        let read = quoted(name, value, doc.raw(value), "\"90d\"").and_then(duration);
        let every = from_file(Some(doc.read(value, read)?));
        match name {
            "bitrot" => intervals.bitrot = every,
            "structure" => intervals.structure = every,
            _ => intervals.full = every,
        }
    }
    Ok(intervals)
}

fn recipes(doc: &Doc, value: &Spanned<DeValue>) -> Result<Vec<&'static str>, Wrong> {
    let names: Vec<&str> = repair::recipe_names().map(|(name, _)| name).collect();
    let like = format!("[\"{}\"]", names[0]);
    let mut chosen = Vec::new();
    for item in list(doc, "in-place-recipes", value, &like)? {
        let read = match item.get_ref().as_str() {
            Some(typed) => match names.iter().find(|name| **name == typed) {
                Some(name) => Ok(*name),
                None => Err(format!(
                    "unknown recipe `{typed}`{}",
                    hint(typed, &names)
                        .unwrap_or_else(|| format!("; reel knows {}", listed(&names)))
                )),
            },
            None => Err(format!(
                "a recipe is named in quotes, not {}",
                doc.raw(item)
            )),
        };
        chosen.push(doc.read(item, read)?);
    }
    Ok(chosen)
}

fn extensions(doc: &Doc, value: &Spanned<DeValue>) -> Result<Vec<String>, Wrong> {
    let mut chosen = Vec::new();
    for item in list(doc, "ext", value, "[\"mp4\", \"mkv\"]")? {
        let read = match item.get_ref().as_str() {
            Some(typed) => extension(typed),
            None => Err(format!(
                "an extension is named in quotes, not {}",
                doc.raw(item)
            )),
        };
        chosen.push(doc.read(item, read)?);
    }
    if chosen.is_empty() {
        let why = "`ext` names no extension; leave the key out for `mp4`".to_string();
        return Err((doc.line(value.span()), why));
    }
    Ok(chosen)
}

/// A key's list, or what to write instead.
fn list<'a, 'i>(
    doc: &Doc,
    key: &str,
    value: &'a Spanned<DeValue<'i>>,
    like: &str,
) -> Result<&'a DeArray<'i>, Wrong> {
    let list = value
        .get_ref()
        .as_array()
        .ok_or_else(|| format!("`{key}` is a list like {like}, not {}", doc.raw(value)));
    doc.read(value, list)
}

/// The names clap knows a value of `T` by.
fn choices<T: ValueEnum>() -> Vec<String> {
    T::value_variants()
        .iter()
        .filter_map(|value| value.to_possible_value())
        .map(|value| value.get_name().to_string())
        .collect()
}

/// A key's text value, or what to write instead.
fn quoted<'a>(
    key: &str,
    value: &'a Spanned<DeValue>,
    raw: &str,
    like: &str,
) -> Result<&'a str, String> {
    value
        .get_ref()
        .as_str()
        .ok_or_else(|| format!("`{key}` takes a value in quotes like {like}, not {raw}"))
}

/// A key's value that must be one of `names`, or what is wrong with it.
fn one_of<'a>(
    key: &str,
    value: &'a Spanned<DeValue>,
    raw: &str,
    names: &[String],
) -> Result<&'a str, String> {
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let typed = value.get_ref().as_str().ok_or_else(|| {
        format!(
            "`{key}` takes one of {} in quotes, not {raw}",
            listed(&names)
        )
    })?;
    if names.contains(&typed) {
        return Ok(typed);
    }
    Err(format!(
        "`{key}` cannot be `{typed}`{}",
        hint(typed, &names).unwrap_or_else(|| format!("; it takes {}", listed(&names)))
    ))
}

/// Nothing for a key reel knows, else what is wrong with it.
fn known(key: &str, keys: &[&str], prefix: &str) -> Result<(), String> {
    if keys.contains(&key) {
        return Ok(());
    }
    let others = || format!("; reel knows {}", listed(keys));
    Err(format!(
        "unknown key `{prefix}{key}`{}",
        hint(key, keys).unwrap_or_else(others)
    ))
}

fn listed(names: &[&str]) -> String {
    let quoted: Vec<String> = names.iter().map(|name| format!("`{name}`")).collect();
    quoted.join(", ")
}

/// The suggestion for a name typed nearly right: two letters off at most, case and `_` aside.
fn hint(typed: &str, names: &[&str]) -> Option<String> {
    let typed = typed.to_lowercase().replace('_', "-");
    let (distance, name) = names
        .iter()
        .map(|name| (edits(&typed, &name.to_lowercase()), name))
        .min_by_key(|(distance, _)| *distance)?;
    (distance <= 2).then(|| format!(" — did you mean `{name}`?"))
}

/// The Levenshtein distance: letters to insert, delete or swap to turn one word into the other.
fn edits(from: &str, to: &str) -> usize {
    let to: Vec<char> = to.chars().collect();
    let mut row: Vec<usize> = (0..=to.len()).collect();
    for (i, letter) in from.chars().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for j in 0..to.len() {
            let above = row[j + 1];
            row[j + 1] = if letter == to[j] {
                diagonal
            } else {
                1 + diagonal.min(above).min(row[j])
            };
            diagonal = above;
        }
    }
    row[to.len()]
}

static DURATION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new("^(?:([0-9]+)d)?(?:([0-9]+)h)?(?:([0-9]+)m)?(?:([0-9]+)s)?$")
        .expect("DURATION compiles")
});

/// A duration as written for `--budget` and in the config: `2h`, `90m`, `1h30m`, `90d`.
pub fn duration(text: &str) -> Result<Duration, String> {
    let wrong = || format!("`{text}` is no duration; write it like `2h`, `90m`, `1h30m` or `90d`");
    let parts = DURATION
        .captures(text)
        .filter(|_| !text.is_empty())
        .ok_or_else(wrong)?;
    let mut seconds: u64 = 0;
    for (index, unit) in [86_400, 3_600, 60, 1].into_iter().enumerate() {
        if let Some(part) = parts.get(index + 1) {
            let count: u64 = part.as_str().parse().map_err(|_| wrong())?;
            seconds = count
                .checked_mul(unit)
                .and_then(|part| seconds.checked_add(part))
                .ok_or_else(wrong)?;
        }
    }
    if seconds == 0 {
        return Err(format!(
            "`{text}` is no time at all; leave the key out for no limit"
        ));
    }
    Ok(Duration::from_secs(seconds))
}

/// A count of films at once as written for `--jobs` and in the config: a whole number from 1.
pub fn jobs(text: &str) -> Result<usize, String> {
    text.parse()
        .ok()
        .filter(|count| *count > 0)
        .ok_or_else(|| format!("`jobs` takes a whole number from 1, like 4, not {text}"))
}

/// An extension as written for `--ext` and in the config, in lower case and without its dot:
/// `mkv`, `.mkv` and `MKV` are the same. What no film can end in would find nothing in silence.
pub fn extension(text: &str) -> Result<String, String> {
    let name = text.trim_start_matches('.').to_lowercase();
    let odd = |letter: char| letter.is_whitespace() || "./*,".contains(letter);
    if name.is_empty() || name.contains(odd) {
        return Err(format!(
            "`{text}` is no extension; write it like `mkv`, each one on its own"
        ));
    }
    Ok(name)
}

static SIZE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new("^([0-9]+(?:\\.[0-9]+)?) ?(B|KB|MB|GB|TB)$").expect("SIZE compiles")
});

/// A number of bytes as written in the config, in decimal units as the disk is sold: `10GB`.
fn size(text: &str) -> Result<u64, String> {
    let wrong = || format!("`{text}` is no size; write it like `10GB` or `500MB`");
    let upper = text.to_uppercase();
    let parts = SIZE.captures(&upper).ok_or_else(wrong)?;
    let number: f64 = parts[1].parse().map_err(|_| wrong())?;
    let unit = match &parts[2] {
        "B" => 1e0,
        "KB" => 1e3,
        "MB" => 1e6,
        "GB" => 1e9,
        _ => 1e12,
    };
    Ok((number * unit).round() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collection::tests::scratch;

    fn wrong(text: &str) -> Wrong {
        parse(text).expect_err("a mistake")
    }

    fn days(count: u64) -> Option<Duration> {
        Some(Duration::from_secs(count * 86_400))
    }

    #[test]
    fn the_example_in_the_docs_sets_every_key_from_the_file() {
        let docs = include_str!("../docs/user/configuration.md");
        let start = docs.find("```toml\n").expect("an example") + "```toml\n".len();
        let example = &docs[start..start + docs[start..].find("```").unwrap()];
        let config = parse(example).unwrap();
        assert_eq!(config.check, from_file(Some(CheckLevel::Structure)));
        assert_eq!(config.budget, from_file(Some(Duration::from_secs(7_200))));
        assert_eq!(config.jobs, from_file(4));
        assert_eq!(config.priority, from_file(Priority::Low));
        assert_eq!(config.chapters, from_file(Mode::Copy));
        assert_eq!(config.repair, from_file(Mode::Copy));
        assert_eq!(config.keep_free, from_file(10_000_000_000));
        assert_eq!(config.keep_originals, from_file(days(14).unwrap()));
        assert_eq!(config.in_place_recipes.source, Source::Config);
        assert_eq!(config.intervals.bitrot, from_file(days(30)));
        assert_eq!(config.intervals.structure, Setting::default(None));
        assert_eq!(config.intervals.full, from_file(days(365)));
        assert_eq!(config.ext, from_file(vec!["mp4".into(), "mkv".into()]));
        // the docs name the recipes a repair may apply to an original by default
        assert_eq!(
            config.in_place_recipes.value,
            Config::default().in_place_recipes.value
        );
    }

    #[test]
    fn without_a_file_every_setting_is_the_default() {
        let config = parse("# nothing set\n").unwrap();
        assert_eq!(config, Config::default());
        assert_eq!(config.check, Setting::default(Some(CheckLevel::Structure)));
        assert_eq!(config.chapters.value, Mode::InPlace);
        assert_eq!(config.keep_free.value, KEEP_FREE);
        assert_eq!(config.ext.value, ["mp4"]);
        assert_eq!(config.keep_originals.value, days(30).unwrap());
        assert!(
            !config
                .in_place_recipes
                .value
                .contains(&"Late SEI is not implemented")
        );
    }

    #[test]
    fn an_unknown_key_is_told_with_its_line_and_the_key_it_was_likely_meant_to_be() {
        assert_eq!(
            wrong("check = \"full\"\n\nchapter = \"copy\"\n"),
            (3, "unknown key `chapter` — did you mean `chapters`?".into())
        );
        assert_eq!(
            wrong("keep_free = \"1GB\"\n"),
            (
                1,
                "unknown key `keep_free` — did you mean `keep-free`?".into()
            )
        );
        assert_eq!(
            wrong("[intervals]\nfull = \"90d\"\nbitrott = \"30d\"\n"),
            (
                3,
                "unknown key `intervals.bitrott` — did you mean `bitrot`?".into()
            )
        );
        let (line, why) = wrong("colour = \"never\"\n");
        assert_eq!(line, 1);
        assert!(
            why.starts_with("unknown key `colour`; reel knows `check`, "),
            "{why}"
        );
    }

    #[test]
    fn a_wrong_value_is_told_with_what_the_key_takes() {
        assert_eq!(
            wrong("repair = \"inplace\"\n"),
            (
                1,
                "`repair` cannot be `inplace` — did you mean `in-place`?".into()
            )
        );
        assert_eq!(
            wrong("check = \"deep\"\n"),
            (
                1,
                "`check` cannot be `deep`; it takes `off`, `changed`, `bitrot`, `structure`, `full`"
                    .into()
            )
        );
        assert_eq!(
            wrong("check = \"off\"\nchapters = 3\n"),
            (
                2,
                "`chapters` takes one of `off`, `in-place`, `copy` in quotes, not 3".into()
            )
        );
        assert_eq!(
            wrong("intervals = \"90d\"\n").1,
            "`intervals` is a table: `[intervals]`, then `full = \"90d\"` below it"
        );
        assert_eq!(
            wrong("in-place-recipes = [\"edit lists\"]\n"),
            (
                1,
                "unknown recipe `edit lists` — did you mean `edit list`?".into()
            )
        );
        assert_eq!(
            wrong("budget = \"\"\n").1,
            "`` is no duration; write it like `2h`, `90m`, `1h30m` or `90d`"
        );
        for typed in ["0", "\"4\"", "2.5"] {
            assert_eq!(
                wrong(&format!("jobs = {typed}\n")).1,
                format!("`jobs` takes a whole number from 1, like 4, not {typed}")
            );
        }
    }

    #[test]
    fn extensions_are_a_list_in_any_spelling_and_a_wrong_one_is_told_on_its_line() {
        let config = parse("ext = [\"mp4\", \".MKV\"]\n").unwrap();
        assert_eq!(config.ext, from_file(vec!["mp4".into(), "mkv".into()]));

        assert_eq!(
            wrong("ext = []\n").1,
            "`ext` names no extension; leave the key out for `mp4`"
        );
        assert_eq!(
            wrong("ext = [\"mp4\", 3]\n").1,
            "an extension is named in quotes, not 3"
        );
        assert_eq!(
            wrong("ext = mkv\n").1,
            "`ext` is a list in quotes: ext = [\"mkv\"]"
        );
        for typed in ["", ".", "*.mkv", "mp4,mkv", "mp4 mkv"] {
            assert_eq!(
                wrong(&format!("ext = [\n  \"mp4\",\n  \"{typed}\",\n]\n")),
                (
                    3,
                    format!("`{typed}` is no extension; write it like `mkv`, each one on its own")
                )
            );
        }
    }

    #[test]
    fn a_file_that_is_no_toml_is_told_with_its_line_and_a_word_without_quotes_gets_them() {
        assert_eq!(
            wrong("check = \"full\"\nchapters = in-place\n"),
            (
                2,
                "`chapters` takes a value in quotes: chapters = \"in-place\"".into()
            )
        );
        let (line, why) = wrong("check = \"full\"\n\nbudget = \"2h\n");
        assert_eq!(line, 3);
        assert!(!why.is_empty());
    }

    #[test]
    fn durations_are_read_from_days_down_to_seconds() {
        let read = |text: &str| duration(text).map(|duration| duration.as_secs());
        assert_eq!(read("2h"), Ok(7_200));
        assert_eq!(read("90m"), Ok(5_400));
        assert_eq!(read("1h30m"), Ok(5_400));
        assert_eq!(read("90d"), Ok(7_776_000));
        assert_eq!(read("45s"), Ok(45));
        for bad in [
            "",
            "h",
            "1.5h",
            "30m2h",
            "2 h",
            "2H",
            "99999999999999999999d",
        ] {
            assert!(read(bad).is_err(), "{bad}");
        }
        assert_eq!(
            read("0m"),
            Err("`0m` is no time at all; leave the key out for no limit".into())
        );
    }

    #[test]
    fn sizes_are_read_in_decimal_units() {
        assert_eq!(size("10GB"), Ok(10_000_000_000));
        assert_eq!(size("1.5 tb"), Ok(1_500_000_000_000));
        assert_eq!(size("500MB"), Ok(500_000_000));
        assert_eq!(size("0GB"), Ok(0));
        assert!(size("10").is_err());
        assert!(size("10 GiB").is_err());
    }

    #[test]
    fn an_option_goes_before_the_file_and_a_check_asked_for_is_never_off() {
        let config = parse("check = \"full\"\n").unwrap();
        assert_eq!(config.level(None), from_file(CheckLevel::Full));
        assert_eq!(
            config.level(Some(CheckLevel::Bitrot)),
            Setting {
                value: CheckLevel::Bitrot,
                source: Source::Option
            }
        );
        let off = parse("check = \"off\"\n").unwrap();
        assert_eq!(off.check.value, None);
        assert_eq!(off.level(None), Setting::default(CheckLevel::Structure));
    }

    #[test]
    fn the_config_of_a_collection_is_found_from_any_folder_or_film_inside_it() {
        let root = scratch("config_root");
        let inner = root.join("Filme/A");
        fs::create_dir_all(&inner).unwrap();
        fs::write(inner.join("a.mp4"), b"").unwrap();
        assert_eq!(for_path(&inner).unwrap().file, None);

        fs::create_dir(root.join(FOLDER)).unwrap();
        assert_eq!(for_path(&inner).unwrap(), Config::default());

        let file = root.join(FOLDER).join(FILE);
        fs::write(&file, "chapters = \"off\"\n").unwrap();
        let root = fs::canonicalize(&root).unwrap();
        for path in [root.clone(), inner.clone(), inner.join("a.mp4")] {
            assert_eq!(find_root(&path).unwrap(), Some(root.clone()));
            let config = for_path(&path).unwrap();
            assert_eq!(config.chapters, from_file(Mode::Off));
            assert_eq!(config.file, Some(root.join(FOLDER).join(FILE)));
        }

        fs::write(&file, "chapters = \"of\"\n").unwrap();
        let why = for_path(&inner).unwrap_err();
        let shown = root.join(FOLDER).join(FILE);
        assert_eq!(
            why,
            format!(
                "{}:1: `chapters` cannot be `of` — did you mean `off`?",
                shown.display()
            )
        );
    }
}

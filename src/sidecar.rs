use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};

use crate::yaml::{self, Value};

/// The format of the sidecar, under the key `reel`. Raised only for a change an older reel would
/// get wrong; a key it does not know it keeps as it is.
pub const VERSION: i64 = 1;

pub const FORMAT: &str = "reel";
pub const FILE: &str = "file";
pub const FACTS: &str = "facts";
pub const HEALTH: &str = "health";
pub const HISTORY: &str = "history";
pub const UNDO: &str = "undo";

/// The blocks in the order they are written, so a person finds them where they expect them.
const ORDER: [&str; 8] = [
    FORMAT, FILE, FACTS, HEALTH, "chapters", "repair", UNDO, HISTORY,
];

/// Checks kept in `history`, newest last.
const KEPT: usize = 10;

/// The sidecar keeps the full video name, so `film.mp4` and `film.mkv` stay apart.
pub fn path_for(video: &Path) -> PathBuf {
    let mut name = video.file_name().unwrap_or_default().to_os_string();
    name.push(".reel");
    video.with_file_name(name)
}

pub fn as_timestamp(moment: DateTime<Utc>) -> String {
    moment.format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

pub fn now() -> String {
    as_timestamp(Utc::now())
}

/// Size and modification time of a film: the yardstick for whether an entry still belongs to it.
#[derive(Clone, Debug, PartialEq)]
pub struct Facts {
    pub size: u64,
    pub mtime: String,
}

pub fn video_facts(video: &Path) -> io::Result<Facts> {
    let metadata = fs::metadata(video)?;
    Ok(Facts {
        size: metadata.len(),
        mtime: as_timestamp(metadata.modified()?.into()),
    })
}

/// Nothing but the format: `file` comes with the first measurement.
pub fn initial_metadata() -> Value {
    Value::Map(vec![(Value::Str(FORMAT.into()), Value::Int(VERSION))])
}

/// The `file` block: the yardstick every other block is measured against.
pub fn file_entry(facts: &Facts) -> Value {
    Value::Map(vec![
        (Value::Str("size".into()), Value::Int(facts.size as i64)),
        (Value::Str("mtime".into()), Value::Str(facts.mtime.clone())),
    ])
}

/// Puts a measurement of the file lying there into the sidecar. A file that is not the one
/// `file` describes takes its place there, and what was measured about the old one goes with it.
/// A `health` entry also leaves a line in `history`.
pub fn put(data: &mut Value, facts: &Facts, key: &str, entry: Value) {
    if !data
        .get(FILE)
        .is_some_and(|film| describes_file(film, facts))
    {
        data.remove(FACTS);
        data.remove(HEALTH);
        data.set(FILE, file_entry(facts));
    }
    if key == HEALTH {
        remember(data, &entry, "check");
    }
    data.set(key, entry);
}

/// Leaves a line in `history` for this `health` entry, saying what reel did to come by it.
pub fn remember(data: &mut Value, health: &Value, did: &str) {
    let mut line = Vec::new();
    for field in ["at", "did", "undid", "took", "level", "error"] {
        let value = match field {
            "did" => Some(Value::Str(did.into())),
            _ => health.get(field).cloned(),
        };
        if let Some(value) = value {
            line.push((Value::Str(field.into()), value));
        }
    }
    let mut lines = match data.get(HISTORY) {
        Some(Value::Seq(lines)) => lines.clone(),
        _ => Vec::new(),
    };
    lines.push(Value::Map(line));
    let gone = lines.len().saturating_sub(KEPT);
    data.set(HISTORY, Value::Seq(lines.split_off(gone)));
}

/// The blocks of `ORDER` first and in that order, everything else behind them as it stood.
fn in_order(data: &Value) -> Value {
    let Value::Map(pairs) = data else {
        return data.clone();
    };
    let rank = |key: &Value| {
        ORDER
            .iter()
            .position(|known| matches!(key, Value::Str(name) if name == known))
            .unwrap_or(ORDER.len())
    };
    let mut sorted = pairs.clone();
    // Stable: keys outside `ORDER` keep their order among themselves.
    sorted.sort_by_key(|(key, _)| rank(key));
    Value::Map(sorted)
}

#[derive(Debug)]
pub enum ReadError {
    /// The file could not be read at all; says nothing about its content.
    Io(io::Error),
    /// The bytes are no YAML, or no UTF-8.
    Yaml(String),
}

pub fn read(target: &Path) -> Result<Value, ReadError> {
    let bytes = fs::read(target).map_err(ReadError::Io)?;
    let text = String::from_utf8(bytes).map_err(|error| ReadError::Yaml(error.to_string()))?;
    yaml::load(&text).map_err(ReadError::Yaml)
}

/// Checks only what belongs to us: a foreign key is somebody else's business.
pub fn problems(data: &Value) -> Vec<String> {
    if !matches!(data, Value::Map(_)) {
        return vec!["not a mapping".to_string()];
    }
    let mut found = Vec::new();
    match data.get(FORMAT) {
        Some(Value::Int(VERSION)) => {}
        None => found.push(format!("no {FORMAT} key")),
        Some(version) => found.push(format!("unknown format {}", version.repr())),
    }
    for block in [FILE, FACTS, HEALTH, "chapters", "repair"] {
        if data
            .get(block)
            .is_some_and(|entry| !matches!(entry, Value::Map(_)))
        {
            found.push(format!("{block} is not a mapping"));
        }
    }
    for list in [UNDO, HISTORY] {
        if data
            .get(list)
            .is_some_and(|lines| !matches!(lines, Value::Seq(_)))
        {
            found.push(format!("{list} is not a list"));
        }
    }
    found
}

/// The fields each block of this version knows. `chapters` and `repair` have no fixed form yet.
const FIELDS: [(&str, &[&str]); 3] = [
    (FILE, &["size", "mtime", "checksum"]),
    (
        FACTS,
        &[
            "at",
            "version",
            "tool",
            "duration",
            "codec",
            "width",
            "height",
            "audio",
            "subtitles",
            "chapters",
            "error",
        ],
    ),
    (
        HEALTH,
        &[
            "at",
            "version",
            "tool",
            "level",
            "seconds",
            "unchecked",
            "error",
            "messages",
        ],
    ),
];

/// The keys this version does not know, at the top and inside its blocks, as `health.mine`.
pub fn unknown_keys(data: &Value) -> Vec<String> {
    let names = |entry: &Value| -> Vec<String> {
        match entry {
            Value::Map(pairs) => pairs
                .iter()
                .map(|(key, _)| match key {
                    Value::Str(name) => name.clone(),
                    other => other.repr(),
                })
                .collect(),
            _ => Vec::new(),
        }
    };
    let mut unknown: Vec<String> = names(data)
        .into_iter()
        .filter(|key| !ORDER.contains(&key.as_str()))
        .collect();
    for (block, fields) in FIELDS {
        if let Some(entry) = data.get(block) {
            let strange = names(entry)
                .into_iter()
                .filter(|key| !fields.contains(&key.as_str()));
            unknown.extend(strange.map(|key| format!("{block}.{key}")));
        }
    }
    unknown
}

/// The ways a look at a film comes back empty. Only `Broken` says the file is ours and unusable,
/// and only that one is set aside: `Newer` holds what a later reel measured.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Trouble {
    Missing,
    Unreadable,
    Newer,
    Broken,
    Vanished,
}

/// What a look at one film turned up: its sidecar and the facts of the file, or why neither.
#[derive(Debug, PartialEq)]
pub enum Looked {
    Found { data: Value, facts: Facts },
    Empty { trouble: Trouble, why: String },
}

fn first_line(text: &str) -> String {
    text.lines().next().unwrap_or("").to_string()
}

/// The sidecar, or which way it is unusable and what to tell a person about it.
pub fn contents(target: &Path) -> Result<Value, (Trouble, String)> {
    let data = match read(target) {
        Ok(data) => data,
        Err(ReadError::Io(error)) => {
            return Err((Trouble::Unreadable, first_line(&error.to_string())));
        }
        Err(ReadError::Yaml(error)) => return Err((Trouble::Broken, first_line(&error))),
    };
    // A later reel may write what this one would get wrong; throwing it away would cost
    // measurements nobody takes again cheaply.
    if matches!(data.get(FORMAT), Some(Value::Int(version)) if *version > VERSION) {
        return Err((Trouble::Newer, NEWER.to_string()));
    }
    let complaints = problems(&data);
    if complaints.is_empty() {
        return Ok(data);
    }
    Err((Trouble::Broken, complaints.join("; ")))
}

pub const NEWER: &str = "written by a newer reel – update reel";

/// Where a broken sidecar goes, so the film can be measured anew and nothing is lost.
pub fn broken_path(target: &Path) -> PathBuf {
    let mut name = target.file_name().unwrap_or_default().to_os_string();
    name.push(".broken");
    target.with_file_name(name)
}

/// Moves a broken sidecar out of the way; one set aside before gives way to it.
pub fn set_aside(target: &Path) -> io::Result<()> {
    fs::rename(target, broken_path(target))
}

pub fn look_at(video: &Path) -> Looked {
    let target = path_for(video);
    if !target.exists() {
        return Looked::Empty {
            trouble: Trouble::Missing,
            why: "no sidecar yet".to_string(),
        };
    }
    let data = match contents(&target) {
        Ok(data) => data,
        Err((trouble, why)) => return Looked::Empty { trouble, why },
    };
    match video_facts(video) {
        Ok(facts) => Looked::Found { data, facts },
        // It was there when the walk found it; a share that blinks must not end a run of days.
        Err(error) => Looked::Empty {
            trouble: Trouble::Vanished,
            why: first_line(&error.to_string()),
        },
    }
}

/// Whether the film beside this sidecar has really gone rather than being out of reach: a folder
/// that answers and does not hold the film is one the film has left.
pub fn film_is_gone(target: &Path) -> bool {
    let film = target.with_extension("");
    // The film answering is the common case, and one look at it is cheaper than its folder.
    if fs::symlink_metadata(&film).is_ok() {
        return false;
    }
    let folder = match target.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let Ok(entries) = fs::read_dir(folder) else {
        return false;
    };
    let mut names = Vec::new();
    for entry in entries {
        match entry {
            Ok(entry) => names.push(entry.file_name()),
            Err(_) => return false,
        }
    }
    !names
        .iter()
        .any(|name| Some(name.as_os_str()) == film.file_name())
}

/// Whether a `file` block describes the file lying there.
pub fn describes_file(film: &Value, facts: &Facts) -> bool {
    film.get("size") == Some(&Value::Int(facts.size as i64))
        && film.get("mtime") == Some(&Value::Str(facts.mtime.clone()))
}

const OLDER: &str = " is from an older check";

/// Why this block says nothing about the file lying there, or `None` if its entry counts.
/// A recorded failure does not matter here; whoever asks decides whether it counts.
pub fn why_it_says_nothing(
    data: &Value,
    block: &str,
    version: i64,
    facts: &Facts,
) -> Option<String> {
    let Some(entry) = data.get(block).filter(|entry| entry.is_truthy()) else {
        return Some(format!("no {block} entry yet"));
    };
    // Before the version: of a film changed since an older check, the change is what to tell.
    if !data
        .get(FILE)
        .is_some_and(|film| describes_file(film, facts))
    {
        return Some(format!("{block} describes a different file"));
    }
    if entry.get("version") != Some(&Value::Int(version)) {
        return Some(format!("{block}{OLDER}"));
    }
    None
}

/// Whether the reason `why_it_says_nothing` gave is only the version of the check: the entry
/// describes the file lying there, but this reel may find more in it.
pub fn is_older_check(why: &str) -> bool {
    why.ends_with(OLDER)
}

/// A recorded failure is not a finished measurement, so it is attempted again.
pub fn is_current(data: &Value, facts: &Facts, block: &str, version: i64) -> bool {
    why_it_says_nothing(data, block, version, facts).is_none()
        && data
            .get(block)
            .is_some_and(|entry| entry.get("error").is_none())
}

/// Writes through a temporary file in the same folder, so a run that dies leaves no half file.
pub fn write(target: &Path, metadata: &Value) -> io::Result<()> {
    let mut name = std::ffi::OsString::from(".");
    name.push(target.file_name().unwrap_or_default());
    name.push(format!(".{}.tmp", std::process::id()));
    let temporary = target.with_file_name(name);
    let written = (|| {
        let mut file = fs::File::create(&temporary)?;
        file.write_all(yaml::dump(&in_order(metadata)).as_bytes())?;
        // Set rather than created with: the umask would cut it; the film beside it is readable too.
        fs::set_permissions(&temporary, fs::Permissions::from_mode(0o644))?;
        fs::rename(&temporary, target)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    written
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collection::tests::scratch;

    /// A sidecar as `reel check` writes it.
    const MEASURED: &str = "\
reel: 1
file:
  size: 1354714098
  mtime: '2026-12-22T15:24:20Z'
facts:
  at: '2026-12-23T10:00:01Z'
  version: 1
  tool: reel 0.1.0
  duration: 4663
  codec: h264
  width: 1280
  height: 720
  audio: 1
  subtitles: 0
  chapters: 0
health:
  at: '2026-12-23T10:00:00Z'
  version: 2
  tool: reel 0.1.0
  level: quick
history:
- at: '2026-12-23T10:00:00Z'
  did: check
  level: quick
";
    const BROKEN_BYTES: &[u8] = b"reel: 1\norigin: \xff\xfe\n";

    fn facts() -> Facts {
        Facts {
            size: 1354714098,
            mtime: "2026-12-22T15:24:20Z".to_string(),
        }
    }

    fn data(text: &str) -> Value {
        yaml::load(text).unwrap()
    }

    fn film(root: &Path, sidecar: Option<&[u8]>) -> PathBuf {
        let video = root.join("film.mp4");
        fs::write(&video, "").unwrap();
        if let Some(bytes) = sidecar {
            fs::write(path_for(&video), bytes).unwrap();
        }
        video
    }

    fn trouble(looked: Looked) -> Trouble {
        match looked {
            Looked::Empty { trouble, .. } => trouble,
            Looked::Found { .. } => panic!("expected trouble, found a sidecar"),
        }
    }

    #[test]
    fn the_sidecar_keeps_the_full_video_name() {
        assert_eq!(
            path_for(Path::new("a/film.mp4")),
            PathBuf::from("a/film.mp4.reel")
        );
    }

    #[test]
    fn a_timestamp_has_no_fraction_and_ends_in_z() {
        let moment = DateTime::parse_from_rfc3339("2026-12-22T15:29:30.987+00:00").unwrap();

        assert_eq!(as_timestamp(moment.into()), "2026-12-22T15:29:30Z");
    }

    #[test]
    fn measurements_put_in_the_order_check_takes_them_are_written_in_the_order_of_the_format() {
        let target = scratch("measured").join("film.mp4.reel");
        let mut sidecar = initial_metadata();
        let measured = data(MEASURED);

        put(
            &mut sidecar,
            &facts(),
            HEALTH,
            measured.get(HEALTH).unwrap().clone(),
        );
        put(
            &mut sidecar,
            &facts(),
            FACTS,
            measured.get(FACTS).unwrap().clone(),
        );
        write(&target, &sidecar).unwrap();

        assert_eq!(fs::read_to_string(&target).unwrap(), MEASURED);
    }

    #[test]
    fn a_changed_film_takes_its_new_size_and_drops_what_was_measured_about_the_old_one() {
        let mut sidecar = data(&format!("{MEASURED}chapters:\n  how: copy\nnotes: mine\n"));
        let changed = Facts { size: 7, ..facts() };

        put(&mut sidecar, &changed, FACTS, data("version: 1\n"));

        assert_eq!(sidecar.get(FILE), Some(&file_entry(&changed)));
        assert_eq!(sidecar.get(FACTS), Some(&data("version: 1\n")));
        assert_eq!(sidecar.get(HEALTH), None);
        for kept in ["chapters", "notes", HISTORY] {
            assert!(sidecar.get(kept).is_some(), "{kept}");
        }
    }

    #[test]
    fn every_health_entry_leaves_a_line_in_the_history_and_only_the_last_ten_stay() {
        let mut sidecar = initial_metadata();
        for at in 0..12 {
            let entry = data(&format!(
                "at: '{at}'\nversion: 2\nlevel: deep\nerror: bent\nmessages: []\n"
            ));
            put(&mut sidecar, &facts(), HEALTH, entry);
        }
        put(&mut sidecar, &facts(), FACTS, data("at: x\n"));

        let Some(Value::Seq(lines)) = sidecar.get(HISTORY) else {
            panic!("no history");
        };
        assert_eq!(lines.len(), 10);
        assert_eq!(
            lines[9],
            data("at: '11'\ndid: check\nlevel: deep\nerror: bent\n")
        );
        assert_eq!(lines[0].get("at"), Some(&Value::Str("2".into())));
    }

    #[test]
    fn a_written_sidecar_is_readable_by_everybody_and_leaves_no_temporary() {
        let folder = scratch("mode");
        let target = folder.join("film.mp4.reel");

        write(&target, &initial_metadata()).unwrap();

        let mode = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o644);
        assert_eq!(fs::read_to_string(&target).unwrap(), "reel: 1\n");
        assert_eq!(fs::read_dir(&folder).unwrap().count(), 1);
    }

    #[test]
    fn a_failed_write_leaves_the_old_sidecar_and_no_temporary() {
        let folder = scratch("failed_write");
        let target = folder.join("film.mp4.reel");
        fs::write(&target, "reel: 1\n").unwrap();
        // A directory where the sidecar's temporary would go makes the write fail.
        let blocker = folder.join(format!(".film.mp4.reel.{}.tmp", std::process::id()));
        fs::create_dir(&blocker).unwrap();

        assert!(write(&target, &initial_metadata()).is_err());
        assert_eq!(fs::read_to_string(&target).unwrap(), "reel: 1\n");
        assert!(blocker.is_dir());
    }

    #[test]
    fn a_film_without_sidecar_is_missing() {
        let video = film(&scratch("missing"), None);

        assert_eq!(trouble(look_at(&video)), Trouble::Missing);
    }

    #[test]
    fn a_file_named_after_the_film_with_another_ending_is_not_read() {
        let root = scratch("other_ending");
        let video = film(&root, None);
        fs::write(root.join("film.mp4.yaml"), "schema: 1\n").unwrap();

        assert_eq!(trouble(look_at(&video)), Trouble::Missing);
    }

    #[test]
    fn a_sidecar_that_cannot_be_read_is_unreadable() {
        let root = scratch("unreadable");
        let video = film(&root, None);
        fs::create_dir(path_for(&video)).unwrap();

        assert_eq!(trouble(look_at(&video)), Trouble::Unreadable);
    }

    #[test]
    fn bytes_that_are_not_utf8_are_a_broken_file_and_not_a_dead_run() {
        let video = film(&scratch("not_utf8"), Some(BROKEN_BYTES));

        assert_eq!(trouble(look_at(&video)), Trouble::Broken);
    }

    #[test]
    fn a_missing_sidecar_stays_an_io_error() {
        let result = read(&scratch("read_missing").join("nothing.reel"));

        assert!(matches!(result, Err(ReadError::Io(_))));
    }

    #[test]
    fn a_byte_order_mark_is_not_a_broken_file() {
        let video = film(&scratch("bom"), Some(b"\xef\xbb\xbfreel: 1\n"));

        assert!(
            matches!(look_at(&video), Looked::Found { data, .. } if data == initial_metadata())
        );
    }

    #[test]
    fn a_sidecar_that_is_not_a_mapping_is_broken() {
        let video = film(&scratch("not_mapping"), Some(b"- reel\n"));

        assert_eq!(
            look_at(&video),
            Looked::Empty {
                trouble: Trouble::Broken,
                why: "not a mapping".to_string()
            }
        );
    }

    #[test]
    fn a_block_that_is_not_a_mapping_or_a_history_that_is_not_a_list_is_broken() {
        let video = film(
            &scratch("block_not_mapping"),
            Some(b"reel: 1\nfile: 3\nhealth: yes\nhistory: {}\n"),
        );

        assert_eq!(
            look_at(&video),
            Looked::Empty {
                trouble: Trouble::Broken,
                why: "file is not a mapping; health is not a mapping; history is not a list"
                    .to_string()
            }
        );
    }

    #[test]
    fn a_newer_format_is_left_to_a_newer_reel() {
        let video = film(&scratch("newer"), Some(b"reel: 2\nfacts: 1\n"));

        assert_eq!(
            look_at(&video),
            Looked::Empty {
                trouble: Trouble::Newer,
                why: NEWER.to_string()
            }
        );
    }

    #[test]
    fn a_sidecar_without_a_format_or_with_one_no_reel_writes_is_broken() {
        for (text, why) in [
            ("file: {}\n", "no reel key"),
            ("reel: 0\n", "unknown format 0"),
            ("reel: two\n", "unknown format 'two'"),
        ] {
            let video = film(&scratch("no_format"), Some(text.as_bytes()));

            assert_eq!(
                look_at(&video),
                Looked::Empty {
                    trouble: Trouble::Broken,
                    why: why.to_string()
                },
                "{text}"
            );
        }
    }

    #[test]
    fn a_broken_sidecar_set_aside_makes_room_for_a_new_one() {
        let target = scratch("set_aside").join("film.mp4.reel");
        fs::write(&target, "- old\n").unwrap();
        fs::write(broken_path(&target), "- older\n").unwrap();

        set_aside(&target).unwrap();

        assert!(!target.exists());
        assert_eq!(
            fs::read_to_string(target.with_file_name("film.mp4.reel.broken")).unwrap(),
            "- old\n"
        );
    }

    #[test]
    fn unknown_keys_are_named_at_the_top_and_inside_the_blocks_reel_knows() {
        let text = "reel: 1\nfile:\n  size: 1\n  bought: 2020\nhealth:\n  version: 2\n  \
                    mine: [1]\nchapters:\n  how: copy\nhistory: []\norigin: Blu-ray\n";

        assert_eq!(
            unknown_keys(&data(text)),
            ["origin", "file.bought", "health.mine"]
        );
        assert!(unknown_keys(&data(MEASURED)).is_empty());
    }

    #[test]
    fn a_film_gone_after_the_walk_has_vanished() {
        let root = scratch("vanished");
        let video = film(&root, Some(b"reel: 1\n"));
        fs::remove_file(&video).unwrap();

        assert_eq!(trouble(look_at(&video)), Trouble::Vanished);
    }

    #[test]
    fn a_good_sidecar_comes_with_the_facts_of_the_film() {
        let video = film(&scratch("found"), Some(b"reel: 1\nnotes: mine\n"));

        let Looked::Found { data, facts } = look_at(&video) else {
            panic!("expected a sidecar");
        };
        assert_eq!(data.get("notes"), Some(&Value::Str("mine".into())));
        assert_eq!(facts.size, 0);
    }

    #[test]
    fn keys_this_version_does_not_know_survive_a_write_behind_the_known_ones() {
        let target = scratch("foreign_keys").join("film.mp4.reel");
        let original = "origin: Blu-ray\nreel: 1\nhealth:\n  version: 2\n  mine: [1, 2]\n\
                        rating: 4.5\nfile:\n  size: 1\n  checksum: abc\n";
        fs::write(&target, original).unwrap();

        let data = contents(&target).unwrap();
        write(&target, &data).unwrap();

        assert_eq!(
            fs::read_to_string(&target).unwrap(),
            "reel: 1\nfile:\n  size: 1\n  checksum: abc\nhealth:\n  version: 2\n  mine:\n  - 1\n  \
             - 2\norigin: Blu-ray\nrating: 4.5\n"
        );
    }

    #[test]
    fn a_film_is_gone_only_when_its_folder_answers_without_it() {
        let root = scratch("gone");
        let video = film(&root, Some(b"reel: 1\n"));
        let target = path_for(&video);

        assert!(!film_is_gone(&target));
        fs::remove_file(&video).unwrap();
        assert!(film_is_gone(&target));
        assert!(!film_is_gone(&root.join("nowhere/film.mp4.reel")));
    }

    #[test]
    fn a_film_block_describes_the_file_only_with_size_and_mtime_equal() {
        let entry = data("size: 1354714098\nmtime: '2026-12-22T15:24:20Z'\n");
        assert!(describes_file(&entry, &facts()));

        let other_size = data("size: 1\nmtime: '2026-12-22T15:24:20Z'\n");
        assert!(!describes_file(&other_size, &facts()));
        // Unquoted, the loader reads a timestamp, which is never equal to the string.
        let unquoted = data("size: 1354714098\nmtime: 2026-12-22T15:24:20Z\n");
        assert!(!describes_file(&unquoted, &facts()));
        assert!(!describes_file(&data("{}"), &facts()));
    }

    #[test]
    fn why_it_says_nothing_names_each_reason() {
        let measured = data(MEASURED);
        assert_eq!(why_it_says_nothing(&measured, HEALTH, 2, &facts()), None);
        assert_eq!(
            why_it_says_nothing(&data("reel: 1\nhealth: {}\n"), HEALTH, 2, &facts()),
            Some("no health entry yet".to_string())
        );
        assert_eq!(
            why_it_says_nothing(&data("reel: 1\n"), FACTS, 1, &facts()),
            Some("no facts entry yet".to_string())
        );
        assert_eq!(
            why_it_says_nothing(&measured, HEALTH, 3, &facts()),
            Some("health is from an older check".to_string())
        );
        let changed = Facts { size: 1, ..facts() };
        assert_eq!(
            why_it_says_nothing(&measured, FACTS, 1, &changed),
            Some("facts describes a different file".to_string())
        );
        // changed since an older check: that the film changed says more
        assert_eq!(
            why_it_says_nothing(&measured, HEALTH, 3, &changed),
            Some("health describes a different file".to_string())
        );
        let mut without_film = measured.clone();
        without_film.remove(FILE);
        assert_eq!(
            why_it_says_nothing(&without_film, FACTS, 1, &facts()),
            Some("facts describes a different file".to_string())
        );
    }

    #[test]
    fn a_recorded_failure_is_not_current() {
        let measured = data(MEASURED);
        assert!(is_current(&measured, &facts(), HEALTH, 2));
        assert!(!is_current(&measured, &facts(), HEALTH, 3));

        let failed = MEASURED.replacen("  level: quick\n", "  level: quick\n  error: bent\n", 1);
        assert!(!is_current(&data(&failed), &facts(), HEALTH, 2));
    }
}

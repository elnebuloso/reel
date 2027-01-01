//! Changing an original so that the change can be taken back byte for byte: the bytes it
//! overwrites, the length it had and its checksum are written down before the first byte moves.
//! Every change keeps its way back in the sidecar's list `undo`; `reel undo FILE` takes the last
//! one back, `reel undo --forget FILE` gives them all up.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::ops::Range;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

use chrono::DateTime;

use crate::check::{self, Films, Stopped};
use crate::output::{Exit, Level, Mark, Output, Summary, counted, quoted};
use crate::sidecar::{self, FACTS, FILE, HEALTH, UNDO};
use crate::yaml::Value;
use crate::{chapters, checksum, cli, config, repair};

/// A change to a film, as writes in the order they are made. A write at or past `length`
/// appends; every write must leave a film a player reads, so a run that dies between two
/// leaves one behind.
#[derive(Clone, Debug, PartialEq)]
pub struct Change {
    pub length: u64,
    pub steps: Vec<(u64, Vec<u8>)>,
}

/// What it takes to put the film back as it was: written to the sidecar before the change.
#[derive(Clone, Debug, PartialEq)]
pub struct Undo {
    pub length: u64,
    /// The film's mtime before, as `film.mtime` has it.
    pub mtime: String,
    /// Every stretch below `length` that any step overwrites, with the bytes it held.
    pub bytes: Vec<(u64, Vec<u8>)>,
    /// The checksum of the whole film before, `checksum::ALGORITHM`.
    pub checksum: String,
}

/// The stretches of the film below `length` that the steps overwrite, merged.
fn overwritten(change: &Change) -> Vec<Range<u64>> {
    let mut ranges: Vec<Range<u64>> = change
        .steps
        .iter()
        .filter(|(at, _)| *at < change.length)
        .map(|(at, bytes)| *at..(at + bytes.len() as u64).min(change.length))
        .collect();
    ranges.sort_by_key(|range| range.start);
    let mut merged: Vec<Range<u64>> = Vec::new();
    for range in ranges {
        match merged.last_mut() {
            Some(last) if range.start <= last.end => last.end = last.end.max(range.end),
            _ => merged.push(range),
        }
    }
    merged
}

/// The way back from `change`, read from the film as it lies now.
pub fn prepare(video: &Path, change: &Change, checksum: String, mtime: String) -> io::Result<Undo> {
    let file = File::open(video)?;
    let mut bytes = Vec::new();
    for range in overwritten(change) {
        let mut was = vec![0; (range.end - range.start) as usize];
        file.read_exact_at(&mut was, range.start)?;
        bytes.push((range.start, was));
    }
    Ok(Undo {
        length: change.length,
        mtime,
        bytes,
        checksum,
    })
}

/// Makes the change, each step on the disk before the next one starts.
pub fn apply(video: &Path, change: &Change) -> io::Result<()> {
    let file = OpenOptions::new().write(true).open(video)?;
    for (at, bytes) in &change.steps {
        file.write_all_at(bytes, *at)?;
        file.sync_data()?;
    }
    Ok(())
}

/// Puts the film back as `undo` found it, from the end state of the change or from any step
/// in between, mtime included. `Ok(false)`: the film is back, but its checksum is not the one
/// written down.
pub fn restore(video: &Path, undo: &Undo) -> io::Result<bool> {
    let file = OpenOptions::new().write(true).open(video)?;
    for (at, was) in &undo.bytes {
        file.write_all_at(was, *at)?;
    }
    file.set_len(undo.length)?;
    file.sync_all()?;
    drop(file);
    // Only once the written handle is closed: an SMB server stamps the time of the last write
    // when it gets the data, and set before that, the old mtime was measured to be overwritten
    // on a share – the film back byte for byte, yet taken for changed.
    if let Ok(moment) = DateTime::parse_from_rfc3339(&undo.mtime) {
        File::open(video)?.set_modified(SystemTime::from(moment))?;
    }
    Ok(checksum::of(video)? == undo.checksum)
}

/// The checksum the film would have with `undo` applied, and the one it has, from one read.
pub fn checksums(video: &Path, undo: &Undo) -> io::Result<(String, String)> {
    checksum::of_both(video, undo.length, &undo.bytes)
}

/// The kinds of change that keep a way back, as their blocks and `did` name them.
const KINDS: [&str; 2] = [chapters::BLOCK, repair::BLOCK];

fn key(name: &str) -> Value {
    Value::Str(name.to_string())
}

fn text(value: Option<&Value>) -> &str {
    match value {
        Some(Value::Str(text)) => text,
        _ => "",
    }
}

/// A way back for the list in the sidecar: what reel did, when, and `entry`'s fields.
pub fn way(did: &str, entry: Value) -> Value {
    let mut pairs = vec![
        (key("did"), Value::Str(did.into())),
        (key("at"), Value::Str(sidecar::now())),
    ];
    if let Value::Map(fields) = entry {
        pairs.extend(fields);
    }
    Value::Map(pairs)
}

/// Every way back the sidecar keeps, oldest first: the last one is the last change. A reel
/// before the list kept one per kind as `chapters.undo` or `repair.undo`; such a one takes its
/// place by the block's `at`, behind the ways of the same second.
pub fn ways_back(data: &Value) -> Vec<Value> {
    let mut ways = match data.get(UNDO) {
        Some(Value::Seq(ways)) => ways.clone(),
        _ => Vec::new(),
    };
    for kind in KINDS {
        let Some(block) = data.get(kind) else {
            continue;
        };
        let Some(entry) = block.get("undo") else {
            continue;
        };
        let at = text(block.get("at"));
        let mut way = way(kind, entry.clone());
        way.set("at", Value::Str(at.into()));
        let place = ways
            .iter()
            .position(|way| text(way.get("at")) > at)
            .unwrap_or(ways.len());
        ways.insert(place, way);
    }
    ways
}

/// Puts `ways` into the sidecar as its list, and takes the old places in the blocks out.
pub fn keep(data: &mut Value, ways: Vec<Value>) {
    for kind in KINDS {
        if let Some(mut block) = data.get(kind).cloned()
            && block.get("undo").is_some()
        {
            block.remove("undo");
            data.set(kind, block);
        }
    }
    if ways.is_empty() {
        data.remove(UNDO);
    } else {
        data.set(UNDO, Value::Seq(ways));
    }
}

/// Adds the way back from a change about to be made, as the last one.
pub fn push(data: &mut Value, way: Value) {
    let mut ways = ways_back(data);
    ways.push(way);
    keep(data, ways);
}

/// Takes the last way back out again, after its change was put back before it was finished.
pub fn pop(data: &mut Value) {
    let mut ways = ways_back(data);
    ways.pop();
    keep(data, ways);
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(text.get(at..at + 2)?, 16).ok())
        .collect()
}

impl Undo {
    /// The `undo` entry of a `chapters` or `repair` block.
    pub fn entry(&self) -> Value {
        let key = |name: &str| Value::Str(name.to_string());
        let bytes = self
            .bytes
            .iter()
            .map(|(at, was)| {
                Value::Map(vec![
                    (key("offset"), Value::Int(*at as i64)),
                    (key("was"), Value::Str(hex(was))),
                ])
            })
            .collect();
        Value::Map(vec![
            (key("length"), Value::Int(self.length as i64)),
            (key("mtime"), Value::Str(self.mtime.clone())),
            (
                key("checksum"),
                Value::Map(vec![
                    (key("algorithm"), Value::Str(checksum::ALGORITHM.into())),
                    (key("value"), Value::Str(self.checksum.clone())),
                ]),
            ),
            (key("bytes"), Value::Seq(bytes)),
        ])
    }

    /// The way back an `undo` entry describes, or `None` where it is not one this reel can take.
    pub fn from_entry(entry: &Value) -> Option<Undo> {
        let number = |value: Option<&Value>| match value {
            Some(Value::Int(number)) => u64::try_from(*number).ok(),
            _ => None,
        };
        let text = |value: Option<&Value>| match value {
            Some(Value::Str(text)) => Some(text.clone()),
            _ => None,
        };
        let sum = entry.get("checksum")?;
        if sum.get("algorithm") != Some(&Value::Str(checksum::ALGORITHM.into())) {
            return None;
        }
        let Some(Value::Seq(stretches)) = entry.get("bytes") else {
            return None;
        };
        let bytes = stretches
            .iter()
            .map(|stretch| {
                let at = number(stretch.get("offset"))?;
                Some((at, unhex(&text(stretch.get("was"))?)?))
            })
            .collect::<Option<_>>()?;
        Some(Undo {
            length: number(entry.get("length"))?,
            mtime: text(entry.get("mtime"))?,
            bytes,
            checksum: text(sum.get("value"))?,
        })
    }
}

/// How the last way back went, where it led somewhere.
enum Back {
    /// The film is as it was before the change; its checksum from then.
    Restored(String),
    /// The change never reached the film, or already went: the way back is dropped, the film is
    /// left as it is. Why, for the person.
    Already(String),
}

/// What a way back is about, as a person reads it: `the chapters of 2026-12-23T01:13:25Z`.
fn named(way: &Value) -> String {
    format!("the {} of {}", text(way.get("did")), text(way.get("at")))
}

pub fn run(args: &cli::Undo, output: &Output) -> Exit {
    let video = &args.path;
    let shown = video.display().to_string();
    if !sidecar::path_for(video).exists() {
        let why = "reel has not changed this video file: it has no sidecar";
        return refused(output, &shown, why);
    }
    let mut films = Films::new(Path::new(""), false, args.dry_run, output);
    let data = match films.take(video) {
        Ok(Some((data, _))) => data,
        Ok(None) => return Exit::Failed,
        Err(Stopped(why)) => return refused(output, &shown, &why),
    };
    let done = if args.forget {
        forget(video, &shown, &data, args.dry_run, output)
    } else {
        take_back(video, &shown, &data, args.dry_run, output)
    };
    done.unwrap_or_else(|why| refused(output, &shown, &why))
}

fn refused(output: &Output, shown: &str, why: &str) -> Exit {
    output.log(Level::Error, Mark::Broken, &format!("{shown}  {why}"));
    Exit::Failed
}

fn take_back(
    video: &Path,
    shown: &str,
    data: &Value,
    dry_run: bool,
    output: &Output,
) -> Result<Exit, String> {
    let mut ways = ways_back(data);
    let last = ways.pop().ok_or(
        "no way back: reel keeps none for this video file – it changed nothing, or every change was \
         taken back or given up",
    )?;
    let kind = text(last.get("did")).to_string();
    let doing = if dry_run {
        "would take back"
    } else {
        "takes back"
    };
    let mut said = format!("{shown}  {doing} {}", named(&last));
    if kind == repair::BLOCK {
        said.push_str(&format!(
            " · the old original comes back from {}",
            text(last.get("original"))
        ));
    }
    output.log(Level::Info, Mark::Changing, &said);
    let back = match kind.as_str() {
        chapters::BLOCK => chapters_back(video, &last, dry_run),
        repair::BLOCK => repair_back(video, data, &last, dry_run),
        other => Err(format!(
            "a way back from {other} this reel does not know – update reel"
        )),
    }
    .map_err(|why| format!("no way back: {why}"))?;

    let target = sidecar::path_for(video);
    if !dry_run {
        let mut data = sidecar::contents(&target).map_err(|(_, why)| why)?;
        let mut now = ways_back(&data);
        if now.last() == Some(&last) {
            now.pop();
        }
        if !now.iter().any(|way| text(way.get("did")) == kind) {
            data.remove(&kind);
        }
        keep(&mut data, now);
        if let Back::Restored(sum) = &back {
            let facts = sidecar::video_facts(video).map_err(|error| error.to_string())?;
            let mut film = sidecar::file_entry(&facts);
            film.set("checksum", check::checksum_entry(sum.clone()));
            data.set(FILE, film);
            if kind == repair::BLOCK {
                // what was measured belonged to the repaired film; the old one's is not kept
                data.remove(FACTS);
                data.remove(HEALTH);
            } else if data.get(FACTS).is_some() {
                data.set(FACTS, check::read_out(video));
            }
            let line = Value::Map(vec![
                (key("at"), Value::Str(sidecar::now())),
                (key("undid"), Value::Str(kind.clone())),
            ]);
            sidecar::remember(&mut data, &line, "undo");
        }
        sidecar::write(&target, &data).map_err(|error| error.to_string())?;
    }

    let row = match &back {
        Back::Restored(_) => {
            if !dry_run {
                let said = format!("{shown}  byte for byte as before {}", named(&last));
                output.log(Level::Info, Mark::Healthy, &said);
            }
            if dry_run {
                "changes to take back"
            } else {
                "changes taken back"
            }
        }
        Back::Already(why) => {
            output.log(Level::Info, Mark::Skipped, &format!("{shown}  {why}"));
            "ways back that led nowhere"
        }
    };
    let file = quoted(&video.display().to_string());
    let next = match &back {
        _ if dry_run => Some(format!("reel undo {file}  (to do it)")),
        Back::Restored(_) if kind == repair::BLOCK => {
            output.log(
                Level::Warning,
                Mark::Waiting,
                &format!(
                    "{shown}  facts and health went with the repaired video file – reel check measures \
                     it anew, and its old finding comes back"
                ),
            );
            let folder = video
                .parent()
                .filter(|folder| !folder.as_os_str().is_empty());
            let folder = quoted(&folder.unwrap_or(Path::new(".")).display().to_string());
            Some(format!(
                "reel check {folder}  (measures the video file anew)"
            ))
        }
        _ => ways
            .last()
            .map(|before| format!("reel undo {file}  (takes back {} as well)", named(before))),
    };
    let name = video.file_name().unwrap_or_default().to_string_lossy();
    let summary = Summary {
        headline: format!("Looked at the last change to {name}"),
        rows: vec![
            (Mark::Changing, row.into(), 1),
            (Mark::Skipped, "ways back left".into(), ways.len()),
        ],
        next,
    };
    output.summary(&summary, false);
    Ok(Exit::Quiet)
}

/// The film as it was before its chapters, once its bytes say the way back leads there: from
/// the end of the change or from any step in between, as `undo.bytes` covers each.
fn chapters_back(video: &Path, way: &Value, dry_run: bool) -> Result<Back, String> {
    let undo = Undo::from_entry(way).ok_or("a way back this reel cannot read")?;
    let (before, _) = checksums(video, &undo).map_err(|error| error.to_string())?;
    if before != undo.checksum {
        return Err(
            "the video file changed since reel wrote its chapters – the way back would not lead to the \
             video file from before; reel undo --forget gives it up"
                .into(),
        );
    }
    if !dry_run && !restore(video, &undo).map_err(|error| error.to_string())? {
        return Err("put back, but its checksum is not the one from before".into());
    }
    Ok(Back::Restored(undo.checksum))
}

/// Whether a way back names an old original where reel keeps them, and nothing outside.
fn below_originals(original: &Path) -> bool {
    original.starts_with(Path::new(config::FOLDER).join(repair::ORIGINALS))
        && original
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
}

/// The old original back in the film's place, once it and the film are what the sidecar says.
fn repair_back(video: &Path, data: &Value, way: &Value, dry_run: bool) -> Result<Back, String> {
    let io = |error: io::Error| error.to_string();
    let original = Path::new(text(way.get("original")));
    let sum = text(way.get("checksum").and_then(|sum| sum.get("value")));
    let algorithm = way.get("checksum").and_then(|sum| sum.get("algorithm"));
    if sum.is_empty() || algorithm != Some(&key(checksum::ALGORITHM)) {
        return Err("a way back this reel cannot read".into());
    }
    if !below_originals(original) {
        return Err(format!(
            "it names {}, which is no old original of reel",
            original.display()
        ));
    }
    let root = config::find_root(video)
        .map_err(io)?
        .ok_or(format!("no {} above the video file", config::FOLDER))?;
    let kept = root.join(original);
    let film = fs::metadata(video).map_err(io)?;
    match fs::metadata(&kept) {
        Err(_) => {
            // reel stopped before the old original got its second name, or after it came back
            if checksum::of(video).map_err(io)? == sum {
                return Ok(Back::Already(
                    "the video file is the one from before the repair already".into(),
                ));
            }
            return Err(format!(
                "the old original is gone from {} – the way back was given up",
                original.display()
            ));
        }
        Ok(old) if old.dev() == film.dev() && old.ino() == film.ino() => {
            // reel stopped between the second name and the swap: only the name goes
            if !dry_run {
                fs::remove_file(&kept).map_err(io)?;
            }
            return Ok(Back::Already(
                "reel stopped before the repaired video file took its place – the video file is the one from \
                 before the repair"
                    .into(),
            ));
        }
        Ok(_) => {}
    }
    let facts = sidecar::video_facts(video).map_err(io)?;
    if !data
        .get(FILE)
        .is_some_and(|film| sidecar::describes_file(film, &facts))
    {
        return Err(
            "the video file changed since reel repaired it – the old original would throw that away; \
             reel undo --forget gives the way back up"
                .into(),
        );
    }
    if checksum::of(&kept).map_err(io)? != sum {
        return Err(format!(
            "the old original in {} is not the one reel kept, its checksum differs",
            original.display()
        ));
    }
    if !dry_run {
        fs::rename(&kept, video).map_err(io)?;
    }
    Ok(Back::Restored(sum.to_string()))
}

/// Gives up every way back: the one before the last leads only through the last.
fn forget(
    video: &Path,
    shown: &str,
    data: &Value,
    dry_run: bool,
    output: &Output,
) -> Result<Exit, String> {
    let ways = ways_back(data);
    if ways.is_empty() {
        let said = format!("{shown}  no way back to give up");
        output.log(Level::Info, Mark::Healthy, &said);
        return Ok(Exit::Quiet);
    }
    let root = config::find_root(video).ok().flatten();
    let originals: Vec<PathBuf> = ways
        .iter()
        .filter(|way| text(way.get("did")) == repair::BLOCK)
        .map(|way| PathBuf::from(text(way.get("original"))))
        .filter(|original| below_originals(original))
        .filter_map(|original| Some(root.as_ref()?.join(original)))
        .filter(|kept| kept.exists())
        .collect();
    let list: Vec<String> = ways.iter().map(named).collect();
    let (giving, deleting) = if dry_run {
        ("would give up", "would delete")
    } else {
        ("gives up", "deletes")
    };
    let said = format!(
        "{shown}  {giving} {}: {}",
        counted(ways.len(), "way back", "ways back"),
        list.join(", ")
    );
    output.log(Level::Info, Mark::Changing, &said);
    for kept in &originals {
        let size = fs::metadata(kept).map_or(0, |meta| meta.len());
        let below = kept.strip_prefix(root.as_deref().unwrap_or(Path::new("")));
        let said = format!(
            "{shown}  {deleting} the old original {} ({:.1} GB)",
            below.unwrap_or(kept).display(),
            size as f64 / 1e9
        );
        output.log(Level::Info, Mark::Changing, &said);
    }
    if !dry_run {
        for kept in &originals {
            fs::remove_file(kept).map_err(|error| format!("{}: {error}", kept.display()))?;
        }
        let target = sidecar::path_for(video);
        let mut data = sidecar::contents(&target).map_err(|(_, why)| why)?;
        keep(&mut data, Vec::new());
        sidecar::write(&target, &data).map_err(|error| error.to_string())?;
    }
    let file = quoted(&video.display().to_string());
    let name = video.file_name().unwrap_or_default().to_string_lossy();
    let (given, deleted) = if dry_run {
        ("ways back to give up", "old originals to delete")
    } else {
        ("ways back given up", "old originals deleted")
    };
    let summary = Summary {
        headline: format!("Looked at the ways back of {name}"),
        rows: vec![
            (Mark::Changing, given.into(), ways.len()),
            (Mark::Changing, deleted.into(), originals.len()),
        ],
        next: dry_run.then(|| format!("reel undo --forget {file}  (to do it)")),
    };
    output.summary(&summary, false);
    Ok(Exit::Quiet)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collection::tests::scratch;
    use crate::yaml::{dump, load};

    #[test]
    fn a_change_is_taken_back_from_its_end_and_from_every_step_on_the_way() {
        let root = scratch("undo_every_step");
        let film = root.join("video file");
        let original: Vec<u8> = (0..=255u8).cycle().take(1000).collect();
        let change = Change {
            length: 1000,
            steps: vec![
                (1000, b"tail".to_vec()),
                (10, vec![0; 16]),
                (998, b"abcd".to_vec()),
                (14, b"over".to_vec()),
            ],
        };
        let mtime = "2026-12-22T15:24:20Z".to_string();
        let sum = format!("{:032x}", xxhash_rust::xxh3::xxh3_128(&original));
        for steps in 0..=change.steps.len() {
            fs::write(&film, &original).unwrap();
            let undo = prepare(&film, &change, sum.clone(), mtime.clone()).unwrap();
            // a write reaching past the end keeps only what lay below it
            assert_eq!(
                undo.bytes,
                [(10, original[10..26].to_vec()), (998, vec![230, 231])]
            );
            let partial = Change {
                length: 1000,
                steps: change.steps[..steps].to_vec(),
            };
            apply(&film, &partial).unwrap();
            assert_eq!(
                checksums(&film, &undo).unwrap().0,
                sum,
                "after {steps} steps"
            );

            assert!(restore(&film, &undo).unwrap(), "after {steps} steps");
            assert_eq!(fs::read(&film).unwrap(), original);
            let back = crate::sidecar::video_facts(&film).unwrap();
            assert_eq!(back.mtime, mtime);
        }

        let undo = prepare(&film, &change, "0".repeat(32), mtime).unwrap();
        assert!(!restore(&film, &undo).unwrap(), "another checksum is told");
    }

    #[test]
    fn the_way_back_reads_back_as_it_was_written() {
        let undo = Undo {
            length: 1_354_714_098,
            mtime: "2026-12-22T15:24:20Z".into(),
            bytes: vec![(24, vec![0x00, 0x24, 0x9a, 0x39, b'm', b'o', b'o', b'v'])],
            checksum: "0123456789abcdef0123456789abcdef".into(),
        };
        let text = dump(&undo.entry());
        assert_eq!(
            text,
            "length: 1354714098\nmtime: '2026-12-22T15:24:20Z'\nchecksum:\n  algorithm: \
             xxh3-128\n  value: 0123456789abcdef0123456789abcdef\nbytes:\n- offset: 24\n  was: \
             00249a396d6f6f76\n"
        );
        assert_eq!(Undo::from_entry(&load(&text).unwrap()), Some(undo));
        for broken in [
            "length: 1\n",
            "length: -1\nmtime: x\nchecksum: {}\nbytes: []\n",
        ] {
            assert_eq!(Undo::from_entry(&load(broken).unwrap()), None);
        }
        assert_eq!(unhex("0g"), None);
        assert_eq!(unhex("abc"), None);
    }

    fn sum_of(bytes: &[u8]) -> String {
        format!("{:032x}", xxhash_rust::xxh3::xxh3_128(bytes))
    }

    fn quiet() -> Output {
        Output::new(false, true, crate::output::Color::Never)
    }

    fn undo(video: &Path, forget: bool, dry_run: bool) -> Exit {
        let args = cli::Undo {
            path: video.to_path_buf(),
            forget,
            dry_run,
            talk: cli::Talk {
                verbose: false,
                quiet: true,
            },
        };
        run(&args, &quiet())
    }

    /// `Film/a.mp4` below a collection with `.reel/`, holding `bytes`, and a sidecar whose `file`
    /// describes it and that keeps `ways`.
    fn film_with(test: &str, bytes: &[u8], ways: Vec<Value>) -> PathBuf {
        let root = scratch(test);
        fs::create_dir_all(root.join(".reel/originals/Film")).unwrap();
        fs::create_dir(root.join("Film")).unwrap();
        let video = root.join("Film/a.mp4");
        fs::write(&video, bytes).unwrap();
        let mut data = sidecar::initial_metadata();
        let facts = sidecar::video_facts(&video).unwrap();
        data.set(FILE, sidecar::file_entry(&facts));
        data.set(HEALTH, load("level: structure\n").unwrap());
        keep(&mut data, ways);
        sidecar::write(&sidecar::path_for(&video), &data).unwrap();
        video
    }

    fn data_of(video: &Path) -> Value {
        sidecar::read(&sidecar::path_for(video)).unwrap()
    }

    fn repair_way(original: &str, bytes: &[u8]) -> Value {
        let entry = format!(
            "original: {original}\nchecksum:\n  algorithm: xxh3-128\n  value: {}\n",
            sum_of(bytes)
        );
        way(repair::BLOCK, load(&entry).unwrap())
    }

    #[test]
    fn a_way_back_kept_in_its_block_by_an_older_reel_takes_its_place_by_time() {
        let mut data = load(
            "reel: 1\nchapters:\n  at: '2026-12-23T02:00:00Z'\n  marks: 2\n  undo:\n    length: \
             1\nundo:\n- did: repair\n  at: '2026-12-23T01:00:00Z'\n- did: repair\n  at: \
             '2026-12-23T03:00:00Z'\n",
        )
        .unwrap();
        let ways = ways_back(&data);
        let order: Vec<(&str, &str)> = ways
            .iter()
            .map(|way| (text(way.get("did")), text(way.get("at"))))
            .collect();
        assert_eq!(
            order,
            [
                ("repair", "2026-12-23T01:00:00Z"),
                ("chapters", "2026-12-23T02:00:00Z"),
                ("repair", "2026-12-23T03:00:00Z"),
            ]
        );
        assert_eq!(ways[1].get("length"), Some(&Value::Int(1)));

        keep(&mut data, ways.clone());
        assert_eq!(data.get("chapters").unwrap().get("undo"), None);
        assert_eq!(
            data.get("chapters").unwrap().get("marks"),
            Some(&Value::Int(2))
        );
        assert_eq!(ways_back(&data), ways, "nothing counted twice");
        keep(&mut data, Vec::new());
        assert_eq!(data.get(UNDO), None);
    }

    #[test]
    fn chapters_are_taken_back_from_a_run_that_stopped_halfway_and_not_from_a_film_changed_since() {
        let original: Vec<u8> = (0..=255u8).cycle().take(1000).collect();
        let change = Change {
            length: 1000,
            steps: vec![(1000, b"tail".to_vec()), (10, vec![0; 16])],
        };
        let video = film_with("undo_chapters_halfway", &original, Vec::new());
        let mtime = sidecar::video_facts(&video).unwrap().mtime;
        let way_back = prepare(&video, &change, sum_of(&original), mtime.clone()).unwrap();
        let mut data = data_of(&video);
        push(&mut data, way(chapters::BLOCK, way_back.entry()));
        data.set(chapters::BLOCK, load("how: in-place\n").unwrap());
        sidecar::write(&sidecar::path_for(&video), &data).unwrap();
        // the sidecar holds the way back, the film only the first step: `file` is the old one
        let first = Change {
            length: 1000,
            steps: change.steps[..1].to_vec(),
        };
        apply(&video, &first).unwrap();

        assert_eq!(undo(&video, false, true), Exit::Quiet);
        assert_eq!(
            fs::read(&video).unwrap().len(),
            1004,
            "a dry run changes nothing"
        );

        assert_eq!(undo(&video, false, false), Exit::Quiet);
        assert_eq!(fs::read(&video).unwrap(), original);
        let data = data_of(&video);
        assert_eq!(data.get(UNDO), None);
        assert_eq!(data.get(chapters::BLOCK), None);
        let facts = sidecar::video_facts(&video).unwrap();
        assert_eq!(facts.mtime, mtime);
        assert_eq!(
            check::recorded_checksum(&data, &facts).map(|sum| sum.0),
            Some(sum_of(&original))
        );
        assert!(data.get(HEALTH).is_some(), "the media bytes never changed");
        let Some(Value::Seq(lines)) = data.get(sidecar::HISTORY) else {
            panic!("no history");
        };
        let last = lines.last().unwrap();
        assert_eq!(text(last.get("did")), "undo");
        assert_eq!(text(last.get("undid")), "chapters");

        let mut data = data_of(&video);
        push(&mut data, way(chapters::BLOCK, way_back.entry()));
        sidecar::write(&sidecar::path_for(&video), &data).unwrap();
        apply(&video, &change).unwrap();
        let mut bent = fs::read(&video).unwrap();
        bent[500] ^= 1;
        fs::write(&video, &bent).unwrap();
        assert_eq!(undo(&video, false, false), Exit::Failed);
        assert_eq!(
            fs::read(&video).unwrap(),
            bent,
            "a video file changed since stays"
        );
        assert_eq!(ways_back(&data_of(&video)).len(), 1);
    }

    #[test]
    fn an_old_original_comes_back_only_while_it_and_the_film_are_what_the_sidecar_says() {
        let old = b"the old original".to_vec();
        let new = b"the repaired video file".to_vec();
        let original = ".reel/originals/Film/a.mp4";
        let at = |video: &Path| video.parent().unwrap().parent().unwrap().join(original);

        let video = film_with("undo_repair", &new, vec![repair_way(original, &old)]);
        fs::write(at(&video), &old).unwrap();
        assert_eq!(undo(&video, false, false), Exit::Quiet);
        assert_eq!(fs::read(&video).unwrap(), old);
        assert!(!at(&video).exists());
        let data = data_of(&video);
        assert_eq!(data.get(UNDO), None);
        assert_eq!(
            data.get(HEALTH),
            None,
            "the health of the repaired video file is gone"
        );
        let facts = sidecar::video_facts(&video).unwrap();
        assert_eq!(
            check::recorded_checksum(&data, &facts).map(|sum| sum.0),
            Some(sum_of(&old))
        );

        // the old original changed, or the film since the repair
        let video = film_with("undo_repair_bent", &new, vec![repair_way(original, &old)]);
        fs::write(at(&video), b"the old 0riginal").unwrap();
        assert_eq!(undo(&video, false, false), Exit::Failed);
        fs::write(at(&video), &old).unwrap();
        fs::write(&video, b"the video file, edited").unwrap();
        assert_eq!(undo(&video, false, false), Exit::Failed);
        assert_eq!(fs::read(at(&video)).unwrap(), old);
        assert_eq!(ways_back(&data_of(&video)).len(), 1);

        // a way back naming something outside the old originals is not taken
        let video = film_with(
            "undo_repair_outside",
            &new,
            vec![repair_way(".reel/originals/../../Film/a.mp4", &new)],
        );
        assert_eq!(undo(&video, false, false), Exit::Failed);
        assert_eq!(fs::read(&video).unwrap(), new);

        // the old original deleted: no way back any more
        let video = film_with("undo_repair_gone", &new, vec![repair_way(original, &old)]);
        assert_eq!(undo(&video, false, false), Exit::Failed);
        assert_eq!(fs::read(&video).unwrap(), new);
    }

    #[test]
    fn a_repair_that_stopped_before_the_swap_leaves_nothing_to_take_back() {
        let old = b"the old original".to_vec();
        let original = ".reel/originals/Film/a.mp4";

        // before the second name
        let video = film_with(
            "undo_repair_stopped",
            &old,
            vec![repair_way(original, &old)],
        );
        assert_eq!(undo(&video, false, false), Exit::Quiet);
        assert_eq!(fs::read(&video).unwrap(), old);
        assert_eq!(data_of(&video).get(UNDO), None);

        // between the second name and the swap
        let video = film_with("undo_repair_linked", &old, vec![repair_way(original, &old)]);
        let kept = video.parent().unwrap().parent().unwrap().join(original);
        fs::hard_link(&video, &kept).unwrap();
        assert_eq!(undo(&video, false, false), Exit::Quiet);
        assert_eq!(fs::read(&video).unwrap(), old);
        assert!(!kept.exists());
        assert_eq!(data_of(&video).get(UNDO), None);
    }

    #[test]
    fn forgetting_gives_up_every_way_back_and_deletes_the_old_originals() {
        let new = b"the repaired video file".to_vec();
        let chapters = Undo {
            length: 3,
            mtime: "2026-12-22T15:24:20Z".into(),
            bytes: Vec::new(),
            checksum: "0".repeat(32),
        };
        let ways = vec![
            repair_way(".reel/originals/Film/a.mp4", b"first"),
            way(chapters::BLOCK, chapters.entry()),
            repair_way(".reel/originals/Film/a.2.mp4", b"second"),
        ];
        let video = film_with("undo_forget", &new, ways);
        let root = video.parent().unwrap().parent().unwrap().to_path_buf();
        fs::write(root.join(".reel/originals/Film/a.mp4"), b"first").unwrap();
        fs::write(root.join(".reel/originals/Film/a.2.mp4"), b"second").unwrap();

        assert_eq!(undo(&video, true, true), Exit::Quiet);
        assert_eq!(
            ways_back(&data_of(&video)).len(),
            3,
            "a dry run changes nothing"
        );
        assert!(root.join(".reel/originals/Film/a.mp4").exists());

        assert_eq!(undo(&video, true, false), Exit::Quiet);
        assert_eq!(data_of(&video).get(UNDO), None);
        assert!(!root.join(".reel/originals/Film/a.mp4").exists());
        assert!(!root.join(".reel/originals/Film/a.2.mp4").exists());
        assert_eq!(fs::read(&video).unwrap(), new);
        assert_eq!(
            undo(&video, false, false),
            Exit::Failed,
            "nothing left to take back"
        );
        assert_eq!(undo(&video, true, false), Exit::Quiet, "nor to give up");
    }
}

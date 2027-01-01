//! `reel repair`: a copy beside every film whose finding is about its wrapping and not its
//! picture. By default the film is never touched and the copy waits
//! in `.repair/`; with `--in-place` the checked copy takes the film's place and the old original
//! waits in `.reel/originals/` of the collection.

use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::sync::atomic::AtomicU64;

use regex::Regex;

use crate::check::{self, TOOL};
use crate::cli::CheckLevel;
use crate::config::{self, Config};
use crate::copies::{self, InPlace, Piece, Refused, Writer};
use crate::mp4::{self, Failed};
use crate::sidecar::{self, FACTS, FILE, Facts, HEALTH};
use crate::verify::Verdict;
use crate::yaml::Value;
use crate::{checksum, probe, undo, verify};

pub const FOLDER: &str = ".repair";

/// The block of the sidecar that tells what `repair` did to the film itself.
pub const BLOCK: &str = "repair";

/// Where an original a repair replaced waits, below the root of its collection, until somebody
/// deletes it.
pub const ORIGINALS: &str = "originals";

/// What a recipe leaves out of the copy.
#[derive(Debug, PartialEq)]
enum Undo {
    /// Every copy writes the container anew and leaves the cover behind.
    Nothing,
    /// `-ignore_editlist 1`: the edit list gives way to the one the muxer writes, the whole
    /// track from its first picture on.
    EditList,
    /// `filter_units=remove_types=N`, for H.264 alone: in HEVC the same numbers are picture data.
    NalType(u8),
}

/// One complaint and what takes it away.
#[derive(Debug, PartialEq)]
pub struct Recipe {
    pub matches: &'static str,
    undo: Undo,
}

/// Every complaint this command knows how to answer, and nothing else: a line only belongs here
/// once somebody has held it against a real file and seen the complaint go and the picture stay.
/// `timescale not set` and `[mjpeg] EOI missing` both come from a cover picture, which no copy
/// carries over.
const RECIPES: [Recipe; 5] = [
    Recipe {
        matches: "timescale not set",
        undo: Undo::Nothing,
    },
    Recipe {
        matches: "edit list",
        undo: Undo::EditList,
    },
    Recipe {
        matches: "Late SEI is not implemented",
        undo: Undo::NalType(6),
    },
    Recipe {
        matches: "[mjpeg] EOI missing",
        undo: Undo::Nothing,
    },
    Recipe {
        matches: "Invalid NAL unit 0, skipping",
        undo: Undo::NalType(0),
    },
];

/// Every recipe by name, and whether it only rewrites the container, which makes it one that may
/// change an original without being named for it.
pub fn recipe_names() -> impl Iterator<Item = (&'static str, bool)> {
    RECIPES
        .iter()
        .map(|recipe| (recipe.matches, !matches!(recipe.undo, Undo::NalType(_))))
}

/// Complaints that say the picture itself is damaged, and no copy of it can be undamaged.
static ROT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        "Reference [0-9]+ >= [0-9]+\
         |error while decoding MB\
         |corrupt decoded frame\
         |Invalid NAL unit size\
         |Error splitting the input into NAL units\
         |co located POCs unavailable\
         |Missing reference picture\
         |Broken frame packetizing\
         |illegal short term buffer state",
    )
    .expect("ROT compiles")
});

/// Lines ffmpeg prints after a complaint of its own, asking for the file to be sent in.
const BOILERPLATE: [&str; 1] = ["If you want to help, upload a sample"];

/// What ffmpeg says about the throwaway target of a check, `-f null -`.
const OUR_OUTPUT: &str = "[null] ";

/// Lines in the entry that are not a complaint about this film.
fn not_about_the_film(text: &str) -> bool {
    text.starts_with(OUR_OUTPUT) || BOILERPLATE.iter().any(|line| text.contains(line))
}

fn texts(messages: &[Value]) -> impl Iterator<Item = String> {
    messages
        .iter()
        .map(|message| message.get("text").map(copies::text).unwrap_or_default())
        .filter(|text| !not_about_the_film(text))
}

/// The first complaint that names damage to the picture.
fn rotten(messages: &[Value]) -> Option<String> {
    texts(messages).find(|text| ROT.is_match(text))
}

/// The recipes for these complaints, or the first complaint none of them explains: half a
/// repair is worth less than none. A recipe naming NAL unit types answers H.264 alone.
fn chosen(messages: &[Value]) -> Result<Vec<&'static Recipe>, String> {
    let mut picked: Vec<&Recipe> = Vec::new();
    for text in texts(messages) {
        let recipe = RECIPES.iter().find(|recipe| text.contains(recipe.matches));
        let recipe = recipe.filter(|recipe| {
            !matches!(recipe.undo, Undo::NalType(_)) || text.starts_with("[h264] ")
        });
        let Some(recipe) = recipe else {
            return Err(text);
        };
        if !picked.contains(&recipe) {
            picked.push(recipe);
        }
    }
    Ok(picked)
}

/// Why this film stays as it is, or the recipes its copy is written with. Only `health` is
/// asked: a film with a finding left the chain before `facts`.
fn left_alone(data: &Value, facts: &Facts, target: &Path) -> Result<Vec<&'static Recipe>, String> {
    if target.exists() {
        return Err("copy already waiting".into());
    }
    if let Some(why) = sidecar::why_it_says_nothing(data, HEALTH, verify::VERSION, facts) {
        return Err(why);
    }
    recipes(data.get(HEALTH).unwrap_or(&Value::Null))
}

/// The recipes for the finding in this `health` entry, or why none answers it.
pub fn recipes(entry: &Value) -> Result<Vec<&'static Recipe>, String> {
    if !entry.get("error").is_some_and(Value::is_truthy) {
        return Err("nothing was found in this video file".into());
    }
    let messages = match entry.get("messages") {
        Some(Value::Seq(messages)) => &messages[..],
        _ => &[],
    };
    if let Some(damage) = rotten(messages) {
        return Err(format!(
            "the picture itself is damaged, only a fresh copy of the video file helps: {damage}"
        ));
    }
    match chosen(messages) {
        Err(unexplained) => Err(format!("no recipe for {unexplained}")),
        Ok(recipes) if recipes.is_empty() => Err("no recipe applies to what was found".into()),
        Ok(recipes) => Ok(recipes),
    }
}

/// The repaired copy of this film as pieces to write; the container is the one the first bytes
/// name.
fn pieces(video: &Path, recipes: &[&Recipe]) -> Result<Vec<Piece>, Failed> {
    let new_edit_lists = recipes.iter().any(|recipe| recipe.undo == Undo::EditList);
    let nal_types: Vec<u8> = recipes
        .iter()
        .filter_map(|recipe| match recipe.undo {
            Undo::NalType(kind) => Some(kind),
            _ => None,
        })
        .collect();
    match probe::container(video) {
        None => mp4::repaired(video, new_edit_lists, &nal_types),
        // shortcut: only MP4 is repacked; write Matroska and transport streams anew once a film
        // in the collection needs it
        Some(name) => Err(Failed(format!("reel cannot repair a {name} file yet"))),
    }
}

fn announce(recipes: &Vec<&'static Recipe>) -> String {
    format!("repaired copy: {}", names(recipes))
}

/// Writes the copy without what the decoder tripped over, held against the film's own numbers
/// read now: a film with a finding has no facts entry to take them from.
fn repack(
    video: &Path,
    target: &Path,
    _: &Value,
    recipes: &Vec<&'static Recipe>,
) -> Result<(), Refused> {
    let before = copies::read_the_film(video).map_err(Refused::Film)?;
    copies::repack_into(
        video,
        target,
        FOLDER,
        &before,
        || pieces(video, recipes),
        |_| None,
    )
}

/// What `repair` writes: the copy-writing run with its own folder, reasons and repack.
pub const WRITER: Writer<Vec<&'static Recipe>> = Writer {
    command: "repair",
    folder: FOLDER,
    left_alone,
    announce,
    repack,
    in_place: Some(InPlace {
        what: |recipes| format!("repair ({})", names(recipes)),
        write: in_place,
        copy_instead,
    }),
};

fn names(recipes: &[&Recipe]) -> String {
    let names: Vec<&str> = recipes.iter().map(|recipe| recipe.matches).collect();
    names.join(", ")
}

/// Why these recipes may not change the original: one of them is not in `in-place-recipes`.
fn copy_instead(recipes: &Vec<&'static Recipe>, config: &Config) -> Option<String> {
    let allowed = &config.in_place_recipes.value;
    let outside: Vec<&Recipe> = recipes
        .iter()
        .copied()
        .filter(|recipe| !allowed.contains(&recipe.matches))
        .collect();
    (!outside.is_empty()).then(|| {
        format!(
            "{} is not in in-place-recipes – a copy instead",
            names(&outside)
        )
    })
}

/// The root of the film's collection, and where below it the old original waits: as the film
/// lies below the root, inside `.reel/originals/`, under the first name still free. The
/// sidecar names it relative to the root.
fn kept_at(video: &Path) -> Result<(PathBuf, PathBuf), Refused> {
    let root = config::find_root(video)?
        .ok_or_else(|| Refused::Film(format!("no {} above the video file", config::FOLDER)))?;
    let film = fs::canonicalize(video)?;
    let below = film
        .strip_prefix(&root)
        .map_err(|_| Refused::Film(format!("the video file lies outside {}", root.display())))?;
    let first = Path::new(config::FOLDER).join(ORIGINALS).join(below);
    // A film repaired again keeps each old original: `a.mp4`, then `a.2.mp4`, `a.3.mp4`.
    let stem = first.file_stem().unwrap_or_default().to_string_lossy();
    let extension = first.extension().map_or(String::new(), |extension| {
        format!(".{}", extension.to_string_lossy())
    });
    let named = (1..)
        .map(|n| match n {
            1 => first.clone(),
            n => first.with_file_name(format!("{stem}.{n}{extension}")),
        })
        .find(|named| !root.join(named).exists())
        .unwrap_or(first);
    Ok((root, named))
}

/// Puts the repaired film in the original's place once its copy is checked without a finding,
/// at the level the finding was found at. The sidecar names the old original before it moves,
/// and the film never leaves its name: the old one gets a second name first where the disk
/// allows it. The line to tell is what was proven.
fn in_place(
    video: &Path,
    recipes: &Vec<&'static Recipe>,
    config: &Config,
) -> Result<String, Refused> {
    let target = sidecar::path_for(video);
    let mut data = sidecar::contents(&target).map_err(|(_, why)| Refused::Film(why))?;
    let (root, named) = kept_at(video)?;
    let kept = root.join(&named);
    let reel = root.join(config::FOLDER);
    if fs::metadata(video)?.dev() != fs::metadata(&reel)?.dev() {
        return Err(Refused::Film(format!(
            "lies on another disk than {}, where its original would wait – reel repair --copy",
            reel.display()
        )));
    }
    if let Some(tight) = copies::no_room_for(video, config.keep_free.value)? {
        return Err(Refused::Io(io::Error::other(tight)));
    }

    let facts = sidecar::video_facts(video)?;
    let found_at = data.get(HEALTH).and_then(check::checked_at);
    let level = if found_at == Some("full") {
        CheckLevel::Full
    } else {
        CheckLevel::Structure
    };
    let copy = copies::copy_path(video, FOLDER);
    let waiting = copy.parent().unwrap_or(Path::new(".")).to_path_buf();
    let thrown_away = || {
        let _ = fs::remove_file(&copy);
        let _ = copies::clear_away(&waiting, FOLDER);
    };
    repack(video, &copy, &data, recipes)?;
    let proven = (|| {
        let deep = level == CheckLevel::Full;
        let (looked, sum) = rayon::join(
            || verify::check_until(&copy, deep, &copies::interrupted, &AtomicU64::new(0)),
            || checksum::of(&copy),
        );
        let (verdict, unchecked) = looked.ok_or(io::Error::from(io::ErrorKind::Interrupted))?;
        if let Verdict::Found(finding) = verdict {
            return Err(Refused::Film(format!(
                "the repaired copy still has a finding, the video file stays as it was: {}",
                finding.error
            )));
        }
        let old = match check::recorded_checksum(&data, &facts) {
            Some((old, _)) => old,
            None => checksum::of(video)?,
        };
        Ok((sum?, old, unchecked))
    })();
    let (sum, old, unchecked) = proven.inspect_err(|_| thrown_away())?;

    let key = |name: &str| Value::Str(name.to_string());
    let way = Value::Map(vec![
        (key("original"), Value::Str(named.display().to_string())),
        (
            key("checksum"),
            Value::Map(vec![
                (key("algorithm"), Value::Str(checksum::ALGORITHM.into())),
                (key("value"), Value::Str(old)),
            ]),
        ),
    ]);
    let applied = recipes.iter().map(|recipe| key(recipe.matches)).collect();
    let block = Value::Map(vec![
        (key("at"), Value::Str(sidecar::now())),
        (key("tool"), Value::Str(TOOL.into())),
        (key("how"), Value::Str("in-place".into())),
        (key("recipes"), Value::Seq(applied)),
    ]);
    undo::push(&mut data, undo::way(BLOCK, way));
    let previous = data.get(BLOCK).cloned();
    data.set(BLOCK, block);
    sidecar::write(&target, &data).inspect_err(|_| thrown_away())?;

    let swapped = (|| {
        let originals = reel.join(ORIGINALS);
        if !originals.exists() {
            fs::create_dir(&originals)?;
            // A media server that scans the collection would list every old original as well.
            fs::write(originals.join(".ignore"), "")?;
        }
        fs::create_dir_all(kept.parent().unwrap_or(&originals))?;
        // shortcut: a disk without hard links has the film without its name for one rename
        if fs::hard_link(video, &kept).is_err() {
            fs::rename(video, &kept)?;
        }
        fs::rename(&copy, video)
    })();
    if let Err(error) = swapped {
        if video.exists() {
            // only the second name went in, or nothing at all
            let _ = fs::remove_file(&kept);
        } else {
            let _ = fs::rename(&kept, video);
        }
        thrown_away();
        undo::pop(&mut data);
        match previous {
            Some(block) => data.set(BLOCK, block),
            None => data.remove(BLOCK),
        }
        let _ = sidecar::write(&target, &data);
        return Err(Refused::Io(error));
    }
    let _ = copies::clear_away(&waiting, FOLDER);

    let mut data = sidecar::contents(&target).map_err(|(_, why)| Refused::Film(why))?;
    let now = sidecar::video_facts(video)?;
    let mut film = sidecar::file_entry(&now);
    film.set("checksum", check::checksum_entry(sum));
    data.set(FILE, film);
    let health = check::decoded(None, &unchecked, level);
    data.set(HEALTH, health.clone());
    data.set(FACTS, check::read_out(video));
    sidecar::remember(&mut data, &health, BLOCK);
    sidecar::write(&target, &data)?;
    Ok(format!(
        "{} check of the repaired video file without finding · the old original waits in {} ({:.1} GB)",
        level.name(),
        named.display(),
        facts.size as f64 / 1e9
    ))
}

/// Two lines about a film or its copy for the person deciding: the numbers, and what the
/// decoder said, quoted, since that is why the question is asked at all.
pub fn facing(label: &str, data: &Value, probe: &Value, size: u64) -> Vec<String> {
    let verify = data.get(HEALTH);
    let at = verify.and_then(|entry| entry.get("at"));
    let at: String = at.map_or("?".to_string(), |at| {
        copies::text(at).chars().take(10).collect()
    });
    let length = copies::number(probe.get("duration")).map_or("?".to_string(), copies::clock);
    let said = verify
        .and_then(|entry| entry.get("error"))
        .filter(|error| error.is_truthy());
    vec![
        format!(
            "  {label:<10}  health {at}  {length}  {:.1} GB",
            size as f64 / 1e9
        ),
        said.map_or("    nothing found".to_string(), |said| {
            format!("    {}", copies::text(said))
        }),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chapters;
    use crate::collection::tests::scratch;
    use crate::verify::Verdict;
    use crate::yaml::load;
    use std::fs;
    use std::path::PathBuf;

    const DATA: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data");

    const TIMESCALE: &str = "[mov,mp4,m4a,3gp,3g2,mj2] stream 0, timescale not set";
    const EDIT_LIST: &str = "[mov,mp4,m4a,3gp,3g2,mj2] st: 1 edit list: 1 Missing key frame \
                             while searching for timestamp: 0";
    const LATE_SEI: &str = "[h264] Late SEI is not implemented. Update your FFmpeg version to \
                            the newest one from Git.";
    const COVER: &str = "[mjpeg] EOI missing, emulating";
    const NAL_ZERO: &str = "[h264] Invalid NAL unit 0, skipping.";

    fn messages(texts: &[&str]) -> Vec<Value> {
        texts
            .iter()
            .map(|text| load(&format!("count: 1\ntext: '{}'\n", text.replace('\'', "''"))).unwrap())
            .collect()
    }

    fn names(texts: &[&str]) -> Result<Vec<&'static str>, String> {
        chosen(&messages(texts)).map(|recipes| recipes.iter().map(|r| r.matches).collect())
    }

    #[test]
    fn each_complaint_picks_its_recipe_once_and_an_unknown_one_is_handed_back() {
        assert_eq!(names(&[EDIT_LIST]), Ok(vec!["edit list"]));
        assert_eq!(
            names(&[TIMESCALE, COVER, TIMESCALE]),
            Ok(vec!["timescale not set", "[mjpeg] EOI missing"])
        );
        let unknown = "[matroska,webm] Could not find codec parameters for stream 2";
        assert_eq!(names(&[TIMESCALE, unknown]), Err(unknown.to_string()));
        // what the throwaway target of a check said, and ffmpeg's request for a sample, are no
        // complaints about the film
        let asking = "[h264] If you want to help, upload a sample of this file";
        assert_eq!(
            names(&[LATE_SEI, asking, "[null] Application provided invalid pts"]),
            Ok(vec!["Late SEI is not implemented"])
        );
        assert_eq!(names(&[NAL_ZERO]), Ok(vec!["Invalid NAL unit 0, skipping"]));
    }

    #[test]
    fn a_recipe_naming_nal_unit_types_answers_h264_alone() {
        // in HEVC, type 0 is picture data and the forbidden bit says something else
        let hevc = "[hevc] Invalid NAL unit 0, skipping.";
        assert_eq!(names(&[hevc]), Err(hevc.to_string()));
        let hevc_sei = "[hevc] Late SEI is not implemented.";
        assert_eq!(names(&[hevc_sei]), Err(hevc_sei.to_string()));
    }

    fn facts() -> Facts {
        Facts {
            size: 17,
            mtime: "2026-12-22T15:24:20Z".to_string(),
        }
    }

    const FILE: &str = "reel: 1\nfile:\n  size: 17\n  mtime: '2026-12-22T15:24:20Z'\n";

    /// A sidecar whose health entry, of either level, says these complaints about `facts()`.
    fn found(extra: &str, texts: &[&str]) -> Value {
        let mut entry = load(&format!("version: 3\n{extra}")).unwrap();
        if let Some(first) = texts.first() {
            entry.set("error", Value::Str(first.to_string()));
            entry.set("messages", Value::Seq(messages(texts)));
        }
        let mut data = load(FILE).unwrap();
        data.set(HEALTH, entry);
        data
    }

    #[test]
    fn a_film_is_left_alone_for_every_reason_there_is() {
        let target = Path::new("/nowhere/.repair/a.mp4");
        let staying = |data: &Value| left_alone(data, &facts(), target).err();
        let picked = |data: &Value| {
            left_alone(data, &facts(), target).map(|r| r.iter().map(|r| r.matches).collect())
        };

        assert_eq!(
            picked(&found("", &[TIMESCALE])),
            Ok(vec!["timescale not set"])
        );
        // findings of the quick check count like those of the deep one
        assert_eq!(
            picked(&found("level: quick\n", &[LATE_SEI])),
            Ok(vec!["Late SEI is not implemented"])
        );
        assert_eq!(
            staying(&found("", &[])).as_deref(),
            Some("nothing was found in this video file")
        );
        assert_eq!(
            staying(&load(FILE).unwrap()).as_deref(),
            Some("no health entry yet")
        );
        let mut data = found("", &[TIMESCALE]);
        let mut entry = data.get(HEALTH).cloned().unwrap();
        entry.set("version", Value::Int(1));
        data.set(HEALTH, entry);
        assert_eq!(
            staying(&data).as_deref(),
            Some("health is from an older check")
        );
        let mut data = found("", &[TIMESCALE]);
        data.set(
            "file",
            load("size: 18\nmtime: '2026-12-22T15:24:20Z'\n").unwrap(),
        );
        assert_eq!(
            staying(&data).as_deref(),
            Some("health describes a different file")
        );
        assert_eq!(
            staying(&found(
                "",
                &[TIMESCALE, "[h264] error while decoding MB 12 34"]
            ))
            .as_deref(),
            Some(
                "the picture itself is damaged, only a fresh copy of the video file helps: [h264] error \
                 while decoding MB 12 34"
            )
        );
        assert_eq!(
            staying(&found("", &["[h264] Reference 4 >= 4"])).as_deref(),
            Some(
                "the picture itself is damaged, only a fresh copy of the video file helps: [h264] \
                 Reference 4 >= 4"
            )
        );
        assert_eq!(
            staying(&found("", &[TIMESCALE, "[aac] invalid band type"])).as_deref(),
            Some("no recipe for [aac] invalid band type")
        );
        assert_eq!(
            staying(&found("", &["[null] Application provided invalid pts"])).as_deref(),
            Some("no recipe applies to what was found")
        );

        let root = scratch("repair_waiting");
        let waiting = root.join("a.mp4");
        fs::write(&waiting, "").unwrap();
        assert_eq!(
            left_alone(&found("", &[TIMESCALE]), &facts(), &waiting)
                .err()
                .as_deref(),
            Some("copy already waiting")
        );
    }

    #[test]
    fn both_sides_are_faced_in_two_lines_with_what_the_decoder_said() {
        let data = found("at: 2026-08-18T07:00:00Z\n", &[TIMESCALE]);
        let probe = load("duration: 6730.5\n").unwrap();
        assert_eq!(
            facing("video file", &data, &probe, 1_354_714_098),
            [
                "  video file  health 2026-08-18  1:52:10  1.4 GB".to_string(),
                format!("    {TIMESCALE}")
            ]
        );
        assert_eq!(
            facing("copy", &load("reel: 1\n").unwrap(), &Value::Null, 0),
            ["  copy        health ?  ?  0.0 GB", "    nothing found"]
        );
    }

    /// A test film with these bytes changed, in a folder of its own.
    fn bent(test: &str, name: &str, bend: impl FnOnce(&mut Vec<u8>)) -> PathBuf {
        let mut bytes = fs::read(Path::new(DATA).join(name)).unwrap();
        bend(&mut bytes);
        let video = scratch(test).join(name);
        fs::write(&video, bytes).unwrap();
        video
    }

    /// The complaints of the deep check, as the sidecar holds them.
    fn verified(video: &Path) -> Vec<Value> {
        match verify::check(video, true) {
            Verdict::Clean => Vec::new(),
            Verdict::Found(finding) => {
                let texts: Vec<&str> = finding.messages.iter().map(|(_, t)| t.as_str()).collect();
                messages(&texts)
            }
        }
    }

    /// Repacks the film with the recipes its own complaints pick, or these where reel says
    /// nothing, and hands back the copy.
    fn repaired(video: &Path, said: &[&str]) -> PathBuf {
        let complaints = verified(video);
        let complaints = if complaints.is_empty() {
            messages(said)
        } else {
            complaints
        };
        let recipes = chosen(&complaints).unwrap();
        let target = copies::copy_path(video, FOLDER);
        repack(video, &target, &Value::Null, &recipes).unwrap();
        target
    }

    /// The bytes of every sample of every track.
    fn media_bytes(video: &Path) -> u64 {
        let movie = mp4::Movie::read(video).unwrap();
        let samples = movie
            .tracks
            .iter()
            .flat_map(|track| movie.samples(track).unwrap());
        samples.map(|sample| u64::from(sample.size)).sum()
    }

    // In one-second.mp4 the first sample sits at 48: a SEI of 685 bytes, then the IDR slice of
    // 1490, each behind a four-byte length.
    const SAMPLE: usize = 48;
    const SEI: usize = 4 + 685;
    const SLICE: usize = 4 + 1490;

    #[test]
    fn a_cover_is_left_behind_and_both_its_complaints_with_it() {
        let video = bent("repair_cover", "one-second-with-cover.mp4", |_| {});
        assert_eq!(
            chosen(&verified(&video)).unwrap(),
            [&RECIPES[0], &RECIPES[3]]
        );
        let copy = repaired(&video, &[]);
        assert_eq!(verify::check(&copy, true), Verdict::Clean);
        let streams = mp4::Movie::read(&copy).unwrap().streams;
        assert_eq!(streams.len(), 1, "the picture track alone");
    }

    #[test]
    fn a_late_sei_is_dropped_and_the_slice_stays_byte_for_byte() {
        let video = bent("repair_late_sei", "one-second.mp4", |bytes| {
            bytes[SAMPLE..SAMPLE + SEI + SLICE].rotate_left(SEI);
        });
        assert_eq!(chosen(&verified(&video)).unwrap(), [&RECIPES[2]]);
        let copy = repaired(&video, &[]);
        assert_eq!(verify::check(&copy, true), Verdict::Clean);
        let film = fs::read(&video).unwrap();
        let written = fs::read(&copy).unwrap();
        let slice = &film[SAMPLE..SAMPLE + SLICE];
        assert!(written.windows(SLICE).any(|window| window == slice));
        assert_eq!(media_bytes(&copy), media_bytes(&video) - SEI as u64);
    }

    #[test]
    fn a_nal_unit_with_the_forbidden_bit_is_dropped() {
        let video = bent("repair_nal_zero", "one-second.mp4", |bytes| {
            bytes[SAMPLE + 4] |= 0x80;
        });
        assert_eq!(chosen(&verified(&video)).unwrap(), [&RECIPES[4]]);
        let copy = repaired(&video, &[]);
        assert_eq!(verify::check(&copy, true), Verdict::Clean);
        assert_eq!(media_bytes(&copy), media_bytes(&video) - SEI as u64);
    }

    #[test]
    fn an_edit_list_pointing_before_the_first_picture_gives_way_to_a_fresh_one() {
        // The edit list starts at 0, the first picture at 1024: ffmpeg 6.1 says `st: 0 edit
        // list: 1 Missing key frame while searching for timestamp: 0`, and nothing of the copy.
        // reel's verify does not read edit lists, so the complaint is ffmpeg's.
        const MEDIA_TIME: usize = 18691;
        let video = bent("repair_edit_list", "one-second-of-motion.mp4", |bytes| {
            bytes[MEDIA_TIME..MEDIA_TIME + 4].copy_from_slice(&0u32.to_be_bytes());
        });
        let copy = repaired(&video, &[EDIT_LIST]);
        assert_eq!(verify::check(&copy, true), Verdict::Clean);
        let elst = |bytes: &[u8]| {
            let at = bytes
                .windows(4)
                .position(|window| window == b"elst")
                .unwrap();
            bytes[at - 4..at + 24].to_vec()
        };
        let film = fs::read(Path::new(DATA).join("one-second-of-motion.mp4")).unwrap();
        assert_eq!(
            elst(&fs::read(&copy).unwrap()),
            elst(&film),
            "as ffmpeg wrote it"
        );
        assert_eq!(probe::probe(&copy).unwrap(), probe::probe(&video).unwrap());
    }

    #[test]
    fn a_recipe_outside_in_place_recipes_sends_the_film_to_a_copy() {
        let config = Config::default();
        assert_eq!(copy_instead(&vec![&RECIPES[0], &RECIPES[3]], &config), None);
        assert_eq!(
            copy_instead(&vec![&RECIPES[0], &RECIPES[2]], &config).as_deref(),
            Some("Late SEI is not implemented is not in in-place-recipes – a copy instead")
        );
    }

    /// A film below `Film/` of a collection with `.reel/`, checked at `level` by `reel check`.
    fn checked(test: &str, level: CheckLevel, bend: impl FnOnce(&mut [u8])) -> PathBuf {
        let root = scratch(test);
        fs::create_dir_all(root.join(config::FOLDER)).unwrap();
        fs::create_dir(root.join("Film")).unwrap();
        let video = root.join("Film/a.mp4");
        let mut bytes = fs::read(Path::new(DATA).join("one-second.mp4")).unwrap();
        bend(&mut bytes);
        fs::write(&video, bytes).unwrap();
        let output = crate::output::Output::new(false, true, crate::output::Color::Never);
        let args = crate::cli::Check {
            walk: crate::cli::Walk {
                path: root.clone(),
                extensions: crate::cli::Extensions { wanted: None },
                dry_run: false,
                talk: crate::cli::Talk {
                    verbose: false,
                    quiet: true,
                },
            },
            level: Some(level),
            budget: None,
            jobs: None,
        };
        check::run(&args, &config::Config::default(), &output);
        video
    }

    fn late_sei(bytes: &mut [u8]) {
        bytes[SAMPLE..SAMPLE + SEI + SLICE].rotate_left(SEI);
    }

    #[test]
    fn a_film_repaired_in_place_still_names_the_track_reel_cannot_check() {
        let video = checked("repair_in_place_partly", CheckLevel::Full, |_| {});
        fs::copy(Path::new(DATA).join("one-second-with-ac3.mp4"), &video).unwrap();

        in_place(&video, &vec![&RECIPES[2]], &Config::default()).unwrap();

        let data = sidecar::read(&sidecar::path_for(&video)).unwrap();
        assert_eq!(
            check::unchecked(data.get(HEALTH).unwrap()).as_deref(),
            Some("reel cannot check track 1 (audio, ac3)")
        );
    }

    #[test]
    fn the_old_original_waits_in_reel_and_a_second_repair_keeps_its_own() {
        let video = checked("repair_in_place", CheckLevel::Full, late_sei);
        let original = fs::read(&video).unwrap();
        let root = video.parent().unwrap().parent().unwrap();
        let recipes = vec![&RECIPES[2]];

        let proof = in_place(&video, &recipes, &Config::default()).unwrap();

        assert_eq!(
            proof,
            "full check of the repaired video file without finding · the old original waits in \
             .reel/originals/Film/a.mp4 (0.0 GB)"
        );
        let kept = root.join(".reel/originals/Film/a.mp4");
        assert_eq!(fs::read(&kept).unwrap(), original);
        assert_eq!(verify::check(&video, true), Verdict::Clean);
        let data = sidecar::read(&sidecar::path_for(&video)).unwrap();
        let facts = sidecar::video_facts(&video).unwrap();
        let (sum, _) = check::recorded_checksum(&data, &facts).unwrap();
        assert_eq!(sum, checksum::of(&video).unwrap());
        let health = data.get(HEALTH).unwrap();
        assert_eq!(health.get("error"), None);
        assert_eq!(health.get("level"), Some(&Value::Str("full".into())));
        assert_eq!(
            data.get(FACTS).unwrap().get("codec"),
            Some(&Value::Str("h264".into()))
        );
        assert_eq!(data.get(BLOCK).unwrap().get("undo"), None);
        let ways = undo::ways_back(&data);
        assert_eq!(ways.len(), 1);
        let undo = &ways[0];
        assert_eq!(undo.get("did"), Some(&Value::Str(BLOCK.into())));
        assert_eq!(
            undo.get("checksum").unwrap().get("value"),
            Some(&Value::Str(format!(
                "{:032x}",
                xxhash_rust::xxh3::xxh3_128(&original)
            )))
        );
        assert!(!video.with_file_name(FOLDER).exists());
        let wanted = crate::collection::wanted_extensions(&["mp4".into()]);
        assert_eq!(
            crate::collection::find_videos(root, &wanted),
            std::slice::from_ref(&video)
        );

        let repaired = fs::read(&video).unwrap();
        let again = in_place(&video, &recipes, &Config::default()).unwrap();
        assert!(
            again.ends_with("waits in .reel/originals/Film/a.2.mp4 (0.0 GB)"),
            "{again}"
        );
        assert_eq!(
            fs::read(root.join(".reel/originals/Film/a.2.mp4")).unwrap(),
            repaired
        );
        assert_eq!(fs::read(&kept).unwrap(), original, "the first one stays");
        let data = sidecar::read(&sidecar::path_for(&video)).unwrap();
        let ways = undo::ways_back(&data);
        assert_eq!(ways.len(), 2);
        assert_eq!(
            ways[1].get("original"),
            Some(&Value::Str(".reel/originals/Film/a.2.mp4".into()))
        );
    }

    fn undone(video: &Path) {
        let args = crate::cli::Undo {
            path: video.to_path_buf(),
            forget: false,
            dry_run: false,
            talk: crate::cli::Talk {
                verbose: false,
                quiet: true,
            },
        };
        let output = crate::output::Output::new(false, true, crate::output::Color::Never);
        assert_eq!(undo::run(&args, &output), crate::output::Exit::Quiet);
    }

    fn with_chapters(video: &Path) {
        let marks = chapters::chapters(1);
        let change = chapters::change(video, &marks).unwrap();
        chapters::written_in_place(video, &marks, &change).unwrap();
    }

    #[test]
    fn changes_stack_and_each_undo_takes_the_last_one_back_byte_for_byte() {
        // chapters, then a repair of the film with chapters: only a repack, since chapters go
        // into a film without a finding
        let video = checked("undo_chapters_then_repair", CheckLevel::Full, |_| {});
        let original = fs::read(&video).unwrap();
        with_chapters(&video);
        let chaptered = fs::read(&video).unwrap();
        assert_ne!(chaptered, original);
        in_place(&video, &vec![&RECIPES[0]], &Config::default()).unwrap();
        assert_ne!(fs::read(&video).unwrap(), chaptered);
        let data = sidecar::read(&sidecar::path_for(&video)).unwrap();
        let did: Vec<_> = undo::ways_back(&data)
            .iter()
            .map(|way| way.get("did").cloned())
            .collect();
        assert_eq!(
            did,
            [
                Some(Value::Str("chapters".into())),
                Some(Value::Str(BLOCK.into()))
            ]
        );

        undone(&video);
        assert_eq!(fs::read(&video).unwrap(), chaptered);
        undone(&video);
        assert_eq!(fs::read(&video).unwrap(), original);

        // a repair, then chapters in the repaired film
        let video = checked("undo_repair_then_chapters", CheckLevel::Full, late_sei);
        let original = fs::read(&video).unwrap();
        in_place(&video, &vec![&RECIPES[2]], &Config::default()).unwrap();
        let repaired = fs::read(&video).unwrap();
        with_chapters(&video);
        assert_ne!(fs::read(&video).unwrap(), repaired);

        undone(&video);
        assert_eq!(fs::read(&video).unwrap(), repaired);
        undone(&video);
        assert_eq!(fs::read(&video).unwrap(), original);
        let data = sidecar::read(&sidecar::path_for(&video)).unwrap();
        assert_eq!(data.get(sidecar::UNDO), None);
    }

    #[test]
    fn a_copy_that_keeps_a_finding_leaves_the_film_and_its_sidecar_as_they_were() {
        let video = checked("repair_in_place_found", CheckLevel::Full, late_sei);
        let original = fs::read(&video).unwrap();
        let before = fs::read_to_string(sidecar::path_for(&video)).unwrap();

        let mut tight = Config::default();
        tight.keep_free.value = 1 << 60;
        let stopped = in_place(&video, &vec![&RECIPES[2]], &tight);
        assert!(
            matches!(&stopped, Err(Refused::Io(error)) if error.to_string().contains("a copy of this video file needs")),
            "{stopped:?}"
        );

        // the wrong recipe: the late SEI stays in the copy
        let refused = in_place(&video, &vec![&RECIPES[0]], &Config::default());

        assert!(
            matches!(&refused, Err(Refused::Film(why))
                if why.starts_with("the repaired copy still has a finding, the video file stays as it was: ")),
            "{refused:?}"
        );
        assert_eq!(fs::read(&video).unwrap(), original);
        assert_eq!(
            fs::read_to_string(sidecar::path_for(&video)).unwrap(),
            before
        );
        assert!(!video.with_file_name(FOLDER).exists());
        let root = video.parent().unwrap().parent().unwrap();
        assert!(!root.join(".reel/originals").exists());
    }

    #[test]
    fn a_film_in_a_container_reel_cannot_repack_is_refused_and_leaves_nothing() {
        let video = bent("repair_matroska", "one-second-of-motion.mkv", |_| {});
        let target = copies::copy_path(&video, FOLDER);
        let recipes = chosen(&messages(&[LATE_SEI])).unwrap();
        let refused = repack(&video, &target, &Value::Null, &recipes);
        assert!(
            matches!(&refused, Err(Refused::Film(why)) if why == "reel cannot repair a matroska file yet"),
            "{refused:?}"
        );
        assert!(!target.parent().unwrap().exists());
    }
}

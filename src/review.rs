//! `reel review`: the waiting copies of both kinds are offered one by one, a person answers,
//! a copy taken moves into the film's place.

use std::fs;
use std::io::{self, BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};

use crate::check::{Films, Stopped, done};
use crate::cli::Review;
use crate::collection::videos_at;
use crate::output::{Exit, Level, Mark, Output, Summary, counted};
use crate::show::{self, Condition};
use crate::sidecar::{self, HISTORY, Looked, Trouble};
use crate::yaml::Value;
use crate::{chapters, config, copies, repair, status};

/// What the person is shown about a film or a copy: the one thing the two kinds differ in.
pub type Facing = fn(&str, &Value, &Value, u64) -> Vec<String>;

/// A kind of waiting copy: `name` is the command that writes it and the block it stands for.
pub struct Kind {
    pub name: &'static str,
    pub folder: &'static str,
    pub copy: &'static str,
    pub facing: Facing,
}

/// The repaired copy comes first: a healthy film matters more than its chapters. Both copies
/// were made from the same film, so taking one leaves the other made from a film that is gone.
pub const KINDS: [Kind; 2] = [
    Kind {
        name: repair::BLOCK,
        folder: repair::FOLDER,
        copy: "repaired copy",
        facing: repair::facing,
    },
    Kind {
        name: chapters::BLOCK,
        folder: chapters::FOLDER,
        copy: "chapter copy",
        facing: copies::facing,
    },
];

#[derive(Default)]
struct Tally {
    films: usize,
    accepted: usize,
    declined: usize,
    unmeasured: usize,
    /// Films without a finding that reel cannot fully check.
    partly: usize,
    /// Copies thrown out as out of date, by the index of their kind in `KINDS`.
    outdated: [usize; 2],
}

pub fn run(args: &Review, output: &Output) -> Exit {
    let path = match &args.path {
        Some(path) => path.clone(),
        None => match config::find_root(Path::new(".")) {
            Ok(Some(root)) => root,
            Ok(None) => return stop(output, status::NO_ROOT),
            Err(error) => return stop(output, &format!(".: {error}")),
        },
    };
    // Run from cron or through a pipe, the command would end at its first question, which looks
    // like a finished run and is not one. `--all` asks nothing, so it needs nobody.
    if !args.all && !io::stdin().is_terminal() {
        return stop(
            output,
            "no terminal — review asks, and an answer has to come from somebody \
             (reel review --all takes every checked copy without asking)",
        );
    }
    let videos = match config::for_path(&path) {
        Ok(config) => videos_at(&path, &config.wanted(&args.extensions)),
        Err(why) => return stop(output, &why),
    };
    review(args, &path, videos, output, &mut io::stdin().lock())
}

fn stop(output: &Output, why: &str) -> Exit {
    output.log(Level::Error, Mark::Broken, why);
    Exit::Failed
}

fn review(
    args: &Review,
    path: &Path,
    videos: Vec<PathBuf>,
    output: &Output,
    answers: &mut impl BufRead,
) -> Exit {
    let root = if path.is_dir() {
        path
    } else {
        path.parent().unwrap_or(Path::new(""))
    };
    let mut films = Films::new(root, false, false, output);
    let mut tally = Tally::default();
    let stopped = walk(args, videos, answers, &mut films, &mut tally).err();
    let shown = args.extensions.before(path);
    // Running `reel check` is what unmeasured copies wait for; silence would send somebody
    // looking for a fault where the chain has simply not got that far.
    let next = if tally.unmeasured > 0 {
        let copies = counted(tally.unmeasured, "copy", "copies");
        Some(format!("reel check {shown}  ({copies} not measured yet)"))
    } else {
        let outdated = KINDS.iter().zip(tally.outdated).find(|(_, n)| *n > 0);
        outdated.map(|(kind, n)| {
            let copies = counted(n, "copy", "copies");
            format!("reel {} {shown}  ({copies} out of date)", kind.name)
        })
    };
    let summary = Summary {
        headline: format!(
            "Looked at {}",
            counted(tally.films, "video file", "video files")
        ),
        rows: vec![
            (Mark::Broken, "copies refused".into(), films.findings),
            (Mark::Changing, "copies accepted".into(), tally.accepted),
            (
                Mark::Changing,
                "copies out of date, removed".into(),
                tally.outdated.iter().sum(),
            ),
            (
                Mark::Waiting,
                "copies not measured yet".into(),
                tally.unmeasured,
            ),
            (Mark::Waiting, "copies still waiting".into(), tally.declined),
            (Mark::Unchecked, "not fully checked".into(), tally.partly),
        ],
        next,
    };
    // A refused copy is a new finding; one taken in or left waiting is what was asked for.
    done(output, &summary, stopped, Exit::news(films.findings, false))
}

fn walk(
    args: &Review,
    videos: Vec<PathBuf>,
    answers: &mut impl BufRead,
    films: &mut Films,
    tally: &mut Tally,
) -> Result<(), Stopped> {
    let output = films.output;
    tally.films = videos.len();
    for video in videos {
        let Some((data, facts)) = films.take(&video)? else {
            continue;
        };
        let partly = matches!(show::condition(&data, &facts), Condition::Partly(_));
        tally.partly += usize::from(partly);
        let shown = films.shown(&video);
        let mut taken: Option<usize> = None;
        let mut declined = [false; 2];
        let mut any = false;
        for (index, kind) in KINDS.iter().enumerate() {
            let copy = copies::copy_path(&video, kind.folder);
            if !copy.exists() {
                continue;
            }
            any = true;
            if taken.is_some() {
                continue;
            }
            let offer = Offer {
                video: &video,
                copy,
                data: &data,
                size: facts.size,
                shown: &shown,
                kind,
            };
            match offer.make(args.all, answers, films, tally)? {
                Some(true) => taken = Some(index),
                Some(false) => declined[index] = true,
                None => {}
            }
        }
        for (index, kind) in KINDS.iter().enumerate() {
            let copy = copies::copy_path(&video, kind.folder);
            let Some(took) = taken.filter(|took| *took != index && copy.exists()) else {
                tally.declined += usize::from(declined[index]);
                continue;
            };
            throw_out(&copy, kind.folder)
                .map_err(|error| Stopped(format!("{}: {error}", copy.display())))?;
            tally.outdated[index] += 1;
            output.log(
                Level::Info,
                Mark::Changing,
                &format!(
                    "{shown}  the {} was made from the video file before the {} — out of date, removed",
                    kind.copy, KINDS[took].copy
                ),
            );
        }
        if !any {
            output.log(
                Level::Debug,
                Mark::Skipped,
                &format!("{shown}  no copy waiting"),
            );
        }
    }
    Ok(())
}

/// One waiting copy of one film, put to the person.
struct Offer<'a> {
    video: &'a Path,
    copy: PathBuf,
    /// The film's sidecar.
    data: &'a Value,
    size: u64,
    shown: &'a str,
    kind: &'a Kind,
}

impl Offer<'_> {
    /// Whether the copy took the film's place, or `None` where it was not offered: not measured
    /// yet, or refused.
    fn make(
        &self,
        all: bool,
        answers: &mut impl BufRead,
        films: &mut Films,
        tally: &mut Tally,
    ) -> Result<Option<bool>, Stopped> {
        let output = films.output;
        let (shown, kind) = (self.shown, self.kind);
        let (waiting, copy_facts) = match sidecar::look_at(&self.copy) {
            Looked::Found { data, facts } => (data, facts),
            Looked::Empty {
                trouble: Trouble::Missing,
                why,
            } => {
                // `reel check` has not been over it yet: the next step of the chain, not a finding.
                tally.unmeasured += 1;
                output.log(
                    Level::Debug,
                    Mark::Skipped,
                    &format!("{shown}  {}: {why}", kind.copy),
                );
                return Ok(None);
            }
            Looked::Empty { trouble, why } => {
                films.unusable(&self.copy, trouble, &why);
                return Ok(None);
            }
        };

        let numbers = match copies::read_the_film(self.video) {
            Ok(numbers) => numbers,
            Err(why) => {
                output.log(Level::Warning, Mark::Broken, &format!("{shown}  {why}"));
                films.findings += 1;
                return Ok(None);
            }
        };
        match copies::not_ready(&waiting, &copy_facts, &numbers) {
            Some((objection, true)) => {
                tally.unmeasured += 1;
                output.log(
                    Level::Debug,
                    Mark::Skipped,
                    &format!("{shown}  {}: {objection}", kind.copy),
                );
                return Ok(None);
            }
            Some((objection, false)) => {
                output.log(
                    Level::Warning,
                    Mark::Broken,
                    &format!("{shown}  {}: {objection}", kind.copy),
                );
                films.findings += 1;
                return Ok(None);
            }
            None => {}
        }

        output.log(
            Level::Info,
            Mark::Waiting,
            &format!("{shown}  a {} waits for you", kind.copy),
        );
        let copy_probe = waiting.get(sidecar::FACTS).unwrap_or(&Value::Null);
        let lines = (kind.facing)("video file", self.data, &numbers, self.size)
            .into_iter()
            .chain((kind.facing)("copy", &waiting, copy_probe, copy_facts.size));
        for line in lines {
            output.log(Level::Info, Mark::Plain, &line);
        }
        let question = format!("Replace the video file with the {}?", kind.copy);
        let yes = all
            || confirm(answers, &question, false).map_err(|error| {
                Stopped(format!("{shown}: no answer ({error}) — stopping here"))
            })?;
        if !yes {
            return Ok(Some(false));
        }

        // Forty films answered by hand are forty answers: they are told before the reason.
        let failed = |error: io::Error| {
            Stopped(format!("{}: {error} — stopping here", self.video.display()))
        };
        copies::move_over(&self.copy, self.video, kind.folder).map_err(failed)?;
        sidecar::write(
            &sidecar::path_for(self.video),
            &taken_over(self.data, waiting, kind),
        )
        .map_err(failed)?;
        tally.accepted += 1;
        output.log(
            Level::Info,
            Mark::Changing,
            &format!("{shown}  the {} took its place", kind.copy),
        );
        Ok(Some(true))
    }
}

/// The copy's sidecar as the film's: the film's history goes on, with a line for the review.
/// The film's ways back stay behind, they lead to bytes the copy does not have.
fn taken_over(film: &Value, mut copy: Value, kind: &Kind) -> Value {
    let lines = |data: &Value| match data.get(HISTORY) {
        Some(Value::Seq(lines)) => lines.clone(),
        _ => Vec::new(),
    };
    let mut history = lines(film);
    history.extend(lines(&copy));
    copy.set(HISTORY, Value::Seq(history));
    let line = Value::Map(vec![
        (Value::Str("at".into()), Value::Str(sidecar::now())),
        (Value::Str("took".into()), Value::Str(kind.name.into())),
    ]);
    sidecar::remember(&mut copy, &line, "review");
    copy
}

/// A copy made from a film that is no longer there, with its sidecar and, once empty, its folder.
fn throw_out(copy: &Path, folder: &str) -> io::Result<()> {
    fs::remove_file(copy)?;
    match fs::remove_file(sidecar::path_for(copy)) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    copies::clear_away(copy.parent().unwrap_or(Path::new(".")), folder)
}

/// Yes or no, with `default` for a bare Enter: asked again until the answer is one it knows.
pub fn confirm(answers: &mut impl BufRead, question: &str, default: bool) -> io::Result<bool> {
    let choice = if default { "[Y/n]" } else { "[y/N]" };
    loop {
        print!("{question} {choice}: ");
        io::stdout().flush()?;
        let mut line = String::new();
        if answers.read_line(&mut line)? == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        match line.trim().to_lowercase().as_str() {
            "y" | "yes" => return Ok(true),
            "n" | "no" => return Ok(false),
            "" => return Ok(default),
            _ => println!("Error: invalid input"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chapters::FOLDER;
    use crate::cli::{Extensions, Talk};
    use crate::collection::tests::scratch;
    use crate::{mp4, probe, verify};
    use std::fs;
    use std::path::PathBuf;

    const DATA: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data");

    fn key(name: &str) -> Value {
        Value::Str(name.into())
    }

    /// Gives this film a sidecar as `reel check` writes it: checked the quick way, then measured.
    fn measure(video: &Path, at: &str, finding: Option<&str>) {
        let facts = sidecar::video_facts(video).unwrap();
        let start = |version: i64| {
            vec![
                (key("at"), Value::Str(format!("{at}T06:00:00Z"))),
                (key("version"), Value::Int(version)),
            ]
        };
        let mut data = sidecar::initial_metadata();
        let mut health = start(verify::VERSION);
        health.push((key("level"), Value::Str("quick".into())));
        if let Some(error) = finding {
            health.push((key("error"), Value::Str(error.into())));
        }
        sidecar::put(&mut data, &facts, sidecar::HEALTH, Value::Map(health));
        if finding.is_none() {
            let mut measured = start(mp4::VERSION);
            measured.extend(probe::probe(video).unwrap().fields());
            sidecar::put(&mut data, &facts, sidecar::FACTS, Value::Map(measured));
        }
        sidecar::write(&sidecar::path_for(video), &data).unwrap();
    }

    /// A measured film `name` below `root`, and a measured chapter copy of it made from `copied`.
    fn waiting(root: &Path, name: &str, copied: &str) -> (PathBuf, PathBuf) {
        let video = root.join(name);
        fs::create_dir_all(video.parent().unwrap()).unwrap();
        fs::copy(Path::new(DATA).join("one-second.mp4"), &video).unwrap();
        measure(&video, "2026-08-10", None);
        let copy = copies::copy_path(&video, FOLDER);
        fs::create_dir_all(copy.parent().unwrap()).unwrap();
        fs::write(copy.parent().unwrap().join(".ignore"), "").unwrap();
        fs::copy(Path::new(DATA).join(copied), &copy).unwrap();
        measure(&copy, "2026-08-18", None);
        (video, copy)
    }

    /// The run over `path` with these answers typed: what it stopped on, the copies accepted,
    /// still waiting, not measured, and the findings.
    fn accepted(path: &Path, typed: &str) -> (Option<Stopped>, [usize; 4]) {
        let (stopped, counts, _) = reviewed(path, typed, false);
        (stopped, counts)
    }

    /// As `accepted`, with `--all` or not, and the copies thrown out by kind.
    fn reviewed(path: &Path, typed: &str, all: bool) -> (Option<Stopped>, [usize; 4], [usize; 2]) {
        let args = Review {
            path: Some(path.to_path_buf()),
            extensions: Extensions { wanted: None },
            all,
            talk: Talk {
                verbose: false,
                quiet: true,
            },
        };
        let output = Output::new(false, true, crate::output::Color::Never);
        let root = if path.is_dir() {
            path
        } else {
            path.parent().unwrap()
        };
        let mut films = Films::new(root, false, false, &output);
        let mut tally = Tally::default();
        let mut answers = typed.as_bytes();
        let wanted = config::Config::default().wanted(&args.extensions);
        let videos = videos_at(path, &wanted);
        let stopped = walk(&args, videos, &mut answers, &mut films, &mut tally).err();
        let counts = [
            tally.accepted,
            tally.declined,
            tally.unmeasured,
            films.findings,
        ];
        (stopped, counts, tally.outdated)
    }

    const CHAPTERED: &str = "one-second-with-chapters.mp4";

    /// A film with a finding below `root` and a measured repaired copy of it.
    fn repaired(root: &Path) -> (PathBuf, PathBuf) {
        let video = root.join("a.mp4");
        fs::copy(Path::new(DATA).join("one-second-with-cover.mp4"), &video).unwrap();
        measure(&video, "2026-08-10", Some("[mjpeg] EOI missing, emulating"));
        let copy = copies::copy_path(&video, crate::repair::FOLDER);
        fs::create_dir_all(copy.parent().unwrap()).unwrap();
        fs::copy(Path::new(DATA).join("one-second.mp4"), &copy).unwrap();
        measure(&copy, "2026-08-18", None);
        (video, copy)
    }

    /// A measured chapter copy beside this film.
    fn with_chapter_copy(video: &Path) -> PathBuf {
        let copy = copies::copy_path(video, FOLDER);
        fs::create_dir_all(copy.parent().unwrap()).unwrap();
        fs::copy(Path::new(DATA).join(CHAPTERED), &copy).unwrap();
        measure(&copy, "2026-08-18", None);
        copy
    }

    fn history(video: &Path) -> Vec<Value> {
        let data = sidecar::read(&sidecar::path_for(video)).unwrap();
        let Some(Value::Seq(lines)) = data.get(HISTORY) else {
            panic!("no history");
        };
        lines.clone()
    }

    #[test]
    fn a_repaired_copy_is_accepted_over_a_film_with_a_finding() {
        let root = scratch("accept_repair");
        let (video, copy) = repaired(&root);

        // The copy waiting in `.repair/` is no film of its own.
        assert_eq!(accepted(&root, "y\n"), (None, [1, 0, 0, 0]));
        assert_eq!(
            fs::read(&video).unwrap(),
            fs::read(Path::new(DATA).join("one-second.mp4")).unwrap()
        );
        assert!(!copy.parent().unwrap().exists());
        // the film's check with the finding, the copy's check, the review
        let lines = history(&video);
        assert_eq!(lines.len(), 3);
        assert_eq!(
            lines[0].get("error"),
            Some(&key("[mjpeg] EOI missing, emulating"))
        );
        assert_eq!(lines[2].get("did"), Some(&key("review")));
        assert_eq!(lines[2].get("took"), Some(&key("repair")));
    }

    #[test]
    fn with_both_copies_the_repair_comes_first_and_taking_it_puts_the_chapter_copy_out_of_date() {
        let root = scratch("review_both_repair");
        let (video, repair_copy) = repaired(&root);
        let chapter_copy = with_chapter_copy(&video);

        // One answer is enough: the chapter copy is never asked about.
        assert_eq!(reviewed(&root, "y\n", false), (None, [1, 0, 0, 0], [0, 1]));
        assert_eq!(
            fs::read(&video).unwrap(),
            fs::read(Path::new(DATA).join("one-second.mp4")).unwrap()
        );
        assert!(!repair_copy.parent().unwrap().exists());
        assert!(!chapter_copy.parent().unwrap().exists());
    }

    #[test]
    fn a_no_to_the_repair_offers_the_chapter_copy_and_taking_that_puts_the_repair_out_of_date() {
        let root = scratch("review_both_chapters");
        let (video, repair_copy) = repaired(&root);
        let chapter_copy = with_chapter_copy(&video);

        assert_eq!(
            reviewed(&root, "n\ny\n", false),
            // the repaired copy said no to is gone all the same, so it waits no longer
            (None, [1, 0, 0, 0], [1, 0])
        );
        assert_eq!(
            fs::read(&video).unwrap(),
            fs::read(Path::new(DATA).join(CHAPTERED)).unwrap()
        );
        assert!(!repair_copy.parent().unwrap().exists());
        assert!(!chapter_copy.parent().unwrap().exists());
    }

    #[test]
    fn two_noes_leave_both_copies_waiting() {
        let root = scratch("review_both_no");
        let (_, repair_copy) = repaired(&root);
        let chapter_copy = with_chapter_copy(&root.join("a.mp4"));

        assert_eq!(
            reviewed(&root, "\nn\n", false),
            (None, [0, 2, 0, 0], [0, 0])
        );
        assert!(repair_copy.exists() && chapter_copy.exists());
    }

    #[test]
    fn all_takes_every_checked_copy_without_asking_and_leaves_a_refused_one() {
        let root = scratch("review_all");
        let (video, _) = waiting(&root, "Film/a.mp4", CHAPTERED);
        let (_, broken) = waiting(&root, "Film/b.mp4", CHAPTERED);
        measure(&broken, "2026-08-18", Some("bent"));

        assert_eq!(reviewed(&root, "", true), (None, [1, 0, 0, 1], [0, 0]));
        assert_eq!(
            fs::read(&video).unwrap(),
            fs::read(Path::new(DATA).join(CHAPTERED)).unwrap()
        );
        assert!(broken.exists());
    }

    #[test]
    fn a_yes_puts_the_copy_and_its_sidecar_where_the_film_was_and_the_folder_goes() {
        for typed in ["y\n", "maybe\nYES\n"] {
            let root = scratch("accept_yes");
            let (video, copy) = waiting(&root, "Film/a.mp4", CHAPTERED);
            let record = sidecar::read(&sidecar::path_for(&copy)).unwrap();

            assert_eq!(accepted(&root, typed), (None, [1, 0, 0, 0]), "{typed:?}");

            assert_eq!(
                fs::read(&video).unwrap(),
                fs::read(Path::new(DATA).join(CHAPTERED)).unwrap()
            );
            let facts = sidecar::video_facts(&video).unwrap();
            let data = sidecar::read(&sidecar::path_for(&video)).unwrap();
            for block in [sidecar::FILE, sidecar::FACTS, sidecar::HEALTH] {
                assert_eq!(data.get(block), record.get(block), "{block}");
            }
            assert!(sidecar::describes_file(
                data.get(sidecar::FILE).unwrap(),
                &facts
            ));
            assert!(!copy.parent().unwrap().exists());
        }
    }

    #[test]
    fn a_no_or_just_enter_leaves_both_files_where_they_are() {
        for typed in ["n\n", "\n"] {
            let root = scratch("accept_no");
            let (video, copy) = waiting(&root, "Film/a.mp4", CHAPTERED);

            assert_eq!(accepted(&root, typed), (None, [0, 1, 0, 0]), "{typed:?}");
            assert_eq!(
                fs::read(&video).unwrap(),
                fs::read(Path::new(DATA).join("one-second.mp4")).unwrap()
            );
            assert!(copy.exists() && sidecar::path_for(&copy).exists());
        }
    }

    #[test]
    fn no_answer_at_all_stops_the_run_and_moves_nothing() {
        let root = scratch("accept_eof");
        let (_, copy) = waiting(&root, "Film/a.mp4", CHAPTERED);

        let (stopped, counts) = accepted(&root, "");
        assert!(stopped.unwrap().0.contains("no answer"));
        assert_eq!(counts, [0, 0, 0, 0]);
        assert!(copy.exists());
    }

    #[test]
    fn a_copy_nobody_has_measured_is_counted_and_never_offered() {
        let root = scratch("accept_unmeasured");
        let (_, copy) = waiting(&root, "Film/a.mp4", CHAPTERED);
        fs::remove_file(sidecar::path_for(&copy)).unwrap();
        let (_, other) = waiting(&root, "Film/b.mp4", CHAPTERED);
        // Written again after it was measured: the entries describe a different file.
        fs::write(&other, "changed").unwrap();

        assert_eq!(accepted(&root, ""), (None, [0, 0, 2, 0]));
        assert!(copy.exists() && other.exists());
    }

    #[test]
    fn a_copy_with_a_finding_or_another_film_in_it_is_refused() {
        let root = scratch("accept_refused");
        let (_, broken) = waiting(&root, "Film/a.mp4", CHAPTERED);
        measure(&broken, "2026-08-18", Some("bent"));
        let (_, other) = waiting(&root, "Film/b.mp4", "one-second-of-motion.mp4");

        assert_eq!(accepted(&root, ""), (None, [0, 0, 0, 2]));
        assert!(broken.exists() && other.exists());
        let film = copies::read_the_film(&root.join("Film/b.mp4")).unwrap();
        let data = sidecar::read(&sidecar::path_for(&other)).unwrap();
        let facts = sidecar::video_facts(&other).unwrap();
        assert_eq!(
            copies::not_ready(&data, &facts, &film),
            Some((
                "width is 320 in the copy, 128 in the video file".into(),
                false
            ))
        );
    }

    #[test]
    fn a_film_named_on_its_own_is_taken_even_in_a_marked_folder() {
        let root = scratch("accept_single");
        let (video, _) = waiting(&root, "Film/a.mp4", CHAPTERED);
        let (other, other_copy) = waiting(&root, "Film/b.mp4", CHAPTERED);
        fs::write(root.join("Film").join(crate::collection::IGNORE), "").unwrap();

        assert_eq!(accepted(&video, "y\n"), (None, [1, 0, 0, 0]));
        assert_eq!(
            fs::read(&video).unwrap(),
            fs::read(Path::new(DATA).join(CHAPTERED)).unwrap()
        );
        assert!(other_copy.exists() && other.exists());
        assert!(
            other_copy.parent().unwrap().exists(),
            "another copy still waits"
        );
    }
}

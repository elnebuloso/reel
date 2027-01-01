use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn reel(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_reel"))
        .args(args)
        .output()
        .expect("reel runs")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

const DATA: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data");

#[test]
fn version_prints_the_version_from_cargo_toml() {
    let result = reel(&["--version"]);

    assert!(result.status.success());
    assert_eq!(
        stdout(&result).trim(),
        format!("reel {}", env!("CARGO_PKG_VERSION"))
    );
}

#[test]
fn help_lists_every_command() {
    let help = stdout(&reel(&["--help"]));

    for command in [
        "run", "check", "chapters", "repair", "review", "status", "browser", "show", "undo",
    ] {
        assert!(
            help.lines()
                .any(|line| line.trim_start().starts_with(&format!("{command} "))),
            "{command} missing from:\n{help}"
        );
    }
}

#[test]
fn each_command_offers_its_options() {
    let walking = ["--ext", "--dry-run", "--verbose", "-v", "--quiet", "-q"];
    let reviewing = ["--ext", "--all", "--verbose", "-v", "--quiet", "-q"];
    let looking = ["--verbose", "-v", "--quiet", "-q"];
    for (command, options) in [
        ("check", &walking[..]),
        ("chapters", &walking[..]),
        ("repair", &walking[..]),
        ("review", &reviewing[..]),
        ("show", &looking[..]),
        ("browser", &["--port", "--host", "--ext", "-v", "-q"][..]),
    ] {
        let help = stdout(&reel(&[command, "--help"]));
        for option in options {
            assert!(help.contains(option), "{command} lacks {option}");
        }
    }
}

#[test]
fn verbose_and_quiet_together_are_rejected() {
    let result = reel(&["check", DATA, "-v", "-q"]);

    assert!(!result.status.success());
    let said = stderr(&result);
    assert!(
        said.contains("--verbose") && said.contains("--quiet"),
        "{said}"
    );
}

#[test]
fn review_without_a_terminal_does_not_start() {
    // `output()` hands the child no stdin, so nobody is there to answer.
    let result = reel(&["review", DATA]);

    assert_eq!(result.status.code(), Some(2));
    assert_eq!(
        said(&result),
        [
            "✗ no terminal — review asks, and an answer has to come from somebody \
             (reel review --all takes every checked copy without asking)"
        ]
    );
}

#[test]
fn review_outside_a_collection_says_how_to_start() {
    let folder = scratch("review_nowhere");

    let result = Command::new(env!("CARGO_BIN_EXE_reel"))
        .args(["review", "--all"])
        .current_dir(&folder)
        .output()
        .expect("reel runs");

    assert_eq!(result.status.code(), Some(2));
    assert_eq!(
        said(&result),
        ["✗ No reel folder found. To start: reel run /path/to/collection"]
    );
}

#[test]
fn show_refuses_a_path_that_does_not_exist() {
    let result = reel(&["show", "/nonexistent/film.mp4"]);

    assert_eq!(result.status.code(), Some(2));
    assert!(stderr(&result).contains("does not exist"));
}

/// A fresh empty folder for one test of this run.
fn scratch(test: &str) -> PathBuf {
    let folder = std::env::temp_dir()
        .join(format!("reel-cli-{}", std::process::id()))
        .join(test);
    let _ = fs::remove_dir_all(&folder);
    fs::create_dir_all(&folder).unwrap();
    folder
}

fn film_bytes(name: &str) -> Vec<u8> {
    fs::read(format!("{DATA}/{name}")).unwrap()
}

/// What was said, without the time each line carries off a terminal, and with the time the run
/// took written as `T`.
fn said(output: &Output) -> Vec<String> {
    said_with_starts(output)
        .into_iter()
        .filter(|line| !line.contains("  started · "))
        .collect()
}

/// `said`, with the line that tells each film's start.
fn said_with_starts(output: &Output) -> Vec<String> {
    let stamp = regex::Regex::new(STAMP).unwrap();
    let took = regex::Regex::new(r" in [0-9.]+ s$").unwrap();
    // The cores of the machine the test runs on.
    let cores = regex::Regex::new(r"jobs=[0-9]+ \(default\)").unwrap();
    // How long a film's read took and how fast, measured anew on every run.
    let pace = regex::Regex::new(r" · [0-9][0-9a-z. ]* · [0-9.]+ MB/s").unwrap();
    stdout(output)
        .lines()
        .map(|line| {
            assert!(line.is_empty() || stamp.is_match(line), "no time: {line:?}");
            let line = stamp.replace(line, "");
            let line = pace.replace(&line, "");
            let line = cores.replace(&line, "jobs=N (default)");
            took.replace(&line, " in T").into_owned()
        })
        .collect()
}

/// The time in front of a line off a terminal: ISO 8601 to the second, with the offset.
const STAMP: &str = r"^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}[+-][0-9]{2}:[0-9]{2} ";

fn sidecar(video: &Path) -> String {
    fs::read_to_string(format!("{}.reel", video.display())).unwrap()
}

/// The sidecar without the lines that change from run to run.
fn steady(text: &str) -> String {
    text.lines()
        .filter(|line| {
            let line = line.trim_start();
            !line.starts_with("at: ")
                && !line.starts_with("- at: ")
                && !line.starts_with("seconds: ")
        })
        .map(|line| format!("{line}\n"))
        .collect()
}

fn check(folder: &Path, more: &[&str]) -> Output {
    let mut args = vec!["check", folder.to_str().unwrap()];
    args.extend(more);
    reel(&args)
}

/// The film with `moov` moved in front of `mdat`, chunk offsets shifted along, so cutting off
/// its end takes media data and leaves the index whole.
fn moov_first(bytes: &[u8]) -> Vec<u8> {
    let at = bytes.windows(4).position(|w| w == b"moov").unwrap() - 4;
    let mut moov = bytes[at..].to_vec();
    let shift = moov.len() as u32;
    let mut search = 0;
    while let Some(found) = moov[search..].windows(4).position(|w| w == b"stco") {
        let body = search + found + 4;
        let count = u32::from_be_bytes(moov[body + 4..body + 8].try_into().unwrap()) as usize;
        for entry in 0..count {
            let field = body + 8 + entry * 4;
            let offset = u32::from_be_bytes(moov[field..field + 4].try_into().unwrap());
            moov[field..field + 4].copy_from_slice(&(offset + shift).to_be_bytes());
        }
        search = body;
    }
    // ftyp and free stay in front, 40 bytes in every test film
    [&bytes[..40], &moov[..], &bytes[40..at]].concat()
}

/// A film with 200 bytes in the middle of its picture data turned over.
fn bent(folder: &Path) -> PathBuf {
    let video = folder.join("a.mp4");
    let mut bytes = film_bytes("one-second-of-motion.mp4");
    let start = (bytes.len() as f64 * 0.45) as usize;
    for byte in &mut bytes[start..start + 200] {
        *byte ^= 0xFF;
    }
    fs::write(&video, bytes).unwrap();
    video
}

#[test]
fn show_tells_each_complaint_with_its_time_and_track_and_writes_nothing() {
    let folder = scratch("show");
    let video = bent(&folder);

    let result = reel(&["show", video.to_str().unwrap()]);

    assert_eq!(result.status.code(), Some(1));
    assert_eq!(
        said(&result),
        [
            "! not checked · no sidecar yet, reel has never checked this video file",
            "",
            "Full check now",
            "✗ track 0 (video, h264)",
            "    00:00:00.48  [h264] error while decoding MB 2 6, bytestream 256",
            "    00:00:00.48  [vist#0:0/h264] corrupt decoded frame",
            "✓ Read a.mp4 in T",
            "",
            "  ! not checked  1",
            "  ✗ complaints   2",
            "",
            &format!(
                "Next: reel check {}  (records the video file in its sidecar)",
                folder.display()
            ),
        ]
    );
    assert_eq!(fs::read_dir(&folder).unwrap().count(), 1);
}

/// What was said, with every time of day written as `WHEN`.
fn said_whenever(output: &Output) -> Vec<String> {
    let moment = regex::Regex::new(r"[0-9]{4}-[0-9]{2}-[0-9]{2} [0-9]{2}:[0-9]{2}").unwrap();
    said(output)
        .iter()
        .map(|line| moment.replace_all(line, "WHEN").into_owned())
        .collect()
}

#[test]
fn show_tells_a_damaged_film_from_its_sidecar_and_with_no_check_does_not_read_the_film() {
    let folder = scratch("show_damaged");
    let video = bent(&folder);
    check(&folder, &["--level", "full"]);
    // Healed behind reel's back, size and mtime kept: only a read of the film would notice.
    let mtime = fs::metadata(&video).unwrap().modified().unwrap();
    fs::write(&video, film_bytes("one-second-of-motion.mp4")).unwrap();
    fs::File::options()
        .write(true)
        .open(&video)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
    let before = sidecar(&video);

    let result = reel(&["show", "--no-check", video.to_str().unwrap()]);

    assert_eq!(result.status.code(), Some(1));
    assert_eq!(
        said_whenever(&result),
        [
            "✗ damaged · full check WHEN",
            "     1×  [h264] error while decoding MB 2 6, bytestream 256",
            "     1×  [vist#0:0/h264] corrupt decoded frame",
            "  no repair: the picture itself is damaged, only a fresh copy of the video file helps: \
             [h264] error while decoding MB 2 6, bytestream 256",
            "",
            "Video file",
            "  19.6 kB",
            "  no facts entry yet",
            "  no checksum yet · a structure or full check takes one",
            "",
            "History",
            "  WHEN  check  full  ✗ [h264] error while decoding MB 2 6, bytestream 256",
            "✓ Read the sidecar of a.mp4 in T",
            "",
            "  ✗ known findings  1",
        ]
    );
    assert_eq!(sidecar(&video), before);
}

#[test]
fn show_with_no_check_of_a_healthy_film_tells_its_facts_and_that_nothing_is_to_do() {
    let folder = scratch("show_healthy");
    let video = folder.join("a.mp4");
    fs::write(&video, film_bytes("one-second-of-motion.mp4")).unwrap();
    check(&folder, &[]);

    let result = reel(&["show", "--no-check", video.to_str().unwrap()]);

    assert_eq!(result.status.code(), Some(0));
    assert_eq!(
        said_whenever(&result),
        [
            "✓ healthy · structure check WHEN",
            "",
            "Video file",
            "  1.0 s · h264 320×180 · 19.6 kB",
            "  0 audio tracks · 0 subtitle tracks · 0 chapters",
            "  checksum since WHEN · a bitrot check compares it",
            "",
            "History",
            "  WHEN  check  structure",
            "✓ All healthy. Nothing to do.",
        ]
    );
}

#[test]
fn check_gives_an_intact_film_its_sidecar_and_leaves_it_alone_the_next_time() {
    let folder = scratch("intact");
    let video = folder.join("Film/a.mp4");
    fs::create_dir_all(video.parent().unwrap()).unwrap();
    fs::write(&video, film_bytes("one-second-of-motion.mp4")).unwrap();
    // Named after the film and none of ours.
    let foreign = folder.join("Film/a.mp4.yaml");
    fs::write(&foreign, "schema: 1\n").unwrap();

    let first = check(&folder, &[]);

    assert!(first.status.success());
    assert_eq!(fs::read_to_string(&foreign).unwrap(), "schema: 1\n");
    assert_eq!(
        said(&first),
        [
            "✓ Film/a.mp4  healthy (structure check, facts, new sidecar)",
            "✓ Checked 1 video file (structure) in T",
            "",
            "  → sidecars created     1",
            "  ✓ checked (structure)  1",
            "  ✓ facts read           1",
            "",
            "✓ All healthy. Nothing to do.",
        ]
    );
    let mtime = sidecar_mtime(&video);
    let tool = format!("  tool: reel {}\n", env!("CARGO_PKG_VERSION"));
    assert_eq!(
        steady(&sidecar(&video)),
        format!(
            "reel: 1\nfile:\n  size: 19565\n  mtime: '{mtime}'\n  checksum:\n    \
             algorithm: xxh3-128\n    value: bcc66d440f4cdcb06f3348705642b7b6\nfacts:\n  version: 1\n{tool}  \
             duration: 1\n  codec: h264\n  width: 320\n  height: 180\n  audio: 0\n  \
             subtitles: 0\n  chapters: 0\nhealth:\n  version: 3\n{tool}  level: structure\n\
             history:\n  did: check\n  level: structure\n"
        )
    );

    let before = sidecar(&video);
    let second = check(&folder, &["-v"]);
    assert_eq!(sidecar(&video), before);
    assert_eq!(
        said(&second),
        ["· Film/a.mp4  unchanged", "✓ All healthy. Nothing to do.",]
    );
}

fn sidecar_mtime(video: &Path) -> String {
    let modified: chrono::DateTime<chrono::Utc> =
        fs::metadata(video).unwrap().modified().unwrap().into();
    modified.format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

#[test]
fn a_cut_off_film_is_a_finding_that_ends_the_chain_and_stands() {
    let folder = scratch("cut_off");
    let video = folder.join("a.mp4");
    let whole = moov_first(&film_bytes("one-second-of-motion.mp4"));
    fs::write(&video, &whole[..whole.len() - 5000]).unwrap();

    let first = check(&folder, &[]);

    assert_eq!(first.status.code(), Some(1));
    let text = sidecar(&video);
    assert!(text.contains("  error: '"), "{text}");
    assert!(
        text.contains("text: '[mov,mp4,m4a,3gp,3g2,mj2] stream 0, offset 0x3949: partial file'"),
        "{text}"
    );
    assert!(!text.contains("facts:"), "{text}");
    let lines = said(&first);
    assert!(lines[0].starts_with("✗ a.mp4  ["), "{lines:?}");
    assert_eq!(
        lines[1..],
        [
            "✓ Checked 1 video file (structure) in T",
            "",
            "  ✗ new findings      1",
            "  → sidecars created  1",
            "",
            &format!("Next: reel show {}  (1 new finding)", video.display()),
        ]
    );

    let second = check(&folder, &["-v"]);
    assert_eq!(sidecar(&video), text);
    assert_eq!(
        said(&second),
        [
            "· a.mp4  has a finding",
            "✓ Checked 1 video file (structure) in T",
            "",
            "  ✗ known findings  1",
            "",
            &format!("Next: reel show {}  (1 known finding)", video.display()),
        ]
    );
}

#[test]
fn a_bent_nal_length_is_named_in_ffmpegs_words() {
    let folder = scratch("bent_nal");
    let video = folder.join("a.mp4");
    let mut bytes = film_bytes("one-second-of-motion.mp4");
    // the length field of the first NAL unit of the first sample, which starts at 48
    bytes[48..52].copy_from_slice(&0x7FFF_FFFFu32.to_be_bytes());
    fs::write(&video, bytes).unwrap();

    check(&folder, &[]);

    let text = steady(&sidecar(&video));
    let tail = &text[text.find("  error:").unwrap()..text.find("history:").unwrap()];
    assert_eq!(
        tail,
        "  error: '[h264] Invalid NAL unit size (2147483647 > 3061).'\n  messages:\n  \
         - count: 1\n    text: '[h264] Invalid NAL unit size (2147483647 > 3061).'\n  \
         - count: 1\n    text: '[h264] Error splitting the input into NAL units.'\n  \
         - count: 1\n    text: '[vist#0:0/h264] Error submitting packet to decoder: Invalid data \
         found\n      when processing input'\n"
    );
}

#[test]
fn a_dry_run_writes_nothing_and_counts_what_lies_ahead() {
    let folder = scratch("dry_run");
    fs::write(folder.join("a.mp4"), film_bytes("one-second.mp4")).unwrap();
    fs::write(folder.join("b.mp4"), film_bytes("one-second.mp4")).unwrap();
    fs::write(folder.join("b.mp4.reel"), "reel: 1\n").unwrap();
    fs::write(folder.join("gone.mp4.reel"), "reel: 1\n").unwrap();

    let result = check(&folder, &["--dry-run"]);

    assert!(result.status.success());
    assert!(!folder.join("a.mp4.reel").exists());
    assert_eq!(sidecar(&folder.join("b.mp4")), "reel: 1\n");
    assert!(folder.join("gone.mp4.reel").exists());
    assert_eq!(
        said(&result),
        [
            "→ a.mp4.reel  would be created",
            "→ b.mp4  would do: structure check, facts",
            "→ gone.mp4.reel  the video file is gone, sidecar would be removed",
            "✓ Would check 2 video files (structure) in T",
            "",
            "  → sidecars to create                    1",
            "  → sidecars to remove (video file gone)  1",
            "  → to check (structure)                  1",
            "  → facts to read                         1",
            "",
            &format!("Next: reel check {}  (to write it)", folder.display()),
        ]
    );
}

#[test]
fn the_sidecar_of_a_film_that_has_gone_is_taken_away() {
    let folder = scratch("gone");
    fs::write(folder.join("gone.mp4.reel"), "reel: 1\n").unwrap();
    // Not ours: only the ending `.reel` is.
    fs::write(folder.join("left.mp4.yaml"), "schema: 1\n").unwrap();

    let result = check(&folder, &[]);

    assert!(!folder.join("gone.mp4.reel").exists());
    assert!(folder.join("left.mp4.yaml").exists());
    assert_eq!(
        said(&result),
        [
            "→ gone.mp4.reel  the video file is gone, sidecar removed",
            "✓ Checked 0 video files (structure) in T",
            "",
            "  → sidecars removed (video file gone)  1",
            "",
            "✓ All healthy. Nothing to do.",
        ]
    );
}

#[test]
fn a_sidecar_that_cannot_be_written_stops_the_run_and_still_tells_the_tally() {
    let folder = scratch("read_only");
    fs::write(folder.join("a.mp4"), film_bytes("one-second.mp4")).unwrap();
    fs::write(folder.join("a.mp4.reel"), "reel: 1\n").unwrap();
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o555)).unwrap();
    // root (as in the CI container) writes through 0555, so the failure cannot be staged
    if fs::write(folder.join("probe"), "").is_ok() {
        eprintln!("skipped: this user writes into a read-only folder");
        return;
    }

    let result = check(&folder, &[]);
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o755)).unwrap();

    assert_eq!(result.status.code(), Some(2));
    let lines = said(&result);
    assert!(
        lines[0].starts_with("✗ ") && lines[0].contains("Permission denied"),
        "{lines:?}"
    );
    assert!(lines[1].starts_with("✗ Stopped after "), "{lines:?}");
}

#[test]
fn a_sidecar_of_a_newer_format_is_a_finding_left_as_it_is_and_the_run_goes_on() {
    let folder = scratch("foreign");
    fs::write(folder.join("a.mp4"), film_bytes("one-second.mp4")).unwrap();
    let newer = "reel: 2\nfile:\n  size: 1\nwhatever: [1, 2]\n";
    fs::write(folder.join("a.mp4.reel"), newer).unwrap();
    fs::write(folder.join("b.mp4"), film_bytes("one-second.mp4")).unwrap();

    let result = check(&folder, &[]);

    assert_eq!(result.status.code(), Some(1));
    assert_eq!(sidecar(&folder.join("a.mp4")), newer);
    assert!(sidecar(&folder.join("b.mp4")).contains("facts:"));
    assert_eq!(
        said(&result),
        [
            "✗ a.mp4.reel  written by a newer reel – update reel".to_string(),
            "✓ b.mp4  healthy (structure check, facts, new sidecar)".to_string(),
            "✓ Checked 2 video files (structure) in T".to_string(),
            String::new(),
            "  ✗ new findings         1".to_string(),
            "  → sidecars created     1".to_string(),
            "  ✓ checked (structure)  1".to_string(),
            "  ✓ facts read           1".to_string(),
            String::new(),
            format!(
                "Next: reel show {}  (1 new finding)",
                folder.join("a.mp4").display()
            ),
        ]
    );
}

#[test]
fn a_matroska_film_is_verified_and_probed_like_an_mp4() {
    let folder = scratch("matroska");
    let video = folder.join("a.mkv");
    fs::write(&video, film_bytes("one-second-of-motion.mkv")).unwrap();

    let result = check(&folder, &["--ext", "mkv"]);

    assert!(result.status.success());
    let text = sidecar(&video);
    assert!(text.contains("health:\n"), "{text}");
    assert!(!text.contains("error:"), "{text}");
    assert!(
        text.contains(
            "  duration: 1\n  codec: hevc\n  width: 320\n  height: 180\n  audio: 0\n  \
             subtitles: 0\n  chapters: 0\n"
        ),
        "{text}"
    );
    assert_eq!(
        said(&result)[0],
        "✓ a.mkv  healthy (structure check, facts, new sidecar)"
    );
}

#[test]
fn a_full_check_makes_a_structure_entry_full_and_a_structure_check_leaves_a_full_one_alone() {
    let folder = scratch("quick_to_deep");
    let video = folder.join("a.mp4");
    fs::write(&video, film_bytes("one-second-of-motion.mp4")).unwrap();
    check(&folder, &[]);
    let quick = sidecar(&video);

    let deep = check(&folder, &["--level", "full"]);

    assert_eq!(
        said(&deep),
        [
            "✓ a.mp4  healthy (full check)",
            "✓ Checked 1 video file (full) in T",
            "",
            "  ✓ checked (full)  1",
            "",
            "✓ All healthy. Nothing to do.",
        ]
    );
    let text = sidecar(&video);
    assert!(
        steady(&text).contains("  level: full\nhistory:\n"),
        "{text}"
    );
    assert!(text.contains("  level: full\n  seconds: "), "{text}");
    // facts were current, so only the health entry and a history line are new
    let facts = |text: &str| text[..text.find("health:").unwrap()].to_string();
    assert_eq!(facts(&text), facts(&quick));
    assert_eq!(text.matches("did: check").count(), 2, "{text}");

    let again = check(&folder, &["-v"]);
    assert_eq!(sidecar(&video), text);
    assert_eq!(
        said(&again),
        ["· a.mp4  unchanged", "✓ All healthy. Nothing to do.",]
    );
}

#[test]
fn a_bend_inside_the_picture_data_is_found_only_by_the_full_check() {
    let folder = scratch("deep_only");
    let video = folder.join("a.mp4");
    let mut bytes = film_bytes("one-second.mp4");
    for byte in &mut bytes[1000..2000] {
        *byte ^= 0xFF;
    }
    fs::write(&video, bytes).unwrap();

    let quick = check(&folder, &[]);
    assert_eq!(
        said(&quick).last().unwrap(),
        "✓ All healthy. Nothing to do."
    );
    assert!(sidecar(&video).contains("  level: structure\n"));

    let deep = check(&folder, &["--level", "full"]);
    assert_eq!(said(&deep)[3], "  ✗ new findings  1");
    let text = sidecar(&video);
    assert!(text.contains("  level: full\n"), "{text}");
    assert!(
        text.contains("  error: '[h264] top block unavailable for requested intra mode -1'"),
        "{text}"
    );
}

/// A healthy film and a bent one, side by side.
fn healthy_and_bent(test: &str) -> PathBuf {
    let folder = scratch(test);
    fs::write(folder.join("a.mp4"), film_bytes("one-second-of-motion.mp4")).unwrap();
    let mut bytes = film_bytes("one-second-of-motion.mp4");
    bytes[48..52].copy_from_slice(&0x7FFF_FFFFu32.to_be_bytes());
    fs::write(folder.join("b.mp4"), bytes).unwrap();
    folder
}

#[test]
fn check_speaks_in_symbols_without_colour_and_without_a_progress_line_off_a_terminal() {
    let folder = healthy_and_bent("plain");

    let result = check(&folder, &[]);

    assert_eq!(stderr(&result), "", "no progress line without a terminal");
    assert_eq!(
        said_with_starts(&result)[..2],
        [
            "→ a.mp4  started · 19.6 kB · structure check",
            "✓ a.mp4  healthy (structure check, facts, new sidecar)",
        ]
    );
    let done = stdout(&result).lines().nth(1).unwrap().to_string();
    assert!(done.ends_with(" MB/s"), "how long and how fast: {done}");
    assert_eq!(
        said(&result),
        [
            "✓ a.mp4  healthy (structure check, facts, new sidecar)".to_string(),
            "✗ b.mp4  [h264] Invalid NAL unit size (2147483647 > 3061).".to_string(),
            "✓ Checked 2 video files (structure) in T".to_string(),
            String::new(),
            "  ✗ new findings         1".to_string(),
            "  → sidecars created     2".to_string(),
            "  ✓ checked (structure)  1".to_string(),
            "  ✓ facts read           1".to_string(),
            String::new(),
            format!(
                "Next: reel show {}  (1 new finding)",
                folder.join("b.mp4").display()
            ),
        ]
    );
    let again = check(&folder, &[]);
    assert_eq!(
        said(&again),
        [
            "✓ Checked 2 video files (structure) in T",
            "",
            "  · unchanged       1",
            "  ✗ known findings  1",
            "",
            &format!(
                "Next: reel show {}  (1 known finding)",
                folder.join("b.mp4").display()
            ),
        ]
    );
}

#[test]
fn check_colours_when_asked_to_even_off_a_terminal() {
    let folder = healthy_and_bent("colour");

    let result = check(&folder, &["--color", "always"]);

    assert_eq!(stderr(&result), "");
    assert_eq!(
        said(&result),
        [
            "\x1b[32m✓\x1b[0m a.mp4  healthy (structure check, facts, new sidecar)".to_string(),
            "\x1b[31m✗ b.mp4  [h264] Invalid NAL unit size (2147483647 > 3061).\x1b[0m".to_string(),
            "\x1b[32m✓\x1b[0m Checked 2 video files (structure) in T".to_string(),
            String::new(),
            "  \x1b[31m✗ new findings         1\x1b[0m".to_string(),
            "  \x1b[34m→\x1b[0m sidecars created     2".to_string(),
            "  \x1b[32m✓\x1b[0m checked (structure)  1".to_string(),
            "  \x1b[32m✓\x1b[0m facts read           1".to_string(),
            String::new(),
            format!(
                "\x1b[1mNext:\x1b[0m reel show {}  (1 new finding)",
                folder.join("b.mp4").display()
            ),
        ]
    );
    let again = Command::new(env!("CARGO_BIN_EXE_reel"))
        .args(["check", folder.to_str().unwrap(), "--color", "auto"])
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    assert!(!stdout(&again).contains('\x1b'), "{}", stdout(&again));
}

#[test]
fn help_lists_the_commands_in_their_groups_and_every_value_with_its_default() {
    let help = stdout(&reel(&["--help"]));

    let daily = help.find("\nDaily:\n").expect(&help);
    let steps = help.find("\nSingle steps:\n").expect(&help);
    let options = help.find("\nOptions:\n").expect(&help);
    assert!(daily < steps && steps < options, "{help}");
    for command in ["status ", "review ", "show ", "undo "] {
        let at = help.find(&format!("\n  {command}")).expect(command);
        assert!(
            daily < at && at < steps,
            "{command} not under Daily:\n{help}"
        );
    }
    for command in ["check ", "chapters ", "repair "] {
        let at = help.find(&format!("\n  {command}")).expect(command);
        assert!(
            steps < at && at < options,
            "{command} not under Single steps:\n{help}"
        );
    }
    assert!(help.contains("[default: auto]"), "{help}");
    let exit_codes = help
        .find("\nExit codes, the same for every command:\n")
        .expect(&help);
    assert!(options < exit_codes, "{help}");
    assert!(!help.contains('\x1b'), "{help}");
    assert!(stdout(&reel(&["--color", "always", "--help"])).contains("\x1b[1m"));
    let check = stdout(&reel(&["check", "--help"]));
    assert!(check.contains("and without that `mp4`"), "{check}");
}

/// A sidecar whose film was checked by ffmpeg and not by reel: without a checksum, and with a
/// kind of history no command writes.
fn sidecar_of_ffmpeg(video: &Path) -> String {
    let size = fs::metadata(video).unwrap().len();
    let mtime = sidecar_mtime(video);
    format!(
        "reel: 1\nfile:\n  size: {size}\n  mtime: '{mtime}'\nfacts:\n  \
         at: '2026-12-22T15:33:36Z'\n  version: 1\n  tool: ffprobe 6.1.1\n  duration: 1\n  \
         codec: h264\n  width: 320\n  height: 180\n  audio: 0\n  subtitles: 0\n  chapters: 1\n\
         health:\n  at: '2026-12-22T15:29:30Z'\n  version: 3\n  tool: ffmpeg 6.1.1\n  \
         level: full\nhistory:\n- at: '2026-12-22T15:29:30Z'\n  did: migrate\n  level: full\n"
    )
}

#[test]
fn a_check_by_ffmpeg_in_the_sidecar_stands_and_only_the_checksum_is_added() {
    let folder = scratch("checked_by_ffmpeg");
    let video = folder.join("a.mp4");
    fs::write(&video, film_bytes("one-second-of-motion.mp4")).unwrap();
    let before = sidecar_of_ffmpeg(&video);
    fs::write(folder.join("a.mp4.reel"), &before).unwrap();

    let status = said(&reel(&["status", folder.to_str().unwrap()]));
    assert!(
        status.iter().any(|line| line.starts_with("  ✓ healthy ")),
        "{status:?}"
    );
    let show = said_whenever(&reel(&["show", video.to_str().unwrap()]));
    assert_eq!(show[0], "✓ healthy · full check WHEN");
    assert!(
        show.contains(&"  WHEN  migrate  full".to_string()),
        "{show:?}"
    );

    let checked = check(&folder, &["--level", "full"]);

    assert_eq!(
        said(&checked)[0],
        "✓ a.mp4  checksum taken, guarded against bitrot from now on"
    );
    let after = sidecar(&video);
    assert!(after.contains("  checksum:\n"), "{after}");
    let kept = &before[before.find("facts:").unwrap()..];
    assert!(after.contains(kept), "{after}");
    assert_eq!(
        said(&check(&folder, &["--level", "full"])),
        ["✓ All healthy. Nothing to do."]
    );
}

#[test]
fn a_sidecar_without_its_format_is_set_aside_and_the_film_measured_anew() {
    let folder = scratch("broken");
    let video = folder.join("a.mp4");
    fs::write(&video, film_bytes("one-second-of-motion.mp4")).unwrap();
    fs::write(folder.join("a.mp4.reel"), "file: {}\n").unwrap();

    let result = check(&folder, &[]);

    assert!(result.status.success());
    assert_eq!(
        said(&result)[..2],
        [
            "→ a.mp4.reel  no reel key, set aside as a.mp4.reel.broken, measuring anew",
            "✓ a.mp4  healthy (structure check, facts, new sidecar)",
        ]
    );
    assert_eq!(
        fs::read_to_string(folder.join("a.mp4.reel.broken")).unwrap(),
        "file: {}\n"
    );
    assert!(sidecar(&video).contains("facts:"));
}

#[test]
fn a_waiting_copy_is_measured_beside_its_film_and_counts_as_no_film() {
    let folder = scratch("waiting_copy");
    fs::write(folder.join("a.mp4"), film_bytes("one-second.mp4")).unwrap();
    fs::create_dir(folder.join(".chapters")).unwrap();
    let copy = folder.join(".chapters/a.mp4");
    fs::write(&copy, film_bytes("one-second-with-chapters.mp4")).unwrap();

    let result = check(&folder, &[]);

    assert_eq!(
        said(&result)[..3],
        [
            "✓ a.mp4  healthy (structure check, facts, new sidecar)",
            "✓ .chapters/a.mp4  healthy (structure check, facts, new sidecar)",
            "✓ Checked 1 video file and 1 waiting copy (structure) in T",
        ]
    );
    assert!(sidecar(&copy).contains("facts:"));
}

#[test]
fn films_checked_at_once_are_told_in_the_order_of_one_after_the_other() {
    let folder = scratch("films_at_once");
    let mut expected = Vec::new();
    for n in 0..12 {
        // a bent one in between: a finding must not stop the others or move its line
        let name = if n == 5 {
            "one-second-with-cover.mp4"
        } else {
            "one-second.mp4"
        };
        fs::write(folder.join(format!("f{n:02}.mp4")), film_bytes(name)).unwrap();
        expected.push(if n == 5 {
            "✗ f05.mp4  [mov,mp4,m4a,3gp,3g2,mj2] stream 0, timescale not set".to_string()
        } else {
            format!("✓ f{n:02}.mp4  healthy (full check, facts, new sidecar)")
        });
    }

    let result = check(&folder, &["--level", "full", "--jobs", "5"]);

    let told = said(&result);
    assert_eq!(told[..12], expected[..]);
    let started = said_with_starts(&result)
        .iter()
        .position(|line| line.starts_with("→ f01.mp4  started"));
    assert_eq!(
        started,
        Some(2),
        "a video file's start is told with its lines, after those before it"
    );
    assert_eq!(
        told[14..17],
        [
            "  ✗ new findings       1",
            "  → sidecars created  12",
            "  ✓ checked (full)    11",
        ]
    );
}

#[test]
fn a_waiting_copy_is_checked_at_structure_once_however_deep_the_film_is_checked() {
    let folder = scratch("waiting_copy_once");
    fs::write(folder.join("a.mp4"), film_bytes("one-second.mp4")).unwrap();
    fs::create_dir(folder.join(".chapters")).unwrap();
    let copy = folder.join(".chapters/a.mp4");
    fs::write(&copy, film_bytes("one-second-with-chapters.mp4")).unwrap();

    let first = check(&folder, &["--level", "full"]);
    let second = check(&folder, &["--level", "full"]);

    assert_eq!(
        said(&first)[..2],
        [
            "✓ a.mp4  healthy (full check, facts, new sidecar)",
            "✓ .chapters/a.mp4  healthy (structure check, facts, new sidecar)",
        ]
    );
    assert!(sidecar(&copy).contains("level: structure"));
    assert_eq!(said(&second), ["✓ All healthy. Nothing to do."]);
}

#[test]
fn chapters_and_repair_name_a_finding_nobody_can_mend_and_never_say_all_healthy() {
    let folder = healthy_and_bent("known_elsewhere");
    check(&folder, &[]);
    let bent = folder.join("b.mp4");

    for command in ["chapters", "repair"] {
        let result = reel(&[command, "--copy", folder.to_str().unwrap()]);

        assert_eq!(
            result.status.code(),
            Some(0),
            "old news is no news: {command}"
        );
        assert_eq!(
            said(&result),
            [
                "✓ Looked at 2 video files in T".to_string(),
                String::new(),
                "  · left alone      1".to_string(),
                "  ✗ known findings  1".to_string(),
                String::new(),
                format!("Next: reel show {}  (1 known finding)", bent.display()),
            ],
            "{command}"
        );
    }
}

#[test]
fn a_changed_check_reads_no_film_and_names_those_changed_or_new() {
    let folder = scratch("changed");
    let (kept, rewritten, new) = (
        folder.join("a.mp4"),
        folder.join("b.mp4"),
        folder.join("c.mp4"),
    );
    for video in [&kept, &rewritten] {
        fs::write(video, film_bytes("one-second.mp4")).unwrap();
    }
    check(&folder, &[]);
    let before = sidecar(&rewritten);
    fs::write(&rewritten, film_bytes("one-second-of-motion.mp4")).unwrap();
    fs::write(&new, film_bytes("one-second.mp4")).unwrap();

    let result = check(&folder, &["--level", "changed"]);

    assert_eq!(
        said(&result),
        [
            "! b.mp4  changed since its last check",
            "! c.mp4  not checked yet",
            "✓ Checked 3 video files (changed) in T",
            "",
            "  → sidecars created             1",
            "  ! changed or new, not checked  2",
            "  · unchanged                    1",
            "",
            format!(
                "Next: reel check {}  (2 video files to check)",
                folder.display()
            )
            .as_str(),
        ]
    );
    assert_eq!(sidecar(&rewritten), before);
    assert!(!sidecar(&new).contains("health:"));
}

#[test]
fn a_bitrot_check_finds_content_changed_behind_the_same_size_and_mtime() {
    let folder = scratch("bitrot");
    let names = ["a.mp4", "b.mp4", "c.mp4"];
    let [rotten, intact, unsummed] = names.map(|name| folder.join(name));
    for video in [&rotten, &intact, &unsummed] {
        fs::write(video, film_bytes("one-second.mp4")).unwrap();
    }
    check(&folder, &[]);
    // checked two months ago, so the comparison every 30 days is due
    let stamp = regex::Regex::new(r"at: '[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9:]{8}Z'").unwrap();
    for video in [&rotten, &intact, &unsummed] {
        let text = sidecar(video);
        let text = stamp.replace_all(&text, "at: '2026-10-01T00:00:00Z'");
        fs::write(format!("{}.reel", video.display()), text.as_ref()).unwrap();
    }
    // as an older reel left it: checked, but without a checksum
    let old: String = sidecar(&unsummed)
        .lines()
        .filter(|line| !line.starts_with("  checksum:") && !line.starts_with("    "))
        .map(|line| format!("{line}\n"))
        .collect();
    fs::write(format!("{}.reel", unsummed.display()), &old).unwrap();
    let taken = sidecar(&rotten);
    let at = taken
        .lines()
        .find_map(|line| line.strip_prefix("    at: "))
        .unwrap()
        .trim_matches('\'')
        .to_string();
    let modified = fs::metadata(&rotten).unwrap().modified().unwrap();
    let mut bytes = film_bytes("one-second.mp4");
    bytes[1500] ^= 0x01;
    fs::write(&rotten, bytes).unwrap();
    fs::File::options()
        .write(true)
        .open(&rotten)
        .unwrap()
        .set_modified(modified)
        .unwrap();

    let result = check(&folder, &["--level", "bitrot"]);

    let rot =
        format!("[reel] content changed since {at} although size and mtime did not – bitrot?");
    assert_eq!(
        said(&result),
        [
            // never compared comes first
            "✓ c.mp4  checksum taken, guarded against bitrot from now on".to_string(),
            format!("✗ a.mp4  {rot}"),
            "✓ b.mp4  healthy (bitrot check)".to_string(),
            "✓ Checked 3 video files (bitrot) in T".to_string(),
            "".to_string(),
            "  ✗ new findings      1".to_string(),
            "  ✓ checked (bitrot)  2".to_string(),
            "  ✓ checksums taken   1".to_string(),
            "".to_string(),
            format!("Next: reel show {}  (1 new finding)", rotten.display()),
        ]
    );
    let found = sidecar(&rotten);
    assert!(
        found.contains("  level: bitrot\n  error: '[reel] content changed since "),
        "{found}"
    );
    assert!(
        found.contains("    value: "),
        "the checksum of the content before stays: {found}"
    );
    assert!(steady(&sidecar(&intact)).ends_with("  did: check\n  level: bitrot\n"));
    let summed = sidecar(&unsummed);
    assert!(summed.contains("    algorithm: xxh3-128\n"), "{summed}");
    assert_eq!(
        summed.split("health:").nth(1),
        old.split("health:").nth(1),
        "health and history stay as they were"
    );

    // compared and summed just now: nothing is due for 30 days, the finding stands
    let again = check(&folder, &["--level", "bitrot"]);
    assert!(
        said(&again).contains(&"  · unchanged       2".to_string()),
        "{:?}",
        said(&again)
    );

    let full = check(&folder, &["--level", "full"]);
    assert!(
        said(&full).contains(&format!("✗ a.mp4  {rot}")),
        "{:?}",
        said(&full)
    );
}

#[test]
fn a_budget_ends_the_run_between_two_films_and_the_next_run_goes_on_where_it_ended() {
    let folder = scratch("budget");
    let (a, b, timed) = (
        folder.join("a.mp4"),
        folder.join("b.mp4"),
        folder.join("Timed/c.mp4"),
    );
    fs::create_dir(folder.join("Timed")).unwrap();
    for video in [&a, &b, &timed] {
        fs::write(video, film_bytes("one-second.mp4")).unwrap();
    }
    check(&folder.join("Timed"), &["--level", "full"]);
    // as if the full check of this film had taken more than a day
    let slow = regex::Regex::new("seconds: [0-9.]+")
        .unwrap()
        .replace(&sidecar(&timed), "seconds: 100000.0")
        .into_owned();
    fs::write(format!("{}.reel", timed.display()), slow).unwrap();
    let path = folder.display().to_string();

    let first = check(&folder, &["--level", "full", "--budget", "1m"]);

    assert!(first.status.success());
    assert_eq!(
        said(&first),
        [
            "· budget 1 min 0 s (option) · 2 video files due",
            "✓ a.mp4  healthy (full check, facts, new sidecar)",
            "· budget 1 min 0 s (option) reached · 1 video file still due – the next run goes on",
            "✓ Checked 3 video files (full) in T",
            "",
            "  → sidecars created                  1",
            "  ✓ checked (full)                    1",
            "  ✓ facts read                        1",
            "  · still due – the next run goes on  1",
            "  · unchanged                         1",
            "",
            &format!("Next: reel check --level full {path}  (1 video file still due)"),
        ]
    );
    assert!(!folder.join("b.mp4.reel").exists());

    // the film that did not fit is the first of the next run, which starts it whatever it takes
    let second = check(&folder, &["--level", "full", "--budget", "1m"]);
    assert_eq!(
        said(&second)[..2],
        [
            "· budget 1 min 0 s (option) · 1 video file due",
            "✓ b.mp4  healthy (full check, facts, new sidecar)",
        ]
    );
    assert_eq!(
        said(&second).last().map(String::as_str),
        Some("✓ All healthy. Nothing to do.")
    );
}

#[test]
fn a_shallower_check_due_again_leaves_the_deeper_entry_and_status_agrees_with_the_run() {
    let folder = scratch("due_again");
    let video = folder.join("a.mp4");
    fs::write(&video, film_bytes("one-second.mp4")).unwrap();
    fs::create_dir(folder.join(".reel")).unwrap();
    fs::write(
        folder.join(".reel/config.toml"),
        "[intervals]\nstructure = \"30d\"\n",
    )
    .unwrap();
    check(&folder, &["--level", "full"]);
    let stamp = regex::Regex::new(r"at: '[0-9-]{10}T[0-9:]{8}Z'").unwrap();
    let old = stamp
        .replace_all(&sidecar(&video), "at: '2026-10-01T00:00:00Z'")
        .into_owned();
    fs::write(format!("{}.reel", video.display()), &old).unwrap();
    let due = |label: &str, count: usize| {
        format!(r#"{{"mark":"skipped","label":"{label}","count":{count}}}"#)
    };
    let before = stdout(&status_in(&folder, &["--json"]));
    assert!(before.contains(&due("structure check due", 1)), "{before}");
    assert!(before.contains(&due("bitrot check due", 1)), "{before}");

    let run = check(&folder, &[]);

    assert_eq!(said(&run)[0], "✓ a.mp4  healthy (structure check)");
    let text = sidecar(&video);
    assert_eq!(
        text.split("history:").next(),
        old.split("history:").next(),
        "video file, facts and the full health entry stay: {text}"
    );
    assert!(
        steady(&text).ends_with("  level: full\n  did: check\n  level: structure\n"),
        "{text}"
    );
    let after = stdout(&status_in(&folder, &["--json"]));
    assert!(after.contains(&due("structure check due", 0)), "{after}");
    assert!(after.contains(&due("bitrot check due", 0)), "{after}");
    assert!(after.contains(&due("full check due", 0)), "{after}");
}

#[test]
fn check_takes_its_level_from_the_config_of_the_collection_and_the_option_goes_before_it() {
    let folder = scratch("config_level");
    let video = folder.join("Film/a.mp4");
    fs::create_dir_all(video.parent().unwrap()).unwrap();
    fs::write(&video, film_bytes("one-second-of-motion.mp4")).unwrap();
    fs::create_dir(folder.join(".reel")).unwrap();
    fs::write(folder.join(".reel/config.toml"), "check = \"full\"\n").unwrap();
    let inside = folder.join("Film");

    let by_option = check(&inside, &["--level", "structure"]);
    assert!(by_option.status.success());
    assert!(sidecar(&video).contains("  level: structure\n"));

    let by_config = check(&inside, &[]);
    assert!(by_config.status.success());
    assert!(said(&by_config).contains(&"✓ Checked 1 video file (full) in T".to_string()));
    assert!(steady(&sidecar(&video)).contains("  level: full\nhistory:\n"));
}

#[test]
fn a_mistake_in_the_config_stops_the_command_before_it_writes_anything() {
    let folder = scratch("config_mistake");
    let video = folder.join("a.mp4");
    fs::write(&video, film_bytes("one-second.mp4")).unwrap();
    fs::create_dir(folder.join(".reel")).unwrap();
    let file = folder.join(".reel/config.toml");
    fs::write(&file, "check = \"full\"\nchapter = \"copy\"\n").unwrap();

    for command in ["chapters", "repair"] {
        let result = reel(&[command, folder.to_str().unwrap()]);
        assert_eq!(result.status.code(), Some(2), "{command}");
    }
    let typo = check(&folder, &[]);
    assert_eq!(typo.status.code(), Some(2));
    let file = fs::canonicalize(&file).unwrap();
    assert_eq!(
        said(&typo),
        [format!(
            "✗ {}:2: unknown key `chapter` — did you mean `chapters`?",
            file.display()
        )]
    );
    assert!(!folder.join("a.mp4.reel").exists());
}

/// A checked film with a cover picture: a finding the packaging recipes take away.
fn checked_with_cover(test: &str) -> PathBuf {
    let folder = scratch(test);
    fs::create_dir_all(folder.join("Film")).unwrap();
    fs::write(
        folder.join("Film/a.mp4"),
        film_bytes("one-second-with-cover.mp4"),
    )
    .unwrap();
    check(&folder, &[]);
    folder
}

#[test]
fn repair_in_place_puts_the_checked_film_in_the_originals_place_and_keeps_the_old_one() {
    let folder = checked_with_cover("repair_in_place");
    let video = folder.join("Film/a.mp4");
    let path = folder.to_str().unwrap();

    let result = reel(&["repair", "--in-place", path]);

    assert!(result.status.success());
    assert_eq!(
        said(&result),
        [
            "→ repair=in-place (option) · changes the originals · the old ones wait in \
             .reel/originals/ · the way back: reel undo FILE",
            "→ Film/a.mp4  repair (timescale not set, [mjpeg] EOI missing) written",
            "✓ structure check of the repaired video file without finding · the old original waits in \
             .reel/originals/Film/a.mp4 (0.0 GB)",
            "✓ Looked at 1 video file in T",
            "",
            "  → repair written  1",
            "",
            "✓ All healthy. Nothing to do.",
        ]
    );
    let kept = folder.join(".reel/originals/Film/a.mp4");
    assert_eq!(
        fs::read(&kept).unwrap(),
        film_bytes("one-second-with-cover.mp4")
    );
    assert_ne!(fs::read(&video).unwrap(), fs::read(&kept).unwrap());
    let text = sidecar(&video);
    assert!(
        text.contains("repair:\n  at: '")
            && text.contains(
                "  how: in-place\n  recipes:\n  - timescale not set\n  - '[mjpeg] EOI missing'\n\
                 undo:\n- did: repair\n  at: '",
            )
            && text.contains(
                "  original: .reel/originals/Film/a.mp4\n  checksum:\n    algorithm: xxh3-128\n"
            ),
        "{text}"
    );
    assert!(
        text.contains("  did: repair\n  level: structure\n"),
        "{text}"
    );
    assert!(!folder.join("Film/.repair").exists());

    // the old original is no film of the collection, and the repaired one is healthy
    assert_eq!(
        said(&check(&folder, &[])),
        ["✓ All healthy. Nothing to do."]
    );

    let film = video.to_str().unwrap();
    let undone = reel(&["undo", film]);

    assert_eq!(undone.status.code(), Some(0));
    let lines = said(&undone);
    let at = regex::Regex::new(r" of [0-9-]{10}T[0-9:]{8}Z").unwrap();
    let shown: Vec<String> = lines
        .iter()
        .map(|line| {
            at.replace_all(&line.replace(film, "FILE"), " of AT")
                .into_owned()
        })
        .collect();
    let folder_shown = folder.join("Film").display().to_string();
    assert_eq!(
        shown,
        [
            "→ FILE  takes back the repair of AT · the old original comes back from \
             .reel/originals/Film/a.mp4"
                .to_string(),
            "✓ FILE  byte for byte as before the repair of AT".into(),
            "! FILE  facts and health went with the repaired video file – reel check measures it anew, \
             and its old finding comes back"
                .into(),
            "✓ Looked at the last change to a.mp4 in T".into(),
            "".into(),
            "  → changes taken back  1".into(),
            "".into(),
            format!("Next: reel check {folder_shown}  (measures the video file anew)"),
        ]
    );
    assert_eq!(
        fs::read(&video).unwrap(),
        film_bytes("one-second-with-cover.mp4")
    );
    assert!(!kept.exists());
    let text = sidecar(&video);
    assert!(
        !text.contains("undo:\n") && !text.contains("repair:\n"),
        "{text}"
    );
    assert!(!text.contains("health:\n"), "{text}");
    assert!(text.contains("  did: undo\n  undid: repair\n"), "{text}");

    let again = reel(&["undo", film]);
    assert_eq!(again.status.code(), Some(2));
    assert_eq!(
        said(&again),
        [format!(
            "✗ {film}  no way back: reel keeps none for this video file – it changed nothing, or every \
             change was taken back or given up"
        )]
    );
    check(&folder, &[]);
    assert!(
        sidecar(&video).contains("timescale not set"),
        "the old finding is back"
    );
}

#[test]
fn repair_follows_the_config_into_the_original_but_a_recipe_outside_it_gets_a_copy() {
    let folder = checked_with_cover("repair_in_place_config");
    fs::create_dir(folder.join(".reel")).unwrap();
    fs::write(
        folder.join(".reel/config.toml"),
        "repair = \"in-place\"\nin-place-recipes = [\"timescale not set\"]\n",
    )
    .unwrap();
    let path = folder.to_str().unwrap();

    let result = reel(&["repair", path]);

    assert_eq!(result.status.code(), Some(1));
    assert_eq!(
        said(&result),
        [
            "→ repair=in-place (config) · changes the originals · the old ones wait in \
             .reel/originals/ · the way back: reel undo FILE"
                .to_string(),
            "! Film/a.mp4  [mjpeg] EOI missing is not in in-place-recipes – a copy instead".into(),
            "→ Film/a.mp4  repaired copy: timescale not set, [mjpeg] EOI missing".into(),
            "✓ Looked at 1 video file in T".into(),
            String::new(),
            "  → copies written instead  1".into(),
            String::new(),
            format!("Next: reel review {path}  (1 copy waiting for you)"),
        ]
    );
    assert_eq!(
        fs::read(folder.join("Film/a.mp4")).unwrap(),
        film_bytes("one-second-with-cover.mp4")
    );
    assert!(folder.join("Film/.repair/a.mp4").exists());
    assert!(!folder.join(".reel/originals").exists());
}

/// A checked film whose sidecar claims ten minutes, which its marks are made for.
fn claiming_ten_minutes(test: &str) -> PathBuf {
    let folder = scratch(test);
    fs::write(
        folder.join("a.mp4"),
        film_bytes("one-second-with-sound.mp4"),
    )
    .unwrap();
    check(&folder, &[]);
    let target = folder.join("a.mp4.reel");
    let text = fs::read_to_string(&target).unwrap();
    fs::write(
        &target,
        text.replace("  duration: 1\n", "  duration: 600\n"),
    )
    .unwrap();
    folder
}

#[test]
fn chapters_name_a_film_changed_since_its_check_and_send_it_to_check_first() {
    let folder = claiming_ten_minutes("chapters_changed");
    let video = folder.join("a.mp4");
    // The same bytes with another mtime, as a share leaves a film it was written to.
    fs::File::options()
        .write(true)
        .open(&video)
        .unwrap()
        .set_modified(std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1))
        .unwrap();
    let path = folder.to_str().unwrap();

    let result = reel(&["chapters", path]);

    assert_eq!(
        said(&result)[1..],
        [
            format!(
                "! a.mp4  changed since its last check · first: reel check {}",
                video.display()
            ),
            "✓ Looked at 1 video file in T".into(),
            String::new(),
            "  ! to check first  1".into(),
            String::new(),
            format!("Next: reel check {path}  (1 video file to check first)"),
        ]
    );
}

#[test]
fn chapters_in_the_original_that_do_not_read_back_leave_film_and_sidecar_as_they_were() {
    let folder = claiming_ten_minutes("in_place_put_back");
    let video = folder.join("a.mp4");
    let before = sidecar(&video);

    let result = reel(&["chapters", "--in-place", folder.to_str().unwrap()]);

    assert_eq!(result.status.code(), Some(1));
    assert_eq!(
        said(&result),
        [
            "→ chapters=in-place (option) · changes the originals · the way back: reel undo \
             FILE",
            "✗ a.mp4  the chapters read back are not the ones written – put back as it was",
            "✓ Looked at 1 video file in T",
            "",
            "  ✗ failed  1",
        ]
    );
    assert_eq!(
        fs::read(&video).unwrap(),
        film_bytes("one-second-with-sound.mp4")
    );
    assert_eq!(sidecar(&video), before);
    assert!(!folder.join(".chapters").exists());

    let both = reel(&["chapters", "--in-place", "--copy", folder.to_str().unwrap()]);
    assert_eq!(both.status.code(), Some(2));
    assert!(stderr(&both).contains("'--in-place' cannot be used with '--copy'"));
}

#[test]
fn chapters_follow_the_config_into_the_original_unless_asked_for_a_copy() {
    let folder = claiming_ten_minutes("in_place_config");
    fs::create_dir(folder.join(".reel")).unwrap();
    fs::write(
        folder.join(".reel/config.toml"),
        "chapters = \"in-place\"\n",
    )
    .unwrap();
    let path = folder.to_str().unwrap();

    let planned = reel(&["chapters", "--dry-run", path]);
    let copied = reel(&["chapters", "--copy", "--dry-run", path]);

    assert_eq!(planned.status.code(), Some(0), "a dry run tells no news");
    assert_eq!(copied.status.code(), Some(0));
    assert_eq!(
        said(&planned),
        [
            "→ chapters=in-place (config) · changes the originals · the way back: reel undo \
             FILE"
                .to_string(),
            "→ a.mp4  2 chapters to write".into(),
            "✓ Looked at 1 video file in T".into(),
            String::new(),
            "  → chapters to write  1".into(),
            String::new(),
            format!("Next: reel chapters --in-place {path}  (to write it)"),
        ]
    );
    assert_eq!(
        said(&copied)[..2],
        [
            "→ a.mp4  chapter copy with 2 marks".to_string(),
            "✓ Looked at 1 video file in T".into(),
        ]
    );
    assert_eq!(
        said(&copied).last().unwrap(),
        &format!("Next: reel chapters --copy {path}  (to write it)")
    );
}

fn status_in(folder: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_reel"))
        .arg("status")
        .args(args)
        .current_dir(folder)
        .output()
        .expect("reel runs")
}

/// A collection with a healthy film and its waiting chapter copy, a damaged film and one never
/// checked.
fn collection_to_tell(test: &str) -> PathBuf {
    let folder = fs::canonicalize(scratch(test)).unwrap();
    fs::create_dir(folder.join(".reel")).unwrap();
    let films = folder.join("Film");
    fs::create_dir(&films).unwrap();
    fs::write(films.join("a.mp4"), film_bytes("one-second.mp4")).unwrap();
    let mut bent = film_bytes("one-second-of-motion.mp4");
    bent[48..52].copy_from_slice(&0x7FFF_FFFFu32.to_be_bytes());
    fs::write(films.join("b.mp4"), bent).unwrap();
    check(&folder, &[]);
    fs::write(films.join("c.mp4"), film_bytes("one-second.mp4")).unwrap();
    fs::create_dir(films.join(".chapters")).unwrap();
    fs::write(films.join(".chapters/a.mp4"), film_bytes("one-second.mp4")).unwrap();
    folder
}

#[test]
fn status_without_path_tells_the_collection_around_the_folder_and_ends_in_one_next_step() {
    let folder = collection_to_tell("status_told");

    let result = status_in(&folder.join("Film"), &[]);

    assert_eq!(result.status.code(), Some(1), "{}", stdout(&result));
    let said = said(&result);
    assert!(
        said[1].starts_with("· 3 video files (")
            && said[1].ends_with(
                ") still need a full check · how long shows once reel has timed a full check"
            ),
        "{said:?}"
    );
    assert_eq!(
        [&said[..1], &said[2..]].concat(),
        [
            "✗ Film/b.mp4  [h264] Invalid NAL unit size (2147483647 > 3061).",
            "✓ Read the sidecars of 3 video files in T",
            "",
            "  ✗ damaged           1",
            "  ! waiting copies    1",
            "  ! not checked       1",
            "  · without chapters  1",
            "  · full check due    2",
            "  ✓ healthy           1",
            "",
            &format!(
                "Next: reel show {}/Film/b.mp4  (1 video file needs you)",
                folder.display()
            ),
        ]
    );
}

#[test]
fn status_as_json_is_one_object_without_the_time_in_front() {
    let folder = collection_to_tell("status_json");

    let result = status_in(&folder, &["--json", "."]);

    assert_eq!(result.status.code(), Some(1));
    let text = stdout(&result);
    assert_eq!(text.lines().count(), 1, "{text}");
    assert!(
        text.starts_with(concat!(
            r#"{"headline":"Read the sidecars of 3 video files","#,
            r#""rows":[{"mark":"broken","label":"damaged","count":1},"#,
            r#"{"mark":"waiting","label":"sidecar unusable","count":0},"#,
            r#"{"mark":"waiting","label":"waiting copies","count":1},"#
        )),
        "{text}"
    );
    assert!(
        text.contains(concat!(
            r#""next":"reel show ./Film/b.mp4  (1 video file needs you)","#,
            r#""findings":[{"file":"./Film/b.mp4","mark":"broken","#,
            r#""finding":"[h264] Invalid NAL unit size (2147483647 > 3061).","at":"#
        )),
        "{text}"
    );
    assert!(
        text.ends_with("\"old_originals\":{\"count\":0,\"bytes\":0,\"first_expires\":null}}\n"),
        "{text}"
    );
}

/// A `reel browser` at work on a port of its own, ended with the test.
struct Serving {
    child: std::process::Child,
    address: String,
}

impl Serving {
    fn start(folder: &Path) -> Serving {
        let mut child = Command::new(env!("CARGO_BIN_EXE_reel"))
            .args(["browser", "--port", "0", folder.to_str().unwrap()])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("reel runs");
        let mut line = String::new();
        BufReader::new(child.stdout.as_mut().unwrap())
            .read_line(&mut line)
            .unwrap();
        let address = line.split_once("http://").expect("an address").1;
        let address = address.split(' ').next().unwrap().to_string();
        Serving { child, address }
    }

    fn get(&self, target: &str) -> String {
        let mut stream = TcpStream::connect(&self.address).unwrap();
        write!(
            stream,
            "GET {target} HTTP/1.1\r\nHost: {}\r\n\r\n",
            self.address
        )
        .unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        answer
    }
}

impl Drop for Serving {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Every file below the folder with its content.
fn everything(folder: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut found = Vec::new();
    for entry in fs::read_dir(folder).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(everything(&path));
        } else {
            let bytes = fs::read(&path).unwrap();
            found.push((path, bytes));
        }
    }
    found.sort();
    found
}

#[test]
fn browser_serves_the_collection_as_status_tells_it_and_writes_nothing() {
    let folder = collection_to_tell("browser");
    let reports = folder.join(".reel/reports");
    fs::create_dir(&reports).unwrap();
    fs::write(reports.join("2026-12-23T02-00-00Z.json"), "{\"head").unwrap();
    let before = everything(&folder);
    let status = stdout(&status_in(&folder, &["--json", folder.to_str().unwrap()]));
    let serving = Serving::start(&folder);

    assert!(serving.get("/").starts_with("HTTP/1.1 200 OK\r\n"));
    let collection = serving.get("/api/collection");
    let film = serving.get("/api/file?path=Film%2Fb.mp4");

    // All that status tells comes first, word for word.
    let status = status.trim_end().strip_suffix('}').unwrap();
    assert!(collection.contains(status), "{collection}");
    for part in [
        concat!(r#""version":""#, env!("CARGO_PKG_VERSION"), r#"","#),
        r#""running_since":null,"runs":["{\"head"],"#,
        r#"{"name":"Film/a.mp4","mark":"healthy","state":"healthy","last":"2"#,
        r#"{"name":"Film/b.mp4","mark":"broken","state":"damaged","last":"2"#,
        r#"{"name":"Film/c.mp4","mark":"waiting","state":"not checked","last":null,"#,
    ] {
        assert!(
            collection.contains(part),
            "{part} missing from {collection}"
        );
    }
    assert!(film.contains("Invalid NAL unit size"), "{film}");
    assert!(before == everything(&folder), "something was written");
}

#[test]
fn a_busy_port_without_a_terminal_names_a_free_one_and_fails() {
    let folder = scratch("browser_port");
    let held = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = held.local_addr().unwrap().port();

    let result = Command::new(env!("CARGO_BIN_EXE_reel"))
        .args(["browser", "--port", &port.to_string()])
        .arg(&folder)
        .stdin(std::process::Stdio::null())
        .output()
        .expect("reel runs");

    assert_eq!(result.status.code(), Some(2));
    let said = said(&result).concat() + &stderr(&result);
    assert!(
        said.contains(&format!("port {port} is in use")) && said.contains("reel browser --port "),
        "{said}"
    );
}

#[test]
fn ctrl_c_ends_the_browser_without_a_complaint() {
    let mut serving = Serving::start(&scratch("browser_end"));

    // SAFETY: signals the child started above, which is not waited for yet.
    unsafe { libc::kill(serving.child.id() as libc::pid_t, libc::SIGINT) };

    assert_eq!(serving.child.wait().unwrap().code(), Some(0));
}

#[test]
fn status_counts_films_checked_by_an_older_reel_apart_from_those_never_checked() {
    let folder = scratch("status_older");
    let [older, changed, healthy, new] =
        ["a.mp4", "b.mp4", "c.mp4", "d.mp4"].map(|name| folder.join(name));
    for video in [&older, &changed, &healthy] {
        fs::write(video, film_bytes("one-second.mp4")).unwrap();
    }
    check(&folder, &["--level", "full"]);
    for video in [&older, &changed] {
        let checked = sidecar(video);
        let outdated = checked.replace("  version: 3\n", "  version: 2\n");
        assert_ne!(outdated, checked);
        fs::write(format!("{}.reel", video.display()), outdated).unwrap();
    }
    fs::write(&changed, film_bytes("one-second-of-motion.mp4")).unwrap();
    fs::write(&new, film_bytes("one-second.mp4")).unwrap();

    let told = status_in(&folder, &["."]);
    let json = status_in(&folder, &["--json", "."]);

    assert_eq!(told.status.code(), Some(0), "{}", stdout(&told));
    assert_eq!(
        said(&told)[1..],
        [
            "✓ Read the sidecars of 4 video files in T",
            "",
            "  ! changed since the check   1",
            "  ! checked by an older reel  1",
            "  ! not checked               1",
            "  · without chapters          1",
            "  ✓ healthy                   1",
            "",
            "Next: reel run --budget 2h .  (3 video files to check)",
        ]
    );
    let json = stdout(&json);
    assert!(
        json.contains(concat!(
            r#"{"mark":"waiting","label":"checked by an older reel","count":1},"#,
            r#"{"mark":"waiting","label":"not checked","count":1},"#
        )),
        "{json}"
    );

    // a budget of the collection's own is not overridden
    set_config(&folder, "budget = \"30m\"\n");
    assert!(
        said(&status_in(&folder, &["."]))
            .contains(&"Next: reel run .  (3 video files to check)".to_string())
    );
    // a run that checks nothing would leave them as they are
    set_config(&folder, "check = \"off\"\n");
    assert!(
        said(&status_in(&folder, &["."]))
            .contains(&"Next: reel check --level full .  (3 video files to check)".to_string())
    );
}

#[test]
fn a_finding_of_an_older_reel_keeps_the_film_damaged_until_it_is_checked_again() {
    let folder = scratch("older_finding");
    let video = folder.join("a.mp4");
    fs::write(&video, film_bytes("one-second.mp4")).unwrap();
    check(&folder, &["--level", "full"]);
    let found = sidecar(&video).replace("  version: 3\n", "  version: 2\n  error: bent\n");
    assert!(found.contains("error: bent"));
    fs::write(folder.join("a.mp4.reel"), found).unwrap();

    let told = status_in(&folder, &["."]);
    let changed = check(&folder, &["--level", "changed"]);

    assert_eq!(told.status.code(), Some(1), "{}", stdout(&told));
    let lines = said(&told);
    assert_eq!(lines[0], "✗ a.mp4  bent · checked by an older reel");
    assert!(lines.contains(&"  ✗ damaged  1".to_string()), "{lines:?}");
    assert_eq!(
        lines.last().unwrap(),
        "Next: reel run --budget 2h .  (1 video file to check)"
    );
    assert_eq!(
        said(&changed),
        [
            "! a.mp4  checked by an older reel",
            "✓ Checked 1 video file (changed) in T",
            "",
            "  ! checked by an older reel  1",
            "",
            format!(
                "Next: reel check --level full {}  (1 video file to check)",
                folder.display()
            )
            .as_str(),
        ]
    );

    check(&folder, &["--level", "full"]);
    assert_eq!(status_in(&folder, &["."]).status.code(), Some(0));
}

#[test]
fn status_outside_a_collection_says_how_to_start() {
    let folder = scratch("status_nowhere");

    let result = status_in(&folder, &[]);

    assert_eq!(result.status.code(), Some(2));
    assert_eq!(
        said(&result),
        ["✗ No reel folder found. To start: reel run /path/to/collection"]
    );
}

#[test]
fn review_all_without_a_terminal_takes_the_checked_repaired_copy_in() {
    let folder = checked_with_cover("review_all");
    let path = folder.to_str().unwrap();
    reel(&["repair", path]);
    check(&folder, &[]);

    let result = reel(&["review", "--all", path]);

    assert_eq!(result.status.code(), Some(0), "{}", stdout(&result));
    let said = said(&result);
    assert_eq!(said[0], "! Film/a.mp4  a repaired copy waits for you");
    assert_eq!(
        said[5..],
        [
            "→ Film/a.mp4  the repaired copy took its place",
            "✓ Looked at 1 video file in T",
            "",
            "  → copies accepted  1",
            "",
            "✓ All healthy. Nothing to do.",
        ]
    );
    assert!(!folder.join("Film/.repair").exists());
    assert!(sidecar(&folder.join("Film/a.mp4")).contains("did: review\n  took: repair\n"));
}

#[test]
fn check_chapters_and_repair_take_a_single_film_and_name_it_as_the_next_step() {
    let folder = scratch("single_film");
    let video = folder.join("a.mp4");
    fs::write(&video, film_bytes("one-second-with-cover.mp4")).unwrap();
    fs::write(folder.join("c.mp4"), film_bytes("one-second.mp4")).unwrap();
    let film = video.to_str().unwrap();

    let checked = reel(&["check", film]);

    assert_eq!(checked.status.code(), Some(1));
    assert_eq!(
        said(&checked).last().unwrap(),
        &format!("Next: reel repair {film}  (1 new finding)")
    );
    assert!(
        !folder.join("c.mp4.reel").exists(),
        "only the video file named"
    );
    let planned = reel(&["repair", "--dry-run", film]);
    assert_eq!(
        said(&planned)[0],
        "→ a.mp4  repaired copy: timescale not set, [mjpeg] EOI missing"
    );
    assert_eq!(
        said(&planned).last().unwrap(),
        &format!("Next: reel repair --copy {film}  (to write it)")
    );
    let chapters = reel(&["chapters", film]);
    assert_eq!(chapters.status.code(), Some(0));
    assert_eq!(
        said(&chapters).last().unwrap(),
        &format!("Next: reel repair {film}  (1 known finding)")
    );
}

#[test]
fn review_all_refuses_a_copy_that_is_not_the_same_film_and_ends_in_1() {
    let folder = checked_with_cover("review_refused");
    let path = folder.to_str().unwrap();
    reel(&["repair", path]);
    check(&folder, &[]);
    let copy = folder.join("Film/.repair/a.mp4.reel");
    let text = fs::read_to_string(&copy).unwrap();
    let width = regex::Regex::new(r"width: [0-9]+").unwrap();
    assert!(width.is_match(&text), "{text}");
    fs::write(&copy, width.replace(&text, "width: 1").as_ref()).unwrap();

    let result = reel(&["review", "--all", path]);

    assert_eq!(result.status.code(), Some(1), "{}", stdout(&result));
    assert!(
        stdout(&result).contains("✗ copies refused  1"),
        "{}",
        stdout(&result)
    );
    assert!(folder.join("Film/.repair/a.mp4").exists());
}

#[test]
fn status_of_a_healthy_collection_ends_in_0() {
    let folder = scratch("status_healthy");
    fs::write(
        folder.join("a.mp4"),
        film_bytes("one-second-with-chapters.mp4"),
    )
    .unwrap();
    check(&folder, &[]);

    let result = reel(&["status", folder.to_str().unwrap()]);

    assert_eq!(result.status.code(), Some(0), "{}", stdout(&result));
}

#[test]
fn status_sends_a_damaged_film_whose_repaired_copy_waits_to_review() {
    let folder = checked_with_cover("status_review_next");
    let path = folder.to_str().unwrap();
    reel(&["repair", path]);

    let result = reel(&["status", path]);

    assert_eq!(
        said(&result).last().unwrap(),
        &format!("Next: reel review {path}  (1 video file needs you)")
    );
}

fn run_in(folder: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_reel"))
        .arg("run")
        .args(args)
        .current_dir(folder)
        .output()
        .expect("reel runs")
}

/// A collection never run over: a healthy film and one with a finding a recipe fits.
fn never_run(test: &str) -> PathBuf {
    let folder = fs::canonicalize(scratch(test)).unwrap();
    fs::create_dir(folder.join("Film")).unwrap();
    fs::write(folder.join("Film/a.mp4"), film_bytes("one-second.mp4")).unwrap();
    fs::write(
        folder.join("Film/b.mp4"),
        film_bytes("one-second-with-cover.mp4"),
    )
    .unwrap();
    folder
}

fn reports(folder: &Path) -> Vec<String> {
    let mut found: Vec<_> = fs::read_dir(folder.join(".reel/reports"))
        .unwrap()
        .map(|entry| fs::read_to_string(entry.unwrap().path()).unwrap())
        .collect();
    found.sort();
    found
}

#[test]
fn the_first_run_without_a_terminal_writes_nothing_and_says_how_to_start() {
    let folder = never_run("run_first_unattended");
    let path = folder.to_str().unwrap();

    let result = reel(&["run", path]);

    assert_eq!(result.status.code(), Some(2));
    assert_eq!(
        said(&result),
        [
            "· check=full (default) · chapters=in-place (default) · repair=copy (default) · \
             budget=none (default) · jobs=N (default) · priority=low (default) · ext=mp4 (default)"
                .to_string(),
            "→ chapters in-place changes the originals · the way back: reel undo FILE · copies \
             wait in .repair/ for reel review"
                .into(),
            "· 2 video files · 2 to check (6.3 kB) · how long shows once reel has timed a check"
                .into(),
            format!(
                "! {path} has no .reel/ yet: this first run creates it and a sidecar beside every \
                 video file · 2 video files"
            ),
            format!(
                "✗ no terminal to ask and no .reel/ to follow — nothing written. To start: reel \
                 run --yes {path}"
            ),
        ]
    );
    assert!(!folder.join(".reel").exists());
    assert!(!folder.join("Film/a.mp4.reel").exists());
}

#[test]
fn a_run_checks_heals_as_a_copy_and_the_next_run_finds_nothing_new() {
    let folder = never_run("run_twice");
    let path = folder.to_str().unwrap();

    let first = reel(&["run", "--yes", path]);

    assert_eq!(first.status.code(), Some(1), "{}", stdout(&first));
    assert_eq!(
        said(&first)[4..],
        [
            "✓ Film/a.mp4  healthy (full check, facts, new sidecar)".to_string(),
            "✗ Film/b.mp4  [mov,mp4,m4a,3gp,3g2,mj2] stream 0, timescale not set".into(),
            "→ Film/b.mp4  repaired copy: timescale not set, [mjpeg] EOI missing".into(),
            "✓ Film/.repair/b.mp4  healthy (structure check, facts, new sidecar)".into(),
            "✓ Ran over 2 video files in T".into(),
            String::new(),
            "  ✗ new findings                1".into(),
            "  ! new copies waiting for you  1".into(),
            "  → sidecars created            3".into(),
            "  ✓ checked                     2".into(),
            "  ✓ facts read                  2".into(),
            String::new(),
            format!("Next: reel review {path}  (1 new finding)"),
        ]
    );
    assert_eq!(fs::read_to_string(folder.join(".reel/lock")).unwrap(), "");

    let second = run_in(&folder.join("Film"), &[]);

    assert_eq!(second.status.code(), Some(0), "{}", stdout(&second));
    assert_eq!(
        said(&second).last().unwrap(),
        &format!("Next: reel review {path}  (1 known finding)")
    );
    let reports = reports(&folder);
    assert_eq!(reports.len(), 2);
    assert!(
        reports
            .iter()
            .any(|report| report.ends_with(",\"exit\":1}\n"))
    );
    assert!(
        reports
            .iter()
            .any(|report| report.ends_with(",\"exit\":0}\n"))
    );
}

#[test]
fn a_run_outside_a_collection_says_how_to_start() {
    let result = run_in(&scratch("run_nowhere"), &[]);

    assert_eq!(result.status.code(), Some(2));
    assert_eq!(
        said(&result),
        ["✗ No reel folder found. To start: reel run /path/to/collection"]
    );
}

#[test]
fn a_second_run_is_kept_out_while_the_first_holds_the_lock_and_a_lock_left_behind_is_taken_over() {
    use std::os::fd::AsRawFd;
    let folder = never_run("run_lock");
    fs::create_dir(folder.join(".reel")).unwrap();
    let lock = folder.join(".reel/lock");
    fs::write(&lock, "pid 4711, started 2026-12-23T02:00:00Z\n").unwrap();
    let held = fs::File::open(&lock).unwrap();
    // SAFETY: `flock` only acts on the descriptor handed to it, which `held` keeps open.
    assert_eq!(
        unsafe { libc::flock(held.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0
    );
    let path = folder.to_str().unwrap();

    let kept_out = reel(&["run", path]);

    assert_eq!(kept_out.status.code(), Some(2));
    assert_eq!(
        said(&kept_out),
        [
            "✗ another reel run is working on this collection (pid 4711, started \
             2026-12-23T02:00:00Z) — this one stops"
        ]
    );
    assert!(!folder.join("Film/a.mp4.reel").exists());

    drop(held);
    let taken_over = reel(&["run", "--repair", "off", path]);

    assert_eq!(taken_over.status.code(), Some(1));
    assert_eq!(
        said(&taken_over)[0],
        "! the last run ended without clearing up (pid 4711, started 2026-12-23T02:00:00Z) — \
         its lock is taken over"
    );
}

#[test]
fn a_run_as_json_prints_its_report_on_stdout_and_says_the_rest_on_stderr() {
    let folder = never_run("run_json");
    fs::create_dir(folder.join(".reel")).unwrap();
    let path = folder.to_str().unwrap();

    let result = reel(&["run", "--json", "--budget", "2h", path]);

    assert_eq!(result.status.code(), Some(1));
    let text = stdout(&result);
    let cores = std::thread::available_parallelism().unwrap();
    let jobs = format!(r#""jobs":{{"value":"{cores}","source":"default"}},"#);
    assert_eq!(text.lines().count(), 1, "{text}");
    assert!(
        text.starts_with(concat!(
            r#"{"headline":"Ran over 2 video files","#,
            r#""rows":[{"mark":"broken","label":"new findings","count":1},"#,
            r#"{"mark":"waiting","label":"new copies waiting for you","count":1},"#
        )),
        "{text}"
    );
    assert!(
        text.contains(
            &[
                r#""settings":{"check":{"value":"full","source":"default"},"#,
                r#""chapters":{"value":"in-place","source":"default"},"#,
                r#""repair":{"value":"copy","source":"default"},"#,
                r#""budget":{"value":"2h","source":"option"},"#,
                &jobs,
                r#""priority":{"value":"low","source":"default"},"#,
                r#""ext":{"value":"mp4","source":"default"}},"started":""#,
            ]
            .concat()
        ),
        "{text}"
    );
    assert!(text.contains(",\"ended\":\""), "{text}");
    assert!(text.ends_with(",\"stopped\":null,\"exit\":1}\n"), "{text}");
    assert_eq!(reports(&folder), [text]);
    assert!(stderr(&result).contains("✗ Film/b.mp4  [mov,mp4,m4a,3gp,3g2,mj2] stream 0"));
}

#[test]
fn a_run_heals_in_the_original_and_tells_the_way_back_in_its_head() {
    let folder = checked_with_cover("run_in_place");
    fs::create_dir(folder.join(".reel")).unwrap();
    let path = folder.to_str().unwrap();

    let result = reel(&[
        "run",
        "--check",
        "structure",
        "--repair",
        "in-place",
        "--chapters",
        "off",
        path,
    ]);

    assert_eq!(result.status.code(), Some(0), "{}", stdout(&result));
    assert_eq!(
        said(&result),
        [
            "· check=structure (option) · chapters=off (option) · repair=in-place (option) · \
             budget=none (default) · jobs=N (default) · priority=low (default) · ext=mp4 (default)",
            "→ repair in-place changes the originals · the old ones wait in .reel/originals/ for \
             30d (keep-originals) · the way back: reel undo FILE",
            "· 1 video file · nothing to check",
            "→ Film/a.mp4  repair (timescale not set, [mjpeg] EOI missing) written",
            "✓ structure check of the repaired video file without finding · the old original waits in \
             .reel/originals/Film/a.mp4 (0.0 GB)",
            "✓ Ran over 1 video file in T",
            "",
            "  → healed in the original  1",
            "",
            "✓ All healthy. Nothing to do.",
        ]
    );
}

#[test]
fn chapters_go_into_the_original_by_default_and_into_a_copy_when_asked() {
    let folder = claiming_ten_minutes("chapters_default");
    let path = folder.to_str().unwrap();

    let by_default = reel(&["chapters", "--dry-run", path]);
    let run_copy = reel(&[
        "run",
        "--check",
        "off",
        "--chapters",
        "copy",
        "--dry-run",
        path,
    ]);
    fs::create_dir(folder.join(".reel")).unwrap();
    fs::write(folder.join(".reel/config.toml"), "chapters = \"copy\"\n").unwrap();
    let config_copy = reel(&["chapters", "--dry-run", path]);

    assert_eq!(
        said(&by_default)[..2],
        [
            "→ chapters=in-place (default) · changes the originals · the way back: reel undo \
             FILE"
                .to_string(),
            "→ a.mp4  2 chapters to write".into(),
        ]
    );
    let run_said = said(&run_copy);
    assert!(
        run_said[0].contains("chapters=copy (option)"),
        "{run_said:?}"
    );
    assert!(
        run_said.contains(&"→ a.mp4  chapter copy with 2 marks".to_string()),
        "{run_said:?}"
    );
    assert_eq!(said(&config_copy)[0], "→ a.mp4  chapter copy with 2 marks");
}

#[test]
fn a_dry_run_plans_chapters_in_the_original_from_the_config_and_writes_nothing() {
    let folder = claiming_ten_minutes("run_chapters_config");
    fs::create_dir(folder.join(".reel")).unwrap();
    fs::write(
        folder.join(".reel/config.toml"),
        "chapters = \"in-place\"\n",
    )
    .unwrap();
    let before = sidecar(&folder.join("a.mp4"));
    let path = folder.to_str().unwrap();

    let result = reel(&["run", "--check", "off", "--dry-run", path]);

    assert_eq!(result.status.code(), Some(0), "{}", stdout(&result));
    assert_eq!(
        said(&result),
        [
            "· check=off (option) · chapters=in-place (config) · repair=copy (default) · \
             budget=none (default) · jobs=N (default) · priority=low (default) · ext=mp4 (default)"
                .to_string(),
            "→ chapters in-place changes the originals · the way back: reel undo FILE · copies \
             wait in .repair/ for reel review"
                .into(),
            "· 1 video file".into(),
            "→ a.mp4  2 chapters to write".into(),
            "✓ Would run over 1 video file in T".into(),
            String::new(),
            "  → chapters to write  1".into(),
            String::new(),
            format!("Next: reel run {path}  (to write it)"),
        ]
    );
    assert_eq!(sidecar(&folder.join("a.mp4")), before);
    assert!(!folder.join(".reel/reports").exists());
}

/// One film of each container with tracks reel has no checker for, and one it checks whole.
fn partly_checkable(test: &str) -> PathBuf {
    let folder = fs::canonicalize(scratch(test)).unwrap();
    fs::create_dir(folder.join(".reel")).unwrap();
    for (name, from) in [
        ("a.mp4", "one-second-with-ac3.mp4"),
        ("b.mkv", "one-second-mpeg2-with-mp3.mkv"),
        ("c.m2ts", "fifth-of-a-second-with-dts.m2ts"),
        ("d.mp4", "one-second-with-sound.mp4"),
    ] {
        fs::write(folder.join(name), film_bytes(from)).unwrap();
    }
    folder
}

const EVERY_CONTAINER: [&str; 6] = ["--ext", "mp4", "--ext", "mkv", "--ext", "m2ts"];

#[test]
fn a_track_reel_cannot_check_is_recorded_and_its_film_counted_apart_from_the_healthy_ones() {
    let folder = partly_checkable("partly");

    let first = check(&folder, &EVERY_CONTAINER);

    assert_eq!(first.status.code(), Some(0), "{}", stdout(&first));
    assert_eq!(
        said(&first),
        [
            "⚠ a.mp4  not fully checked (structure check, facts, new sidecar) · reel cannot check \
             track 1 (audio, ac3)",
            "⚠ b.mkv  not fully checked (structure check, facts, new sidecar) · reel cannot check \
             track 0 (video, mpeg2video), track 1 (audio, mp3)",
            "⚠ c.m2ts  not fully checked (structure check, facts, new sidecar) · reel cannot check \
             track 1 (audio, dts)",
            "✓ d.mp4  healthy (structure check, facts, new sidecar)",
            "✓ Checked 4 video files (structure) in T",
            "",
            "  → sidecars created     4",
            "  ✓ checked (structure)  1",
            "  ✓ facts read           4",
            "  ⚠ not fully checked    3",
        ]
    );
    let recorded = sidecar(&folder.join("b.mkv"));
    assert!(
        recorded.contains(
            "  unchecked:\n  - track: 0\n    kind: video\n    codec: mpeg2video\n  \
             - track: 1\n    kind: audio\n    codec: mp3\nhistory:\n"
        ),
        "{recorded}"
    );
    assert!(!sidecar(&folder.join("d.mp4")).contains("unchecked"));

    // Nothing is due any more, and the films still count.
    let again = check(&folder, &EVERY_CONTAINER);

    assert_eq!(again.status.code(), Some(0));
    assert_eq!(
        said(&again),
        [
            "✓ Checked 4 video files (structure) in T",
            "",
            "  ⚠ not fully checked  3",
            "  · unchanged          1",
        ]
    );
}

#[test]
fn a_bitrot_check_compares_a_partly_checked_film_and_does_not_call_it_healthy() {
    let folder = scratch("partly_bitrot");
    let video = folder.join("a.mp4");
    fs::write(&video, film_bytes("one-second-with-ac3.mp4")).unwrap();
    check(&folder, &[]);
    // long enough ago for the comparison every 30 days to be due
    let stamp = regex::Regex::new(r"at: '[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9:]{8}Z'").unwrap();
    let old = stamp
        .replace_all(&sidecar(&video), "at: '2020-01-01T00:00:00Z'")
        .into_owned();
    fs::write(folder.join("a.mp4.reel"), old).unwrap();

    let result = check(&folder, &["--level", "bitrot"]);

    assert_eq!(result.status.code(), Some(0));
    assert_eq!(
        said(&result),
        [
            "✓ a.mp4  unchanged (bitrot check)",
            "✓ Checked 1 video file (bitrot) in T",
            "",
            "  ✓ checked (bitrot)   1",
            "  ⚠ not fully checked  1",
        ]
    );
}

#[test]
fn status_counts_partly_checked_films_in_a_row_of_their_own_and_ends_in_0() {
    let folder = partly_checkable("partly_status");
    check(&folder, &EVERY_CONTAINER);

    let told = status_in(&folder, &[&EVERY_CONTAINER[..], &["-v"]].concat());

    assert_eq!(told.status.code(), Some(0), "{}", stdout(&told));
    let lines = said(&told);
    assert_eq!(
        lines[0],
        "⚠ a.mp4  not fully checked · reel cannot check track 1 (audio, ac3)"
    );
    assert!(
        lines.contains(&"  ⚠ not fully checked  3".to_string()),
        "{lines:?}"
    );
    assert!(
        lines.contains(&"  ✓ healthy            1".to_string()),
        "{lines:?}"
    );

    let json = status_in(&folder, &[&EVERY_CONTAINER[..], &["--json"]].concat());

    assert_eq!(json.status.code(), Some(0));
    let text = stdout(&json);
    assert!(
        text.contains(r#"{"mark":"unchecked","label":"not fully checked","count":3}"#)
            && text.contains(r#"{"mark":"healthy","label":"healthy","count":1}"#),
        "{text}"
    );
}

#[test]
fn a_run_counts_partly_checked_films_with_and_without_a_check() {
    let folder = partly_checkable("partly_run");

    let run = |more: &[&str]| run_in(&folder, &[&EVERY_CONTAINER[..], more].concat());
    for more in [&[][..], &[], &["--check", "off"]] {
        let result = run(more);
        assert_eq!(result.status.code(), Some(0), "{}", stdout(&result));
        let lines = said(&result);
        assert!(
            lines
                .iter()
                .any(|line| line.starts_with("  ⚠ not fully checked ") && line.ends_with(" 3")),
            "{more:?}: {lines:?}"
        );
        assert!(!lines.iter().any(|line| line.contains("All healthy")));
    }
    assert!(
        stdout(&run(&["--json"]))
            .contains(r#"{"mark":"unchecked","label":"not fully checked","count":3}"#)
    );
}

#[test]
fn subtitles_timecode_and_cover_do_not_count_as_unchecked() {
    let folder = scratch("partly_not");
    for name in [
        "one-second-with-subtitles.mp4",
        "one-second-with-timecode.mp4",
        "one-second-with-cover.mp4",
    ] {
        fs::write(folder.join(name), film_bytes(name)).unwrap();

        let result = check(&folder, &["--level", "full"]);

        let told = stdout(&result);
        assert!(!told.contains("not fully checked"), "{name}: {told}");
        assert!(!sidecar(&folder.join(name)).contains("unchecked"), "{name}");
    }
}

#[test]
fn a_sidecar_of_an_older_reel_without_the_field_stays_healthy_and_is_not_checked_again() {
    let folder = scratch("partly_older");
    let video = folder.join("a.mp4");
    fs::write(&video, film_bytes("one-second-with-ac3.mp4")).unwrap();
    check(&folder, &[]);
    let older = sidecar(&video).replace(
        "  unchecked:\n  - track: 1\n    kind: audio\n    codec: ac3\n",
        "",
    );
    assert!(!older.contains("unchecked"));
    fs::write(folder.join("a.mp4.reel"), &older).unwrap();

    let result = check(&folder, &[]);

    assert_eq!(said(&result), ["✓ All healthy. Nothing to do."]);
    assert_eq!(sidecar(&video), older);
}

#[test]
fn a_full_check_that_covered_every_track_outlives_a_structure_check_that_cannot() {
    let folder = scratch("partly_by_ffmpeg");
    let video = folder.join("a.mp4");
    fs::write(&video, film_bytes("one-second-with-ac3.mp4")).unwrap();
    fs::create_dir(folder.join(".reel")).unwrap();
    fs::write(
        folder.join(".reel/config.toml"),
        "[intervals]\nstructure = \"30d\"\n",
    )
    .unwrap();
    check(&folder, &["--level", "full"]);
    // as a check by ffmpeg leaves it, which decoded the sound
    let stamp = regex::Regex::new(r"at: '[0-9-]{10}T[0-9:]{8}Z'").unwrap();
    let old = stamp
        .replace_all(&sidecar(&video), "at: '2020-01-01T00:00:00Z'")
        .replace(
            "  unchecked:\n  - track: 1\n    kind: audio\n    codec: ac3\n",
            "",
        );
    fs::write(folder.join("a.mp4.reel"), old).unwrap();

    let result = check(&folder, &[]);

    assert_eq!(said(&result)[0], "✓ a.mp4  healthy (structure check)");
    assert!(!sidecar(&video).contains("unchecked"));
}

#[test]
fn show_names_a_partly_checked_film_and_ends_in_0() {
    let folder = scratch("partly_show");
    let video = folder.join("a.mp4");
    fs::write(&video, film_bytes("one-second-with-ac3.mp4")).unwrap();
    check(&folder, &[]);

    let result = reel(&["show", video.to_str().unwrap()]);

    assert_eq!(result.status.code(), Some(0));
    let lines = said_whenever(&result);
    assert_eq!(
        lines[..2],
        [
            "⚠ not fully checked · structure check WHEN",
            "  reel cannot check track 1 (audio, ac3)",
        ]
    );
    assert!(lines.contains(
        &"⚠ track 1 (audio, ac3)  not checked: reel has no checker for this codec".to_string()
    ));
    assert!(!lines.iter().any(|line| line.contains("All healthy")));
}

/// A healthy MP4 beside an AVI and a WMV, two containers reel cannot read.
fn unread_containers(test: &str) -> PathBuf {
    let folder = fs::canonicalize(scratch(test)).unwrap();
    fs::create_dir(folder.join(".reel")).unwrap();
    for (name, from) in [
        ("a.avi", "one-second.avi"),
        ("b.wmv", "one-second.wmv"),
        ("c.mp4", "one-second-with-sound.mp4"),
    ] {
        fs::write(folder.join(name), film_bytes(from)).unwrap();
    }
    folder
}

const WITH_UNREAD: [&str; 6] = ["--ext", "mp4", "--ext", "avi", "--ext", "wmv"];

#[test]
fn a_container_reel_cannot_read_is_no_finding_and_is_checked_once() {
    let folder = unread_containers("unread");

    let first = check(&folder, &WITH_UNREAD);

    assert_eq!(first.status.code(), Some(0), "{}", stdout(&first));
    assert_eq!(
        said(&first),
        [
            "⚠ a.avi  not fully checked (structure check, no facts, new sidecar) · reel cannot \
             check the container (avi)",
            "⚠ b.wmv  not fully checked (structure check, no facts, new sidecar) · reel cannot \
             check the container (asf)",
            "✓ c.mp4  healthy (structure check, facts, new sidecar)",
            "✓ Checked 3 video files (structure) in T",
            "",
            "  → sidecars created     3",
            "  ✓ checked (structure)  1",
            "  ✓ facts read           1",
            "  ⚠ not fully checked    2",
        ]
    );
    let recorded = sidecar(&folder.join("a.avi"));
    assert!(
        recorded.contains("  unchecked:\n  - container: avi\nhistory:\n")
            && recorded.contains("  checksum:\n")
            && !recorded.contains("error"),
        "{recorded}"
    );

    for level in ["changed", "bitrot", "structure"] {
        let again = check(&folder, &[&WITH_UNREAD[..], &["--level", level]].concat());

        assert_eq!(again.status.code(), Some(0));
        assert_eq!(
            said(&again),
            [
                format!("✓ Checked 3 video files ({level}) in T"),
                String::new(),
                "  ⚠ not fully checked  2".into(),
                "  · unchanged          1".into(),
            ]
        );
    }
    assert_eq!(sidecar(&folder.join("a.avi")), recorded);

    let full = [&WITH_UNREAD[..], &["--level", "full"]].concat();
    assert_eq!(check(&folder, &full).status.code(), Some(0));
    let deep = sidecar(&folder.join("a.avi"));
    assert!(deep.contains("  level: full\n"), "{deep}");
    check(&folder, &full);
    assert_eq!(sidecar(&folder.join("a.avi")), deep);
}

#[test]
fn a_bitrot_check_finds_rot_in_a_container_reel_cannot_read() {
    let folder = unread_containers("unread_bitrot");
    let video = folder.join("a.avi");
    check(&folder, &WITH_UNREAD);
    // long enough ago for the comparison every 30 days to be due
    let stamp = regex::Regex::new(r"at: '[0-9-]{10}T[0-9:]{8}Z'").unwrap();
    let old = stamp
        .replace_all(&sidecar(&video), "at: '2020-01-01T00:00:00Z'")
        .into_owned();
    fs::write(folder.join("a.avi.reel"), old).unwrap();
    let written = fs::metadata(&video).unwrap().modified().unwrap();
    let mut bytes = film_bytes("one-second.avi");
    let middle = bytes.len() / 2;
    bytes[middle] ^= 1;
    fs::write(&video, bytes).unwrap();
    let file = fs::File::options().write(true).open(&video).unwrap();
    file.set_modified(written).unwrap();

    let result = check(
        &folder,
        &[&WITH_UNREAD[..], &["--level", "bitrot"]].concat(),
    );

    assert_eq!(result.status.code(), Some(1), "{}", stdout(&result));
    assert!(stdout(&result).contains("bitrot?"), "{}", stdout(&result));
    // A finding of its own, not one of an older reel to be made again.
    let rotten = sidecar(&video);
    check(&folder, &WITH_UNREAD);
    assert_eq!(sidecar(&video), rotten);
}

#[test]
fn every_command_leaves_a_container_reel_cannot_read_as_it_is_and_ends_in_0() {
    let folder = unread_containers("unread_commands");
    let path = folder.to_str().unwrap();
    let count = |output: &Output| {
        said(output)
            .iter()
            .any(|line| line.starts_with("  ⚠ not fully checked ") && line.ends_with(" 2"))
    };

    for more in [&["--dry-run"][..], &[], &[], &["--check", "off"]] {
        let run = run_in(&folder, &[&WITH_UNREAD[..], more].concat());
        assert_eq!(run.status.code(), Some(0), "{more:?}: {}", stdout(&run));
        assert!(more == ["--dry-run"] || count(&run), "{}", stdout(&run));
    }
    let status = status_in(&folder, &[&WITH_UNREAD[..], &["-v"]].concat());
    assert_eq!(status.status.code(), Some(0));
    assert!(count(&status));
    assert_eq!(
        said(&status)[0],
        "⚠ a.avi  not fully checked · reel cannot check the container (avi)"
    );
    for command in [
        &["chapters", path][..],
        &["chapters", "--in-place", path],
        &["repair", path],
        &["repair", "--in-place", path],
        &["review", "--all", path],
    ] {
        let result = reel(&[command, &WITH_UNREAD[..]].concat());
        assert_eq!(result.status.code(), Some(0), "{}", stdout(&result));
        assert!(count(&result), "{command:?}: {}", stdout(&result));
        assert!(!stdout(&result).contains("All healthy"), "{command:?}");
    }
    let show = reel(&["show", folder.join("b.wmv").to_str().unwrap()]);
    assert_eq!(show.status.code(), Some(0), "{}", stdout(&show));
    let lines = said(&show);
    assert!(
        lines.contains(&"⚠ container (asf)  not checked: reel cannot read it".to_string())
            && lines.contains(&"  ⚠ containers not checked  1".to_string())
            && !lines.iter().any(|line| line.contains("audio tracks")),
        "{lines:?}"
    );
    assert_eq!(
        fs::read(folder.join("a.avi")).unwrap(),
        film_bytes("one-second.avi")
    );
    assert_eq!(
        fs::read(folder.join("b.wmv")).unwrap(),
        film_bytes("one-second.wmv")
    );
}

#[test]
fn a_file_that_is_no_film_at_all_stays_a_finding() {
    let folder = scratch("unread_not");
    let film = film_bytes("one-second.mp4");
    let wave = [b"RIFF\x24\0\0\0WAVEfmt ".as_slice(), &[0; 64]].concat();
    for (name, bytes) in [
        ("cut.mp4", &film[..film.len() / 2]),
        ("empty.avi", &[]),
        ("random.avi", &[0x5A; 4096]),
        ("wave.avi", &wave),
        ("cut.wmv", &film_bytes("one-second.wmv")[..15]),
    ] {
        fs::write(folder.join(name), bytes).unwrap();
    }

    let result = check(&folder, &WITH_UNREAD);

    assert_eq!(result.status.code(), Some(1));
    let lines = said(&result);
    assert!(
        lines.contains(&"  ✗ new findings      5".to_string()),
        "{lines:?}"
    );
    assert!(!lines.iter().any(|line| line.contains("not fully checked")));
}

#[test]
fn the_false_finding_of_an_older_reel_goes_with_the_next_check_and_one_of_ffmpeg_stays() {
    let own = regex::Regex::new("tool: reel .*").unwrap();
    for (test, level, tool, code) in [
        ("structure", "structure", "reel 1.2.0", 0),
        ("full", "full", "reel 1.2.0", 0),
        ("ffmpeg", "full", "ffmpeg 6.1.1", 1),
    ] {
        let folder = unread_containers(&format!("unread_older_{test}"));
        check(&folder, &WITH_UNREAD);
        let video = folder.join("a.avi");
        let new = sidecar(&video);
        let head = &new[..new.find("facts:").unwrap()];
        let health = &new[new.find("health:").unwrap()..new.find("history:").unwrap()];
        let old = health
            .replace("level: structure", &format!("level: {level}"))
            .replace(
                "  unchecked:\n  - container: avi\n",
                "  error: Invalid data found when processing input\n",
            );
        let old = own.replace(&old, format!("tool: {tool}"));
        fs::write(folder.join("a.avi.reel"), format!("{head}{old}")).unwrap();
        let status = || status_in(&folder, &WITH_UNREAD).status.code();
        assert_eq!(status(), Some(1), "{test}");

        let result = check(&folder, &WITH_UNREAD);

        assert_eq!(result.status.code(), Some(0), "{}", stdout(&result));
        assert_eq!(status(), Some(code), "{test}: {}", sidecar(&video));
    }
}

fn set_config(folder: &Path, text: &str) {
    fs::create_dir_all(folder.join(".reel")).unwrap();
    fs::write(folder.join(".reel/config.toml"), text).unwrap();
}

#[test]
fn every_command_takes_the_extensions_from_the_config_and_the_option_replaces_them() {
    let folder = unread_containers("config_ext");
    let path = folder.to_str().unwrap();
    set_config(&folder, "ext = [\"mp4\", \".AVI\", \"wmv\"]\n");
    let unread = |output: &Output| {
        said(output)
            .iter()
            .any(|line| line.starts_with("  ⚠ not fully checked ") && line.ends_with(" 2"))
    };

    let checked = check(&folder, &[]);
    assert!(said(&checked).contains(&"✓ Checked 3 video files (structure) in T".to_string()));
    for command in [
        &["check", path][..],
        &["run", path],
        &["run", "--check", "off", path],
        &["status", path],
        &["chapters", path],
        &["repair", path],
        &["review", "--all", path],
    ] {
        let by_config = reel(command);
        assert_eq!(by_config.status.code(), Some(0), "{}", stdout(&by_config));
        assert!(unread(&by_config), "{command:?}: {}", stdout(&by_config));

        let by_option = reel(&[command, &["--ext", "mp4"]].concat());
        assert_eq!(by_option.status.code(), Some(0), "{}", stdout(&by_option));
        let told = stdout(&by_option);
        assert!(!told.contains("not fully checked"), "{command:?}: {told}");
    }

    let head = |more: &[&str]| said(&run_in(&folder, &[&["--dry-run"], more].concat())).remove(0);
    let from_config = head(&[]);
    assert!(
        from_config.ends_with(" · ext=mp4,avi,wmv (config)"),
        "{from_config}"
    );
    let typed = head(&["--ext", ".MKV"]);
    assert!(typed.ends_with(" · ext=mkv (option)"), "{typed}");
}

#[test]
fn the_extensions_of_the_collection_hold_in_a_folder_of_it_and_a_named_film_needs_none() {
    let folder = unread_containers("config_ext_inside");
    let inside = folder.join("Film");
    fs::create_dir(&inside).unwrap();
    fs::rename(folder.join("a.avi"), inside.join("a.avi")).unwrap();
    set_config(&folder, "ext = [\"avi\"]\n");

    for path in [inside, folder.join("c.mp4")] {
        let result = check(&path, &[]);
        assert!(
            said(&result).contains(&"✓ Checked 1 video file (structure) in T".to_string()),
            "{}",
            stdout(&result)
        );
    }
}

#[test]
fn an_extension_taken_off_the_list_leaves_the_sidecars_of_its_films_alone() {
    let folder = unread_containers("config_ext_fewer");
    let path = folder.to_str().unwrap();
    set_config(&folder, "ext = [\"mp4\", \"avi\", \"wmv\"]\n");
    check(&folder, &[]);
    let kept = sidecar(&folder.join("a.avi"));
    fs::remove_file(folder.join("b.wmv")).unwrap();

    set_config(&folder, "ext = [\"mp4\"]\n");
    for command in [&["check", path][..], &["run", path]] {
        let result = reel(command);
        assert_eq!(result.status.code(), Some(0), "{}", stdout(&result));
        assert_eq!(sidecar(&folder.join("a.avi")), kept);
        // Nothing of an extension not asked for is touched, a sidecar left behind included.
        assert!(folder.join("b.wmv.reel").exists(), "{command:?}");
    }

    set_config(&folder, "ext = [\"mp4\", \"avi\", \"wmv\"]\n");
    check(&folder, &[]);
    assert_eq!(sidecar(&folder.join("a.avi")), kept);
    assert!(!folder.join("b.wmv.reel").exists());
}

#[test]
fn a_wrong_extension_stops_every_command_that_looks_for_films() {
    let folder = unread_containers("config_ext_wrong");
    let path = folder.to_str().unwrap();
    set_config(&folder, "ext = \"mkv\"\n");
    for command in [
        &["run", path][..],
        &["check", path],
        &["chapters", path],
        &["repair", path],
        &["status", path],
        &["review", "--all", path],
    ] {
        let result = reel(command);
        assert_eq!(result.status.code(), Some(2), "{command:?}");
        assert_eq!(
            said(&result),
            [format!(
                "✗ {path}/.reel/config.toml:1: `ext` is a list like [\"mp4\", \"mkv\"], not \"mkv\""
            )]
        );
    }

    let typed = check(&folder, &["--ext", "mp4,mkv"]);
    assert_eq!(typed.status.code(), Some(2));
    assert!(
        stderr(&typed).contains("`mp4,mkv` is no extension; write it like `mkv`"),
        "{}",
        stderr(&typed)
    );
    assert!(!folder.join("c.mp4.reel").exists());
}

#[test]
fn a_next_step_repeats_the_typed_extensions_and_leaves_those_of_the_config_out() {
    let folder = scratch("next_ext");
    let folder = fs::canonicalize(folder).unwrap();
    let path = folder.to_str().unwrap();
    let ext = ["--ext", "mkv", "--ext", ".TS"];
    let typed = format!("--ext mkv --ext ts {path}");
    let film = film_bytes("one-second-of-motion.mkv");
    fs::write(folder.join("a.mkv"), &film).unwrap();
    let told = |command: &[&str], more: &[&str]| stdout(&reel(&[command, more, &[path]].concat()));
    let expect = |command: &[&str], more: &[&str], next: String| {
        let said = told(command, more);
        assert!(said.contains(&next), "{command:?} wants {next:?}: {said}");
    };

    expect(&["run"], &ext, format!("To start: reel run --yes {typed}"));
    expect(
        &["check", "--dry-run"],
        &ext,
        format!("Next: reel check {typed}  ("),
    );
    expect(
        &["status"],
        &ext,
        format!("Next: reel run --budget 2h {typed}  ("),
    );
    expect(
        &["run", "--dry-run"],
        &ext,
        format!("Next: reel run --yes {typed}  ("),
    );

    set_config(&folder, "ext = [\"mkv\", \"ts\"]\n");
    expect(
        &["status"],
        &[],
        format!("Next: reel run --budget 2h {path}  ("),
    );
    told(&["check"], &[]);
    expect(&["status"], &ext, format!("Next: reel chapters {typed}  ("));
    expect(&["status"], &[], format!("Next: reel chapters {path}  ("));

    // changed since, so there is something to check before chapters
    fs::write(folder.join("a.mkv"), [&film[..], b"\0"].concat()).unwrap();
    expect(&["chapters"], &ext, format!("Next: reel check {typed}  ("));

    // a finding a recipe fits, and then the copy that waits
    fs::write(
        folder.join("b.mp4"),
        film_bytes("one-second-with-cover.mp4"),
    )
    .unwrap();
    let mp4 = ["--ext", "mp4"];
    expect(
        &["check"],
        &mp4,
        format!("Next: reel repair --ext mp4 {path}  ("),
    );
    expect(
        &["repair"],
        &mp4,
        format!("Next: reel review --ext mp4 {path}  ("),
    );
}

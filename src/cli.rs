use std::net::IpAddr;
use std::path::{Path, PathBuf};

use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};

use crate::output::{Color, quoted};

/// Check a video collection and record what is known about each file.
#[derive(Parser)]
#[command(name = "reel", version)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
    /// When to colour the output; `auto` colours a terminal unless NO_COLOR is set.
    #[arg(long, global = true, value_enum, value_name = "WHEN", default_value_t = Color::Auto)]
    pub color: Color,
}

/// The groups `reel --help` lists the commands in, in this order. A new command goes into one of
/// them; a test fails for a command left out.
pub const GROUPS: [(&str, &[&str]); 2] = [
    (
        "Daily",
        &["run", "status", "browser", "review", "show", "undo"],
    ),
    ("Single steps", &["check", "chapters", "repair"]),
];

/// clap lists every command under one heading; the groups are written into the help template.
pub fn command() -> clap::Command {
    let command = Cli::command();
    let heading = command.get_styles().get_header();
    let literal = command.get_styles().get_literal();
    let about = |name: &str| {
        let found = command.find_subcommand(name);
        found
            .and_then(|c| c.get_about())
            .map(|about| about.to_string())
    };
    let width = GROUPS
        .iter()
        .flat_map(|(_, names)| names.iter())
        .map(|n| n.len())
        .max();
    let width = width.unwrap_or(0);
    let mut groups = String::new();
    for (title, names) in GROUPS.iter().filter(|(_, names)| !names.is_empty()) {
        groups.push_str(&format!("{heading}{title}:{heading:#}\n"));
        for name in *names {
            let about = about(name).unwrap_or_default();
            let pad = " ".repeat(width - name.len());
            groups.push_str(&format!("  {literal}{name}{literal:#}{pad}  {about}\n"));
        }
        groups.push('\n');
    }
    let template = format!(
        "{{about-with-newline}}\n{{usage-heading}} {{usage}}\n\n{groups}\
         {heading}Options:{heading:#}\n{{options}}{{after-help}}"
    );
    let exit_codes = format!(
        "{heading}Exit codes, the same for every command:{heading:#}\n\
         \x20 {literal}0{literal:#}  nothing new\n\
         \x20 {literal}1{literal:#}  something needs a look: a new finding, or a copy newly waiting for reel review\n\
         \x20    (status and show: a damaged video file, an unusable sidecar or a waiting copy)\n\
         \x20 {literal}2{literal:#}  the command failed, or was called wrong"
    );
    command
        .after_help(exit_codes)
        .help_template(template)
        .color(requested_color(
            std::env::args_os()
                .skip(1)
                .filter_map(|arg| arg.into_string().ok()),
        ))
}

/// Parses the command line, `--help` included.
pub fn parse() -> Cli {
    let matches = command().get_matches();
    Cli::from_arg_matches(&matches).unwrap_or_else(|error| error.exit())
}

/// `--color` as typed, for clap's own help and errors, which are written before the parse ends.
fn requested_color(mut args: impl Iterator<Item = String>) -> clap::ColorChoice {
    while let Some(arg) = args.next() {
        let value = match arg.strip_prefix("--color") {
            Some("") => args.next(),
            Some(rest) => rest.strip_prefix('=').map(String::from),
            None => continue,
        };
        return match value.as_deref() {
            Some("always") => clap::ColorChoice::Always,
            Some("never") => clap::ColorChoice::Never,
            _ => clap::ColorChoice::Auto,
        };
    }
    clap::ColorChoice::Auto
}

#[derive(Subcommand)]
pub enum Command {
    /// Everything due, in one run: check, heal, chapters. For cron or a systemd timer.
    Run(Run),
    /// Give every video file a sidecar, take every measurement it is missing, and clear up after
    /// it.
    Check(Check),
    /// Give every video file without chapters a mark every five minutes, as a copy or in the video
    /// file.
    Chapters(Chapters),
    /// Mend every video file whose finding this tool knows a handgrip for, as a copy or in the
    /// video file.
    Repair(Repair),
    /// How the collection stands: healthy, damaged, due, waiting. Reads no video file.
    Status(Status),
    /// The same as a page in the browser, with every video file and the past runs. Changes nothing.
    Browser(Browser),
    /// The waiting repaired and chapter copies, one by one: yes puts the copy in the video file's
    /// place.
    Review(Review),
    /// Everything about one video file: its state, what reel changed, every complaint with track
    /// and time.
    Show(Show),
    /// Take back the last change reel made to this video file; again for the one before.
    Undo(Undo),
}

#[derive(Args)]
pub struct Walk {
    /// Directory to walk, or a single video file.
    #[arg(value_parser = existing)]
    pub path: PathBuf,
    #[command(flatten)]
    pub extensions: Extensions,
    /// Report what would happen, write nothing.
    #[arg(long)]
    pub dry_run: bool,
    #[command(flatten)]
    pub talk: Talk,
}

#[derive(Args)]
pub struct Run {
    /// The collection, a folder in it, or a single video file. Without it, the collection
    /// around the current folder, found by its `.reel/`.
    #[arg(value_parser = existing)]
    pub path: Option<PathBuf>,
    /// How far to check, as `reel check --level`; `off` checks nothing. Without it, `check` in
    /// .reel/config.toml decides, and without that everything due up to `full`.
    #[arg(long, value_name = "LEVEL", value_parser = ["off", "changed", "bitrot", "structure", "full"])]
    pub check: Option<String>,
    /// How chapters reach a video file without them: `in-place` writes them into the video file,
    /// `copy` puts a copy into `.chapters/` for `reel review`. Without it, `chapters` in
    /// .reel/config.toml decides, and without that `in-place`.
    #[arg(long, value_enum, value_name = "MODE")]
    pub chapters: Option<crate::config::Mode>,
    /// How a video file with a finding a recipe fits is healed: `in-place` puts the checked repair
    /// in the video file's place, `copy` puts it into `.repair/` for `reel review`. Without it,
    /// `repair` in .reel/config.toml decides, and without that `copy`.
    #[arg(long, value_enum, value_name = "MODE")]
    pub repair: Option<crate::config::Mode>,
    /// Start no video file after this long, like `2h`, `90m` or `1h30m`; the next run goes on where
    /// this one ended. Without it, `budget` in .reel/config.toml decides, and without that there is
    /// no limit.
    #[arg(long, value_parser = crate::config::duration, value_name = "DURATION")]
    pub budget: Option<std::time::Duration>,
    /// How many video files are checked at once from one disk. Without it, `jobs` in
    /// .reel/config.toml decides, and without that one video file for each core.
    #[arg(long, value_parser = crate::config::jobs, value_name = "N")]
    pub jobs: Option<usize>,
    /// `low` leaves the processor and the disk to every other program first and takes what
    /// they leave over; `normal` runs as any program does. Without it, `priority` in
    /// .reel/config.toml decides, and without that `low`.
    #[arg(long, value_enum, value_name = "PRIORITY")]
    pub priority: Option<crate::config::Priority>,
    /// Show the plan and what would happen, write nothing.
    #[arg(long)]
    pub dry_run: bool,
    /// Ask nothing, the first run in a collection without `.reel/` included.
    #[arg(long)]
    pub yes: bool,
    /// Print the summary as one JSON object, for scripts; what reel says on the way goes to
    /// stderr.
    #[arg(long)]
    pub json: bool,
    #[command(flatten)]
    pub extensions: Extensions,
    #[command(flatten)]
    pub talk: Talk,
}

#[derive(Args)]
pub struct Chapters {
    #[command(flatten)]
    pub walk: Walk,
    /// Write the chapters into the video file itself, in milliseconds and without a copy. `reel
    /// undo FILE` takes them back; a video file that does not read back as the same video file is
    /// put back at once. Without it or `--copy`, `chapters` in .reel/config.toml decides, and
    /// without that the chapters go into the video file.
    #[arg(long, conflicts_with = "copy")]
    pub in_place: bool,
    /// Put a copy with the chapters into `.chapters/` beside the video file, which stays untouched.
    #[arg(long)]
    pub copy: bool,
}

impl Chapters {
    /// The mode typed on the command line, if one was.
    pub fn mode(&self) -> Option<crate::config::Mode> {
        mode(self.in_place, self.copy)
    }
}

#[derive(Args)]
pub struct Repair {
    #[command(flatten)]
    pub walk: Walk,
    /// Put the repaired video file in the original's place once it is checked without a finding.
    /// The old original waits in .reel/originals/ of the collection, `reel undo FILE` puts it back
    /// and `reel undo --forget FILE` deletes it; a recipe outside `in-place-recipes` of
    /// .reel/config.toml is still written as a copy. Without it or `--copy`, `repair` in
    /// .reel/config.toml decides, and without that `--copy`.
    #[arg(long, conflicts_with = "copy")]
    pub in_place: bool,
    /// Put the repaired copy into `.repair/` beside the video file, which stays untouched.
    #[arg(long)]
    pub copy: bool,
}

impl Repair {
    /// The mode typed on the command line, if one was.
    pub fn mode(&self) -> Option<crate::config::Mode> {
        mode(self.in_place, self.copy)
    }
}

fn mode(in_place: bool, copy: bool) -> Option<crate::config::Mode> {
    use crate::config::Mode;
    match (in_place, copy) {
        (true, _) => Some(Mode::InPlace),
        (_, true) => Some(Mode::Copy),
        _ => None,
    }
}

#[derive(Args)]
pub struct Check {
    #[command(flatten)]
    pub walk: Walk,
    /// How far to check. Each level finds what the one before it finds, and more. Checked is what
    /// is due up to this level: a video file never checked or changed since, one never checked at a
    /// level, and one whose last check there is older than `[intervals]` in .reel/config.toml
    /// (`bitrot` every 30 days, the others only after a change); everything else costs a `stat`.
    /// The times are those of a 1.35 GB video file. Without it, `check` in .reel/config.toml
    /// decides, and without that `structure`.
    #[arg(long, value_enum, value_name = "LEVEL")]
    pub level: Option<CheckLevel>,
    /// Start no video file after this long, like `2h`, `90m` or `1h30m`; one that would not fit in
    /// what is left waits, and one still being read when it ends is given up and checked again next
    /// time, except the first. The next run goes on where this one ended: never checked first, then
    /// changed, then the longest without a check. Without it, `budget` in .reel/config.toml
    /// decides, and without that there is no limit.
    #[arg(long, value_parser = crate::config::duration, value_name = "DURATION")]
    pub budget: Option<std::time::Duration>,
    /// How many video files are checked at once from one disk. Without it, `jobs` in
    /// .reel/config.toml decides, and without that one video file for each core.
    #[arg(long, value_parser = crate::config::jobs, value_name = "N")]
    pub jobs: Option<usize>,
}

/// The levels of `reel check`, in the order of what they find.
#[derive(Clone, Copy, Debug, PartialEq, PartialOrd, ValueEnum)]
pub enum CheckLevel {
    /// Reads size and mtime only. Finds video files changed or new since their last check.
    /// Milliseconds.
    Changed,
    /// Reads every byte at disk speed and compares it with the checksum. Finds bitrot in a video
    /// file checked before. About 10 s from a spinning disk, under 1 s from the cache.
    Bitrot,
    /// Reads container, NAL units, parameter sets and every header, and takes the checksum.
    /// Finds damaged packaging and headers. About 1 to 2 s.
    Structure,
    /// Parses every slice and frame to its last syntax element. Finds every bit error in
    /// picture and sound. About 1 to 3 minutes.
    Full,
}

impl CheckLevel {
    pub fn name(self) -> &'static str {
        match self {
            CheckLevel::Changed => "changed",
            CheckLevel::Bitrot => "bitrot",
            CheckLevel::Structure => "structure",
            CheckLevel::Full => "full",
        }
    }
}

#[derive(Args)]
pub struct Review {
    /// Directory to walk, or a single video file. Without it, the collection around the current
    /// folder, found by its `.reel/`.
    #[arg(value_parser = existing)]
    pub path: Option<PathBuf>,
    #[command(flatten)]
    pub extensions: Extensions,
    /// Take every checked copy without asking; needs no terminal. A copy with a finding, or not
    /// measured yet, is still left waiting.
    #[arg(long)]
    pub all: bool,
    #[command(flatten)]
    pub talk: Talk,
}

#[derive(Args)]
pub struct Status {
    /// The collection, or a folder in it. Without it, the collection around the current folder,
    /// found by its `.reel/`.
    #[arg(value_parser = directory)]
    pub path: Option<PathBuf>,
    #[command(flatten)]
    pub extensions: Extensions,
    /// Print the summary as one JSON object, for scripts; every damaged video file is in it.
    #[arg(long)]
    pub json: bool,
    #[command(flatten)]
    pub talk: Talk,
}

#[derive(Args)]
pub struct Browser {
    /// The collection, or a folder in it. Without it, the collection around the current folder,
    /// found by its `.reel/`.
    #[arg(value_parser = directory)]
    pub path: Option<PathBuf>,
    /// Port to serve the page on. If it is in use, reel offers the next free one; `0` takes any.
    #[arg(long, default_value_t = crate::browser::PORT)]
    pub port: u16,
    /// Address to serve the page on. `0.0.0.0` lets in every machine in the network, without a
    /// password: each can read the names of the video files and their findings.
    #[arg(long, value_name = "ADDRESS", default_value = "127.0.0.1")]
    pub host: IpAddr,
    #[command(flatten)]
    pub extensions: Extensions,
    #[command(flatten)]
    pub talk: Talk,
}

#[derive(Args)]
pub struct Show {
    /// The one video file to show.
    #[arg(value_parser = file)]
    pub path: PathBuf,
    /// Show only what the sidecar holds, without reading the video file.
    #[arg(long)]
    pub no_check: bool,
    #[command(flatten)]
    pub talk: Talk,
}

#[derive(Args)]
pub struct Undo {
    /// The video file to take the last change back from.
    #[arg(value_parser = file)]
    pub path: PathBuf,
    /// Give up every way back of this video file instead, and delete its old originals in
    /// .reel/originals/.
    #[arg(long)]
    pub forget: bool,
    /// Report what would happen, write nothing.
    #[arg(long)]
    pub dry_run: bool,
    #[command(flatten)]
    pub talk: Talk,
}

#[derive(Args)]
pub struct Extensions {
    /// Extension to look for; repeat for more. Without it, `ext` in .reel/config.toml decides,
    /// and without that `mp4`.
    #[arg(long = "ext", value_parser = crate::config::extension, value_name = "EXT")]
    pub wanted: Option<Vec<String>>,
}

impl Extensions {
    /// `path` as the next command takes it, behind the extensions typed for this one: without them
    /// it would look for other video files.
    pub fn before(&self, path: &Path) -> String {
        let typed = self.wanted.iter().flatten();
        typed
            .map(|name| format!("--ext {} ", quoted(name)))
            .chain([quoted(&path.display().to_string())])
            .collect()
    }
}

#[derive(Args)]
pub struct Talk {
    /// Also report what was skipped.
    #[arg(short, long, conflicts_with = "quiet")]
    pub verbose: bool,
    /// Report warnings and errors only.
    #[arg(short, long)]
    pub quiet: bool,
}

fn existing(value: &str) -> Result<PathBuf, String> {
    let path = PathBuf::from(value);
    if path.exists() {
        Ok(path)
    } else {
        Err(format!("'{value}' does not exist"))
    }
}

fn directory(value: &str) -> Result<PathBuf, String> {
    let path = existing(value)?;
    if path.is_dir() {
        Ok(path)
    } else {
        Err(format!("'{value}' is not a directory"))
    }
}

fn file(value: &str) -> Result<PathBuf, String> {
    let path = existing(value)?;
    if path.is_dir() {
        Err(format!("'{value}' is a directory"))
    } else {
        Ok(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_command_is_in_exactly_one_help_group() {
        let mut grouped: Vec<&str> = GROUPS
            .iter()
            .flat_map(|(_, names)| names.to_vec())
            .collect();
        grouped.sort();
        let mut commands: Vec<String> = Cli::command()
            .get_subcommands()
            .map(|command| command.get_name().to_string())
            .collect();
        commands.sort();
        assert_eq!(grouped, commands);
    }

    #[test]
    fn the_colour_for_clap_is_found_in_either_spelling() {
        let typed = |args: &[&str]| requested_color(args.iter().map(|arg| arg.to_string()));
        assert_eq!(
            typed(&["check", "--color", "never"]),
            clap::ColorChoice::Never
        );
        assert_eq!(
            typed(&["--color=always", "--help"]),
            clap::ColorChoice::Always
        );
        assert_eq!(typed(&["--help"]), clap::ColorChoice::Auto);
    }
}

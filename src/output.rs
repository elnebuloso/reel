//! Everything reel says goes through here, so every command speaks the same colours and symbols:
//! one line per message on stdout, a progress display on stderr while a run walks, and a closing
//! summary that ends in at most one next step.

use std::cell::RefCell;
use std::ffi::OsString;
use std::io::{self, IsTerminal, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use chrono::{DateTime, Local, TimeZone};

use crate::show;

/// When to colour: `--color`.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, clap::ValueEnum)]
pub enum Color {
    #[default]
    Auto,
    Always,
    Never,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Level {
    Debug,
    Info,
    Warning,
    Error,
}

/// What a line means. Colour and symbol both say it, so a log without colour reads the same.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mark {
    /// Healthy or done.
    Healthy,
    /// Waits for a person.
    Waiting,
    /// Damaged, or an error.
    Broken,
    /// reel changes something.
    Changing,
    /// Without a finding, but reel could not check all of it. Nothing a person has to act on.
    Unchecked,
    /// Skipped or unchanged.
    Skipped,
    /// A line belonging to the one above it.
    Plain,
}

const RESET: &str = "\x1b[0m";
const BOLD: &str = "\x1b[1m";

impl Mark {
    /// The mark as `--json` names it.
    pub fn name(self) -> &'static str {
        match self {
            Mark::Healthy => "healthy",
            Mark::Waiting => "waiting",
            Mark::Broken => "broken",
            Mark::Changing => "changing",
            Mark::Unchecked => "unchecked",
            Mark::Skipped => "skipped",
            Mark::Plain => "plain",
        }
    }

    fn symbol(self) -> &'static str {
        match self {
            Mark::Healthy => "✓",
            Mark::Waiting => "!",
            Mark::Broken => "✗",
            Mark::Changing => "→",
            Mark::Unchecked => "⚠",
            Mark::Skipped => "·",
            Mark::Plain => "",
        }
    }

    fn color(self) -> &'static str {
        match self {
            Mark::Healthy => "\x1b[32m",
            Mark::Waiting => "\x1b[33m",
            Mark::Broken => "\x1b[31m",
            Mark::Changing => "\x1b[34m",
            Mark::Unchecked => "\x1b[33m",
            Mark::Skipped => "\x1b[90m",
            Mark::Plain => "",
        }
    }
}

/// One line as it is printed. What needs a person, and what was skipped, is coloured as a whole;
/// elsewhere only the symbol is, so a long list of healthy films stays quiet to the eye.
fn line(mark: Mark, text: &str, colors: bool) -> String {
    let symbol = mark.symbol();
    match (mark, colors) {
        (Mark::Plain, _) => text.to_string(),
        (_, false) => format!("{symbol} {text}"),
        (Mark::Broken | Mark::Waiting | Mark::Skipped, true) => {
            format!("{}{symbol} {text}{RESET}", mark.color())
        }
        (_, true) => format!("{}{symbol}{RESET} {text}", mark.color()),
    }
}

/// A line as a log keeps it: the time it was said in front, ISO 8601 to the second with the
/// offset, so a file written by cron tells when. An empty line stays empty.
fn stamped<Zone: TimeZone>(moment: DateTime<Zone>, text: &str) -> String
where
    Zone::Offset: std::fmt::Display,
{
    if text.is_empty() {
        return String::new();
    }
    format!("{} {text}", moment.format("%Y-%m-%dT%H:%M:%S%:z"))
}

/// Whether to colour a stream: `--color always|never` decides, `auto` asks for a terminal and
/// steps back for a non-empty `NO_COLOR`.
pub fn colors(choice: Color, terminal: bool, no_color: Option<OsString>) -> bool {
    match choice {
        Color::Always => true,
        Color::Never => false,
        Color::Auto => terminal && no_color.is_none_or(|value| value.is_empty()),
    }
}

/// A span of time as a person reads it: `0.8 s`, `42 s`, `3 min 5 s`, `1 h 58 min`.
pub fn span(duration: Duration) -> String {
    let seconds = duration.as_secs_f64();
    if seconds < 10.0 {
        return format!("{seconds:.1} s");
    }
    let whole = duration.as_secs();
    match whole {
        0..60 => format!("{whole} s"),
        60..3600 => format!("{} min {} s", whole / 60, whole % 60),
        _ => format!("{} h {} min", whole / 3600, whole / 60 % 60),
    }
}

/// A count with its noun: `1 film`, `3 films`.
pub fn counted(count: usize, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

/// What a command tells a script or cron in its exit code; every command means the same by it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exit {
    /// 0: nothing new for a person.
    Quiet = 0,
    /// 1: something needs a look — a new finding, or a copy waiting for `reel review`.
    News = 1,
    /// 2: the command did not get through. A wrong call ends in 2 as well, from clap.
    Failed = 2,
}

impl Exit {
    /// `News` when `new` counts anything, but never for a dry run: it records nothing, so the
    /// real run still has the news to tell.
    pub fn news(new: usize, dry_run: bool) -> Exit {
        if new > 0 && !dry_run {
            Exit::News
        } else {
            Exit::Quiet
        }
    }
}

impl From<Exit> for std::process::ExitCode {
    fn from(exit: Exit) -> Self {
        Self::from(exit as u8)
    }
}

/// A path as it can be pasted back into a shell.
pub fn quoted(text: &str) -> String {
    if text.contains(|c: char| c.is_whitespace() || "'\"$`\\".contains(c)) {
        format!("'{}'", text.replace('\'', r"'\''"))
    } else {
        text.to_string()
    }
}

/// The closing summary of a run: what happened, newest and most urgent first, and at most one
/// next step.
pub struct Summary {
    /// What the run did, without the time it took: `Checked 3 films`.
    pub headline: String,
    /// One row per kind of outcome; rows counting nothing are left out.
    pub rows: Vec<(Mark, String, usize)>,
    /// The one command to run next, with why: `reel repair /films  (2 new findings)`.
    pub next: Option<String>,
}

impl Summary {
    /// The summary for a machine: every row, those counting nothing included, so each label is
    /// always there. `extra` adds fields of the command's own, already written as JSON.
    pub fn json(&self, extra: &[(&str, String)]) -> String {
        let rows: Vec<_> = self
            .rows
            .iter()
            .map(|(mark, label, count)| {
                format!(
                    r#"{{"mark":"{}","label":{},"count":{count}}}"#,
                    mark.name(),
                    json_text(label)
                )
            })
            .collect();
        let next = self.next.as_deref().map_or("null".into(), json_text);
        let mut fields = vec![
            format!(r#""headline":{}"#, json_text(&self.headline)),
            format!(r#""rows":[{}]"#, rows.join(",")),
            format!(r#""next":{next}"#),
        ];
        fields.extend(
            extra
                .iter()
                .map(|(key, value)| format!(r#""{key}":{value}"#)),
        );
        format!("{{{}}}", fields.join(","))
    }
}

/// A string as JSON writes it.
pub fn json_text(text: &str) -> String {
    let mut written = String::from('"');
    for c in text.chars() {
        match c {
            '"' => written.push_str("\\\""),
            '\\' => written.push_str("\\\\"),
            '\n' => written.push_str("\\n"),
            c if (c as u32) < 0x20 => written.push_str(&format!("\\u{:04x}", c as u32)),
            c => written.push(c),
        }
    }
    written.push('"');
    written
}

const NOTHING_TO_DO: &str = "All healthy. Nothing to do.";

/// The lines that close a run. A run that changed and found nothing says so in one line.
fn closing(summary: &Summary, elapsed: Duration, stopped: bool, colors: bool) -> Vec<String> {
    let rows: Vec<_> = summary.rows.iter().filter(|row| row.2 > 0).collect();
    let calm = |mark| matches!(mark, Mark::Healthy | Mark::Skipped | Mark::Changing);
    let quiet = rows.iter().all(|row| row.0 == Mark::Skipped);
    if !stopped && quiet && summary.next.is_none() {
        return vec![line(Mark::Healthy, NOTHING_TO_DO, colors)];
    }
    let headline = if stopped {
        line(
            Mark::Broken,
            &format!("Stopped after {} · {}", span(elapsed), summary.headline),
            colors,
        )
    } else {
        let text = format!("{} in {}", summary.headline, span(elapsed));
        line(Mark::Healthy, &text, colors)
    };
    let mut lines = vec![headline];
    if !rows.is_empty() {
        lines.push(String::new());
        let label = rows.iter().map(|row| row.1.chars().count()).max().unwrap();
        let count = rows
            .iter()
            .map(|row| row.2.to_string().len())
            .max()
            .unwrap();
        for (mark, text, number) in &rows {
            let text = format!("{text:<label$}  {number:>count$}");
            lines.push(format!("  {}", line(*mark, &text, colors)));
        }
    }
    let ending = match &summary.next {
        Some(next) if colors => Some(format!("{BOLD}Next:{RESET} {next}")),
        Some(next) => Some(format!("Next: {next}")),
        None if !stopped && rows.iter().all(|row| calm(row.0)) => {
            Some(line(Mark::Healthy, NOTHING_TO_DO, colors))
        }
        None => None,
    };
    if let Some(ending) = ending {
        lines.push(String::new());
        lines.push(ending);
    }
    lines
}

/// How far one film has got: the step at hand and the bytes read in it, told by the threads that
/// work on the film and read by the progress display.
#[derive(Default)]
pub struct Meter {
    step: Mutex<String>,
    /// Bytes of the film read in this step.
    pub read: AtomicU64,
}

impl Meter {
    /// Turns to the next step, its bytes counted from nothing.
    pub fn step(&self, name: &str) {
        *self.step.lock().expect("held") = name.to_string();
        self.read.store(0, Ordering::Relaxed);
    }

    fn bytes(&self) -> u64 {
        self.read.load(Ordering::Relaxed)
    }
}

/// A film at hand, as the progress display shows it.
struct Running {
    name: String,
    size: u64,
    since: DateTime<Local>,
    began: Instant,
    meter: Arc<Meter>,
}

/// What runs along on the terminal while a run walks: a line for the run, one for each film at
/// hand.
struct Board {
    total: usize,
    done: usize,
    /// The bytes of all films to work through; 0 where the run does not count them.
    bytes: u64,
    done_bytes: u64,
    running: Vec<Running>,
    deadline: Option<DateTime<Local>>,
    started: Instant,
    drawn: Option<Instant>,
    /// Lines of it standing on the terminal now.
    shown: usize,
}

impl Board {
    fn new(total: usize, bytes: u64, deadline: Option<DateTime<Local>>) -> Board {
        Board {
            total,
            done: 0,
            bytes,
            done_bytes: 0,
            running: Vec::new(),
            deadline,
            started: Instant::now(),
            drawn: None,
            shown: 0,
        }
    }

    fn finish(&mut self, at: usize) {
        let film = self.running.remove(at);
        self.done += 1;
        self.done_bytes += film.size;
    }
}

/// The lines of the board, each cut to the terminal's width so none wraps: how many, how long so
/// far and still, until when the budget lasts; then each film at hand with its step, how far it
/// got and since when.
fn board_lines(board: &Board, now: Instant, width: usize, colors: bool) -> Vec<String> {
    let elapsed = now.duration_since(board.started);
    let mut parts = vec![format!("{}/{}", board.done, board.total), span(elapsed)];
    let read = board.done_bytes
        + board
            .running
            .iter()
            .map(|film| film.meter.bytes().min(film.size))
            .sum::<u64>();
    let left = if board.bytes > 0 {
        parts.push(format!("{}/{}", show::size(read), show::size(board.bytes)));
        (read > 0).then(|| elapsed.mul_f64(board.bytes.saturating_sub(read) as f64 / read as f64))
    } else {
        (board.done > 0).then(|| elapsed / board.done as u32 * (board.total - board.done) as u32)
    };
    if let Some(left) = left {
        parts.push(format!("about {} left", span(left)));
    }
    if let Some(deadline) = board.deadline {
        parts.push(format!("budget ends {}", deadline.format("%H:%M")));
    }
    let cut = |text: String| -> String {
        // shortcut: counts chars, not columns; a name in wide characters may still wrap.
        text.chars().take(width.saturating_sub(3)).collect()
    };
    let mut lines = vec![line(Mark::Changing, &cut(parts.join(" · ")), colors)];
    let name_width = board
        .running
        .iter()
        .map(|film| film.name.chars().count())
        .max()
        .unwrap_or(0);
    let step_width = board
        .running
        .iter()
        .map(|film| film.meter.step.lock().expect("held").chars().count())
        .max()
        .unwrap_or(0);
    for film in &board.running {
        let step = film.meter.step.lock().expect("held").clone();
        let mut row = format!("    {:<name_width$}  {step:<step_width$}", film.name);
        let bytes = film.meter.bytes().min(film.size);
        if bytes > 0 {
            let percent = bytes * 100 / film.size;
            row += &format!(
                "  {percent:>3} %  {}/{}",
                show::size(bytes),
                show::size(film.size)
            );
        }
        row += &format!(
            "  since {} · {}",
            film.since.format("%H:%M:%S"),
            span(now.duration_since(film.began))
        );
        lines.push(cut(row));
    }
    lines
}

/// Redrawing more often on news only makes the board flicker.
const REDRAW: Duration = Duration::from_millis(100);

/// How often the board is drawn anew without news, so its clock shows the run is alive.
const TICK: Duration = Duration::from_millis(500);

/// Writes what reel has to say, dropping what lies below the chosen level.
pub struct Output {
    threshold: Level,
    colors: bool,
    /// Whether each line carries its time: stdout goes to a log, not to a person watching.
    stamps: bool,
    /// Lines go to stderr, leaving stdout to the one JSON object of `--json`.
    stderr: bool,
    started: Instant,
    /// Whether a progress display may be drawn: stderr is a terminal, and somebody wants to see it.
    draws: bool,
    progress_colors: bool,
    /// Shared with the thread that draws it each tick.
    board: Arc<Mutex<Option<Board>>>,
    /// Ends the ticking thread when dropped.
    ticker: RefCell<Option<(mpsc::Sender<()>, thread::JoinHandle<()>)>>,
    /// Where the lines are kept instead of written, for a film worked on beside others.
    kept: Option<RefCell<Vec<String>>>,
}

impl Output {
    pub fn new(verbose: bool, quiet: bool, color: Color) -> Self {
        Self::to(verbose, quiet, color, false)
    }

    /// Says everything on stderr, so stdout carries nothing but what the command prints itself.
    pub fn on_stderr(verbose: bool, quiet: bool, color: Color) -> Self {
        Self::to(verbose, quiet, color, true)
    }

    fn to(verbose: bool, quiet: bool, color: Color, stderr: bool) -> Self {
        let threshold = if verbose {
            Level::Debug
        } else if quiet {
            Level::Warning
        } else {
            Level::Info
        };
        let no_color = std::env::var_os("NO_COLOR");
        let terminal = io::stderr().is_terminal();
        let lines = if stderr {
            terminal
        } else {
            io::stdout().is_terminal()
        };
        Output {
            threshold,
            colors: colors(color, lines, no_color.clone()),
            stamps: !lines,
            stderr,
            started: Instant::now(),
            draws: terminal && !quiet,
            progress_colors: colors(color, terminal, no_color),
            board: Arc::default(),
            ticker: RefCell::new(None),
            kept: None,
        }
    }

    /// An output like this one that keeps its lines, for `replay` to write them.
    pub fn keeping(&self) -> Output {
        Output {
            draws: false,
            board: Arc::default(),
            ticker: RefCell::new(None),
            kept: Some(RefCell::new(Vec::new())),
            ..*self
        }
    }

    /// The lines kept since the last call.
    pub fn take_kept(&self) -> Vec<String> {
        self.kept.as_ref().map(RefCell::take).unwrap_or_default()
    }

    /// Writes lines another output kept, as they were said there.
    pub fn replay(&self, lines: Vec<String>) {
        for text in lines {
            self.emit(&text);
        }
    }

    pub fn shows(&self, level: Level) -> bool {
        level >= self.threshold
    }

    pub fn log(&self, level: Level, mark: Mark, message: &str) {
        if self.shows(level) {
            self.print(&line(mark, message, self.colors));
        }
    }

    fn print(&self, text: &str) {
        let text = if self.stamps {
            stamped(Local::now(), text)
        } else {
            text.to_string()
        };
        match &self.kept {
            Some(kept) => kept.borrow_mut().push(text),
            None => self.emit(&text),
        }
    }

    fn emit(&self, text: &str) {
        let mut board = self.board.lock().expect("held");
        if let Some(board) = board.as_mut() {
            clear(board);
        }
        if self.stderr {
            eprintln!("{text}");
        } else {
            println!("{text}");
        }
        if let Some(board) = board.as_mut() {
            draw(board, self.progress_colors);
        }
    }

    /// Starts the progress display for a run over `total` films of `bytes` together (0 where
    /// they are not counted), where a terminal shows it, and the thread that keeps it current.
    pub fn progress(&self, total: usize, bytes: u64, deadline: Option<DateTime<Local>>) {
        self.end_progress();
        if !self.draws {
            return;
        }
        *self.board.lock().expect("held") = Some(Board::new(total, bytes, deadline));
        let (board, colors) = (Arc::clone(&self.board), self.progress_colors);
        let (stop, stopped) = mpsc::channel::<()>();
        let ticking = thread::spawn(move || {
            while let Err(mpsc::RecvTimeoutError::Timeout) = stopped.recv_timeout(TICK) {
                if let Some(board) = board.lock().expect("held").as_mut() {
                    draw(board, colors);
                }
            }
        });
        *self.ticker.borrow_mut() = Some((stop, ticking));
    }

    fn end_progress(&self) {
        if let Some((stop, ticking)) = self.ticker.borrow_mut().take() {
            drop(stop);
            let _ = ticking.join();
        }
        if let Some(mut board) = self.board.lock().expect("held").take() {
            clear(&mut board);
        }
    }

    /// The film the run turns to now, at this step; the one before it counts as done.
    pub fn working_on(&self, film: &str, step: &str) {
        let mut board = self.board.lock().expect("held");
        let Some(board) = board.as_mut() else {
            return;
        };
        while !board.running.is_empty() {
            board.finish(0);
        }
        let meter = Arc::new(Meter::default());
        meter.step(step);
        board.running.push(Running {
            name: film.to_string(),
            size: 0,
            since: Local::now(),
            began: Instant::now(),
            meter,
        });
        redraw(board, self.progress_colors);
    }

    /// Whether a person watches the lines as they come: they go to a terminal, not to a log.
    pub fn watched(&self) -> bool {
        !self.stamps
    }

    /// Whether the progress display shows on the terminal, the start of each film included.
    pub fn draws(&self) -> bool {
        self.draws
    }

    /// A film of `size` bytes the run begins beside those at hand, at this step, telling how far
    /// it got through `meter`.
    pub fn begun(&self, film: &str, size: u64, step: &str, meter: Arc<Meter>) {
        let mut board = self.board.lock().expect("held");
        let Some(board) = board.as_mut() else {
            return;
        };
        let since = Local::now();
        // Above the board, where it stays: when the film started, for a look back.
        clear(board);
        eprintln!(
            "{} ▶ {film} · {} · {step}",
            since.format("%H:%M:%S"),
            show::size(size)
        );
        board.running.push(Running {
            name: film.to_string(),
            size,
            since,
            began: Instant::now(),
            meter,
        });
        draw(board, self.progress_colors);
    }

    /// A film begun beside others that is done.
    pub fn ended(&self, film: &str) {
        if let Some(board) = self.board.lock().expect("held").as_mut() {
            if let Some(at) = board
                .running
                .iter()
                .position(|running| running.name == film)
            {
                board.finish(at);
            }
            redraw(board, self.progress_colors);
        }
    }

    /// Takes the progress display away and closes the run with its summary.
    pub fn summary(&self, summary: &Summary, stopped: bool) {
        self.end_progress();
        if self.shows(Level::Info) {
            for text in closing(summary, self.started.elapsed(), stopped, self.colors) {
                self.print(&text);
            }
        }
    }
}

fn redraw(board: &mut Board, colors: bool) {
    if board.drawn.is_none_or(|at| at.elapsed() >= REDRAW) {
        draw(board, colors);
    }
}

fn draw(board: &mut Board, colors: bool) {
    let lines = board_lines(board, Instant::now(), width(), colors);
    let mut stderr = io::stderr().lock();
    let _ = write!(stderr, "{}{}", wipe(board.shown), lines.join("\n"));
    let _ = stderr.flush();
    board.shown = lines.len();
    board.drawn = Some(Instant::now());
}

fn clear(board: &mut Board) {
    if board.shown > 0 {
        let mut stderr = io::stderr().lock();
        let _ = write!(stderr, "{}", wipe(board.shown));
        let _ = stderr.flush();
        board.shown = 0;
    }
}

/// What takes `lines` lines off the terminal, the cursor standing at the end of the last of
/// them, and leaves it at the start of the first.
fn wipe(lines: usize) -> String {
    let mut text = String::from("\r\x1b[K");
    for _ in 1..lines {
        text += "\x1b[1A\x1b[K";
    }
    text
}

/// Columns of the terminal behind stderr.
fn width() -> usize {
    // SAFETY: TIOCGWINSZ only writes into the struct handed to it.
    let mut size: libc::winsize = unsafe { std::mem::zeroed() };
    let found = unsafe { libc::ioctl(libc::STDERR_FILENO, libc::TIOCGWINSZ, &mut size) } == 0;
    if found && size.ws_col > 0 {
        size.ws_col as usize
    } else {
        80
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_for_a_log_starts_with_its_time_and_an_empty_one_stays_empty() {
        let moment = DateTime::parse_from_rfc3339("2026-12-23T10:00:00.987+01:00").unwrap();

        assert_eq!(
            stamped(moment, "✓ a.mp4  unchanged"),
            "2026-12-23T10:00:00+01:00 ✓ a.mp4  unchanged"
        );
        assert_eq!(stamped(moment, ""), "");
    }

    #[test]
    fn every_mark_has_its_symbol_and_colour_and_reads_without_colour() {
        let plain: Vec<_> = [
            Mark::Healthy,
            Mark::Waiting,
            Mark::Broken,
            Mark::Changing,
            Mark::Unchecked,
            Mark::Skipped,
        ]
        .map(|mark| line(mark, "a.mp4", false))
        .into();
        assert_eq!(
            plain,
            [
                "✓ a.mp4",
                "! a.mp4",
                "✗ a.mp4",
                "→ a.mp4",
                "⚠ a.mp4",
                "· a.mp4"
            ]
        );
        assert_eq!(line(Mark::Plain, "  more", true), "  more");
        assert_eq!(line(Mark::Healthy, "a.mp4", true), "\x1b[32m✓\x1b[0m a.mp4");
        assert_eq!(
            line(Mark::Changing, "a.mp4", true),
            "\x1b[34m→\x1b[0m a.mp4"
        );
        assert_eq!(line(Mark::Broken, "a.mp4", true), "\x1b[31m✗ a.mp4\x1b[0m");
        assert_eq!(line(Mark::Waiting, "a.mp4", true), "\x1b[33m! a.mp4\x1b[0m");
        assert_eq!(line(Mark::Skipped, "a.mp4", true), "\x1b[90m· a.mp4\x1b[0m");
    }

    #[test]
    fn colour_follows_the_choice_and_auto_follows_terminal_and_no_color() {
        let set = || Some(OsString::from("1"));
        assert!(colors(Color::Auto, true, None));
        assert!(!colors(Color::Auto, false, None));
        assert!(!colors(Color::Auto, true, set()));
        assert!(colors(Color::Auto, true, Some(OsString::new())));
        assert!(colors(Color::Always, false, set()));
        assert!(!colors(Color::Never, true, None));
    }

    #[test]
    fn a_span_reads_in_the_unit_that_fits() {
        assert_eq!(span(Duration::from_millis(840)), "0.8 s");
        assert_eq!(span(Duration::from_secs(42)), "42 s");
        assert_eq!(span(Duration::from_secs(185)), "3 min 5 s");
        assert_eq!(span(Duration::from_secs(7080)), "1 h 58 min");
    }

    #[test]
    fn a_path_is_quoted_only_where_a_shell_needs_it() {
        assert_eq!(quoted("/films/a.mp4"), "/films/a.mp4");
        assert_eq!(quoted("/films/A Film.mp4"), "'/films/A Film.mp4'");
        assert_eq!(quoted("it's"), r"'it'\''s'");
    }

    fn summary(rows: &[(Mark, &str, usize)], next: Option<&str>) -> Summary {
        Summary {
            headline: "Checked 4 video files".into(),
            rows: rows
                .iter()
                .map(|&(mark, label, count)| (mark, label.to_string(), count))
                .collect(),
            next: next.map(String::from),
        }
    }

    const SECOND: Duration = Duration::from_millis(1200);

    #[test]
    fn a_summary_puts_its_rows_in_columns_and_ends_with_the_next_step() {
        let found = summary(
            &[
                (Mark::Broken, "new findings", 1),
                (Mark::Changing, "sidecars created", 12),
                (Mark::Healthy, "healthy", 11),
                (Mark::Skipped, "unchanged", 0),
            ],
            Some("reel repair /films  (1 new finding)"),
        );
        assert_eq!(
            closing(&found, SECOND, false, false),
            [
                "✓ Checked 4 video files in 1.2 s",
                "",
                "  ✗ new findings       1",
                "  → sidecars created  12",
                "  ✓ healthy           11",
                "",
                "Next: reel repair /films  (1 new finding)",
            ]
        );
        assert_eq!(
            closing(&found, SECOND, false, true),
            [
                "\x1b[32m✓\x1b[0m Checked 4 video files in 1.2 s",
                "",
                "  \x1b[31m✗ new findings       1\x1b[0m",
                "  \x1b[34m→\x1b[0m sidecars created  12",
                "  \x1b[32m✓\x1b[0m healthy           11",
                "",
                "\x1b[1mNext:\x1b[0m reel repair /films  (1 new finding)",
            ]
        );
    }

    #[test]
    fn a_run_with_nothing_to_tell_says_so_in_one_line() {
        let quiet = summary(&[(Mark::Skipped, "unchanged", 4)], None);
        assert_eq!(
            closing(&quiet, SECOND, false, false),
            ["✓ All healthy. Nothing to do."]
        );
        let done = summary(&[(Mark::Healthy, "healthy", 4)], None);
        assert_eq!(
            closing(&done, SECOND, false, false).last().unwrap(),
            "✓ All healthy. Nothing to do."
        );
    }

    #[test]
    fn a_known_finding_or_a_stop_never_ends_in_all_healthy() {
        let known = summary(&[(Mark::Broken, "known findings", 1)], None);
        assert_eq!(
            closing(&known, SECOND, false, false),
            [
                "✓ Checked 4 video files in 1.2 s",
                "",
                "  ✗ known findings  1"
            ]
        );
        let stopped = summary(&[], None);
        assert_eq!(
            closing(&stopped, SECOND, true, false),
            ["✗ Stopped after 1.2 s · Checked 4 video files"]
        );
    }

    fn film(name: &str, size: u64, step: &str, began: Instant) -> Running {
        let meter = Arc::new(Meter::default());
        meter.step(step);
        Running {
            name: name.into(),
            size,
            since: Local
                .with_ymd_and_hms(2026, 12, 23, 12, 0, 5)
                .single()
                .unwrap(),
            began,
            meter,
        }
    }

    #[test]
    fn the_board_tells_count_time_bytes_left_and_each_film_with_its_step() {
        let mut board = Board::new(4, 10_000_000_000, None);
        let started = board.started;
        board
            .running
            .push(film("Zorro.mp4", 5_000_000_000, "full check", started));
        board
            .running
            .push(film("Q.mp4", 2_000_000_000, "facts", started));
        board.running[0]
            .meter
            .read
            .store(1_000_000_000, Ordering::Relaxed);
        board.done = 1;
        board.done_bytes = 1_000_000_000;
        let now = started + Duration::from_secs(60);

        assert_eq!(
            board_lines(&board, now, 120, false),
            [
                "→ 1/4 · 1 min 0 s · 2.00 GB/10.00 GB · about 4 min 0 s left",
                "    Zorro.mp4  full check   20 %  1.00 GB/5.00 GB  since 12:00:05 · 1 min 0 s",
                "    Q.mp4      facts       since 12:00:05 · 1 min 0 s",
            ]
        );
        assert_eq!(board_lines(&board, now, 12, false)[1], "    Zorro");
    }

    #[test]
    fn films_begun_at_the_same_moment_each_get_their_row() {
        // They used to begin within one pause between two drawings, and only the first was shown.
        let mut board = Board::new(4, 0, None);
        let started = board.started;
        for name in ["a.mp4", "b.mp4", "c.mp4", "d.mp4"] {
            board.running.push(film(name, 1, "full check", started));
        }

        let lines = board_lines(&board, started, 80, false);

        assert_eq!(lines.len(), 5);
        assert!(lines[4].starts_with("    d.mp4  full check  since"));
    }

    #[test]
    fn without_bytes_the_time_left_follows_the_films_done_and_the_budget_shows() {
        let deadline = Local::now()
            .with_time(chrono::NaiveTime::from_hms_opt(2, 0, 0).unwrap())
            .single();
        let mut board = Board::new(40, 0, deadline);
        let now = board.started + Duration::from_secs(20);
        assert_eq!(
            board_lines(&board, now, 80, false),
            ["→ 0/40 · 20 s · budget ends 02:00"]
        );
        board.done = 10;
        assert_eq!(
            board_lines(&board, now, 80, false)[0],
            "→ 10/40 · 20 s · about 1 min 0 s left · budget ends 02:00"
        );
    }

    #[test]
    fn a_meter_starts_each_step_from_nothing() {
        let meter = Meter::default();
        meter.read.store(300, Ordering::Relaxed);
        meter.step("facts");
        assert_eq!(meter.bytes(), 0);
    }

    #[test]
    fn wiping_the_board_climbs_back_over_each_of_its_lines() {
        assert_eq!(wipe(1), "\r\x1b[K");
        assert_eq!(wipe(3), "\r\x1b[K\x1b[1A\x1b[K\x1b[1A\x1b[K");
    }

    #[test]
    fn the_json_of_a_summary_keeps_every_row_and_escapes_its_text() {
        let found = summary(
            &[
                (Mark::Broken, "damaged", 1),
                (Mark::Skipped, "unchanged", 0),
            ],
            None,
        );
        assert_eq!(
            found.json(&[("files", "[]".into())]),
            concat!(
                r#"{"headline":"Checked 4 video files","#,
                r#""rows":[{"mark":"broken","label":"damaged","count":1},"#,
                r#"{"mark":"skipped","label":"unchanged","count":0}],"#,
                r#""next":null,"files":[]}"#
            )
        );
        assert_eq!(json_text("a \"b\"\\\n\u{1}"), r#""a \"b\"\\\n\u0001""#);
    }

    #[test]
    fn default_shows_info_but_not_debug() {
        let output = Output::new(false, false, Color::Never);
        assert!(output.shows(Level::Info));
        assert!(!output.shows(Level::Debug));
    }

    #[test]
    fn verbose_also_shows_debug() {
        assert!(Output::new(true, false, Color::Never).shows(Level::Debug));
    }

    #[test]
    fn quiet_shows_warnings_and_errors_only() {
        let output = Output::new(false, true, Color::Never);
        assert!(!output.shows(Level::Info));
        assert!(output.shows(Level::Warning));
        assert!(output.shows(Level::Error));
    }
}

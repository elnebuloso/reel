//! `reel browser [PATH]`: how the collection stands, as a page in the browser. Served from this
//! process as long as it runs, and read-only: no request writes, starts or changes anything.

use std::borrow::Cow;
use std::collections::HashMap;
use std::fs;
use std::io::{self, IsTerminal, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use chrono::{Local, Utc};

use crate::output::{Exit, Level, Mark, Output, json_text};
use crate::sidecar::Looked;
use crate::status::Progress;
use crate::yaml::Value;
use crate::{cli, config, review, run, show, sidecar, status, undo};

/// REEL on the keys of a telephone.
pub const PORT: u16 = 7335;

/// Requests within this time share one look at the collection, so open tabs add no reading.
const FRESH: Duration = Duration::from_secs(3);

/// Runs the page is told about, newest first.
const RUNS: usize = 30;

/// More than any browser sends for a page of this kind; a film's path is at most 4 KiB, and
/// three times that percent-encoded.
const LONGEST_HEAD: usize = 32 << 10;
const PATIENCE: Duration = Duration::from_secs(10);

pub fn run(args: &cli::Browser, output: &Output) -> Exit {
    match serve(args, output) {
        Ok(exit) => exit,
        Err(why) => {
            output.log(Level::Error, Mark::Broken, &why);
            Exit::Failed
        }
    }
}

fn serve(args: &cli::Browser, output: &Output) -> Result<Exit, String> {
    let path = status::place(args.path.as_deref())?;
    // Absolute, so that a command copied from the page works in any folder.
    let path = fs::canonicalize(&path).map_err(|error| format!("{}: {error}", path.display()))?;
    config::for_path(&path)?;
    let Some(listener) = listen(args, &path)? else {
        output.log(Level::Info, Mark::Skipped, "Nothing started.");
        return Ok(Exit::Quiet);
    };
    let address = listener.local_addr().map_err(|error| error.to_string())?;
    if !args.host.is_loopback() {
        output.log(
            Level::Warning,
            Mark::Waiting,
            "everybody in the network can read the names of the video files and their findings: no password, no encryption",
        );
    }
    end_on_interruption();
    let said = format!(
        "{} on http://{} · Ctrl-C ends it",
        path.display(),
        reachable(address)
    );
    output.log(Level::Info, Mark::Healthy, &said);
    let site = Arc::new(Site {
        path,
        extensions: args.extensions.wanted.clone(),
        local_only: args.host.is_loopback(),
        seen: Mutex::new(None),
        progress: Progress::default(),
    });
    // shortcut: a thread for every connection and no limit on them; add one if the page is ever
    // meant for more than a home network.
    for stream in listener.incoming().flatten() {
        let site = Arc::clone(&site);
        // Without a thread to spare the connection is dropped, and the page asks again.
        let _ = thread::Builder::new().spawn(move || converse(stream, &site));
    }
    Ok(Exit::Quiet)
}

/// The address a browser on this machine opens: one cannot go to "every address".
fn reachable(mut address: SocketAddr) -> SocketAddr {
    if address.ip().is_unspecified() {
        address.set_ip(match address.ip() {
            IpAddr::V4(_) => Ipv4Addr::LOCALHOST.into(),
            IpAddr::V6(_) => Ipv6Addr::LOCALHOST.into(),
        });
    }
    address
}

/// Listens on the port asked for, or on the next free one if a person agrees to it; `None` if
/// they do not.
fn listen(args: &cli::Browser, path: &Path) -> Result<Option<TcpListener>, String> {
    let bind = |port| TcpListener::bind((args.host, port));
    let taken = match bind(args.port) {
        Ok(listener) => return Ok(Some(listener)),
        Err(error) if error.kind() == io::ErrorKind::AddrInUse => {
            format!("port {} is in use", args.port)
        }
        Err(error) => return Err(format!("{}:{}: {error}", args.host, args.port)),
    };
    // Held from here on, so nobody takes the port while the question stands.
    let free = (args.port..=u16::MAX)
        .skip(1)
        .find_map(|port| bind(port).ok().map(|listener| (listener, port)));
    let Some((listener, port)) = free else {
        return Err(format!("{taken}, and so is every one above it"));
    };
    if !io::stdin().is_terminal() {
        let host = match args.host {
            IpAddr::V4(Ipv4Addr::LOCALHOST) => String::new(),
            host => format!("--host {host} "),
        };
        return Err(format!(
            "{taken}. Port {port} is free: reel browser {host}--port {port} {}",
            args.extensions.before(path)
        ));
    }
    let question = format!("Port {} is in use. Use {port}?", args.port);
    let yes = review::confirm(&mut io::stdin().lock(), &question, true)
        .map_err(|error| format!("no answer: {error}"))?;
    Ok(yes.then_some(listener))
}

extern "C" fn leave(_: libc::c_int) {
    // SAFETY: `_exit` is async-signal-safe, and nothing here is left half-written.
    unsafe { libc::_exit(Exit::Quiet as libc::c_int) }
}

/// Ctrl-C is how this command ends, not how it fails.
fn end_on_interruption() {
    let handler = leave as extern "C" fn(libc::c_int) as libc::sighandler_t;
    // SAFETY: the handler only calls `_exit`.
    unsafe {
        libc::signal(libc::SIGINT, handler);
        libc::signal(libc::SIGTERM, handler);
    }
}

struct Site {
    path: PathBuf,
    extensions: Option<Vec<String>>,
    /// Listening on loopback only, so every honest request names this machine as its host.
    local_only: bool,
    seen: Mutex<Option<Seen>>,
    /// Of the look under way; 0 of 0 while there is none.
    progress: Progress,
}

/// The last look at the collection.
struct Seen {
    at: Instant,
    json: String,
    /// Every film by the name the page knows it by. Only these can be asked for.
    films: HashMap<String, PathBuf>,
}

struct Answer {
    status: &'static str,
    kind: &'static str,
    body: Cow<'static, [u8]>,
}

const JSON: &str = "application/json; charset=utf-8";

const FONT: &str = "font/woff2";

fn refusal(status: &'static str, why: &str) -> Answer {
    Answer {
        status,
        kind: JSON,
        body: format!(r#"{{"error":{}}}"#, json_text(why))
            .into_bytes()
            .into(),
    }
}

fn page(kind: &'static str, body: impl Into<Cow<'static, [u8]>>) -> Answer {
    Answer {
        status: "200 OK",
        kind,
        body: body.into(),
    }
}

/// One request and its answer; a connection that breaks or dawdles is simply over.
fn converse(mut stream: TcpStream, site: &Site) {
    let _ = stream.set_read_timeout(Some(PATIENCE));
    let _ = stream.set_write_timeout(Some(PATIENCE));
    let Some(head) = head(&mut stream) else {
        return;
    };
    let answer = site.answer(&head);
    let sent = format!(
        "HTTP/1.1 {}\r\n\
         Content-Type: {}\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\
         Cache-Control: no-store\r\n\
         X-Content-Type-Options: nosniff\r\n\
         Referrer-Policy: no-referrer\r\n\
         Content-Security-Policy: default-src 'none'; script-src 'self'; style-src 'self'; \
         img-src 'self'; font-src 'self'; connect-src 'self'; base-uri 'none'; form-action 'none'; \
         frame-ancestors 'none'\r\n\r\n",
        answer.status,
        answer.kind,
        answer.body.len()
    );
    let _ = stream
        .write_all(sent.as_bytes())
        .and_then(|()| stream.write_all(&answer.body));
}

/// The request up to the empty line; `None` for one that is too long, too slow or cut off.
fn head(stream: &mut impl Read) -> Option<String> {
    let started = Instant::now();
    let mut head = Vec::new();
    let mut piece = [0; 2048];
    while !head.windows(4).any(|end| end == b"\r\n\r\n") {
        let read = stream.read(&mut piece).ok()?;
        if read == 0 || head.len() + read > LONGEST_HEAD || started.elapsed() > PATIENCE {
            return None;
        }
        head.extend_from_slice(&piece[..read]);
    }
    String::from_utf8(head).ok()
}

impl Site {
    fn answer(&self, head: &str) -> Answer {
        let mut lines = head.split("\r\n");
        let mut first = lines.next().unwrap_or_default().split(' ');
        let (Some(method), Some(target)) = (first.next(), first.next()) else {
            return refusal("400 Bad Request", "not a request");
        };
        let host = lines
            .filter_map(|line| line.split_once(':'))
            .find(|(name, _)| name.eq_ignore_ascii_case("host"))
            .map(|(_, host)| host.trim());
        // A foreign page can point its own name at this machine and read the answers; its name
        // is what gives it away.
        if self.local_only && !host.is_some_and(names_this_machine) {
            return refusal("403 Forbidden", "asked for under a name that is not local");
        }
        if method != "GET" {
            return refusal("405 Method Not Allowed", "only GET");
        }
        let (route, query) = target.split_once('?').unwrap_or((target, ""));
        match route {
            "/" => page(
                "text/html; charset=utf-8",
                include_bytes!("browser/index.html"),
            ),
            "/style.css" => page(
                "text/css; charset=utf-8",
                include_bytes!("browser/style.css"),
            ),
            "/app.js" => page(
                "text/javascript; charset=utf-8",
                include_bytes!("browser/app.js"),
            ),
            "/logo.svg" => page("image/svg+xml", include_bytes!("../logo.svg")),
            "/font/saira-400.woff2" => page(FONT, include_bytes!("browser/font/saira-400.woff2")),
            "/font/saira-400-ext.woff2" => {
                page(FONT, include_bytes!("browser/font/saira-400-ext.woff2"))
            }
            "/font/saira-500.woff2" => page(FONT, include_bytes!("browser/font/saira-500.woff2")),
            "/font/saira-600.woff2" => page(FONT, include_bytes!("browser/font/saira-600.woff2")),
            // Answered while `/api/collection` is still looking, so without its lock.
            "/api/progress" => page(
                JSON,
                format!(
                    r#"{{"read":{},"total":{}}}"#,
                    self.progress.read.load(Ordering::Relaxed),
                    self.progress.total.load(Ordering::Relaxed)
                )
                .into_bytes(),
            ),
            "/api/collection" => match self.collection() {
                Ok(json) => page(JSON, json.into_bytes()),
                Err(why) => refusal("500 Internal Server Error", &why),
            },
            "/api/file" => self.film(query),
            _ => refusal("404 Not Found", "no such page"),
        }
    }

    /// The whole collection as JSON, looked at anew unless somebody just did.
    fn collection(&self) -> Result<String, String> {
        // Held while looking: whoever asks meanwhile waits for this look instead of starting one.
        let mut seen = self.seen.lock().expect("no look at the collection panics");
        if let Some(seen) = seen.as_ref().filter(|seen| seen.at.elapsed() < FRESH) {
            return Ok(seen.json.clone());
        }
        let fresh = self.look()?;
        let json = fresh.json.clone();
        *seen = Some(fresh);
        Ok(json)
    }

    fn look(&self) -> Result<Seen, String> {
        let config = config::for_path(&self.path)?;
        let extensions = cli::Extensions {
            wanted: self.extensions.clone(),
        };
        let standing =
            status::standing(&self.path, &extensions, &config, Utc::now(), &self.progress);
        // Or a page opened later would begin with the numbers of this look.
        self.progress.total.store(0, Ordering::Relaxed);
        self.progress.read.store(0, Ordering::Relaxed);
        let mut films = HashMap::new();
        let mut listed = Vec::with_capacity(standing.films.len());
        for film in &standing.films {
            let name = film.path.strip_prefix(&self.path).unwrap_or(&film.path);
            let name = name.display().to_string();
            let (mark, label) = film.state;
            listed.push(format!(
                r#"{{"name":{},"mark":"{}","state":{},"last":{},"size":{},"copy":{}}}"#,
                json_text(&name),
                mark.name(),
                json_text(label),
                film.last.as_deref().map_or("null".into(), json_text),
                film.size,
                film.copy
            ));
            films.insert(name, film.path.clone());
        }
        let home = config::find_root(&self.path).ok().flatten();
        let home = home.map(|root| root.join(config::FOLDER));
        let since = home.as_deref().and_then(run::running);
        let runs: Vec<_> = home
            .iter()
            .flat_map(|home| run::reports(home, RUNS))
            .map(|report| json_text(&report))
            .collect();
        let json = standing.json(
            &config,
            &[
                ("path", json_text(&self.path.display().to_string())),
                ("now", json_text(&sidecar::now())),
                ("version", json_text(env!("CARGO_PKG_VERSION"))),
                (
                    "running_since",
                    since.as_deref().map_or("null".into(), json_text),
                ),
                // Each as a text of its own: one cut short spoils only itself.
                ("runs", format!("[{}]", runs.join(","))),
                ("files", format!("[{}]", listed.join(","))),
            ],
        );
        Ok(Seen {
            at: Instant::now(),
            json,
            films,
        })
    }

    /// What the sidecar of a film holds, and the state it puts the film in.
    fn film(&self, query: &str) -> Answer {
        let asked = query
            .split('&')
            .find_map(|pair| pair.strip_prefix("path="))
            .and_then(decoded);
        let Some(asked) = asked else {
            return refusal("400 Bad Request", "no video file named");
        };
        let known = |site: &Site| {
            let seen = site.seen.lock().expect("no look at the collection panics");
            seen.as_ref()
                .and_then(|seen| seen.films.get(&asked).cloned())
        };
        // The first look may still be to come, and the film newer than the last one.
        let film = known(self).or_else(|| self.collection().ok().and_then(|_| known(self)));
        let Some(film) = film else {
            return refusal("404 Not Found", "no such video file in the collection");
        };
        let looked = sidecar::look_at(&film);
        let told = show::told(&film, &looked, &Local);
        // The state with its messages comes first and ends at the empty line; what follows there
        // in words, the page lays out itself from the sidecar.
        let state: Vec<_> = told
            .lines
            .iter()
            .take_while(|(_, text)| !text.is_empty())
            .map(|(mark, text)| {
                format!(r#"{{"mark":"{}","text":{}}}"#, mark.name(), json_text(text))
            })
            .collect();
        let next = told.next.as_deref().map_or("null".into(), json_text);
        let known = match &looked {
            Looked::Found { data, .. } => json(&without_old_bytes(data)),
            Looked::Empty { .. } => "null".into(),
        };
        page(
            JSON,
            format!(
                r#"{{"state":[{}],"next":{next},"sidecar":{known}}}"#,
                state.join(",")
            )
            .into_bytes(),
        )
    }
}

/// The sidecar without what `reel undo` writes back into a file, which can be long and tells a
/// person nothing: of a way back stays when it was laid, for what, and the original it needs.
fn without_old_bytes(data: &Value) -> Value {
    let told = ["at", "did", "original"];
    let ways = undo::ways_back(data).into_iter().map(|way| match way {
        Value::Map(mut pairs) => {
            pairs.retain(
                |(key, _)| matches!(key, Value::Str(name) if told.contains(&name.as_str())),
            );
            Value::Map(pairs)
        }
        other => other,
    });
    let ways = Value::Seq(ways.collect());
    let mut data = data.clone();
    for block in ["chapters", "repair"] {
        if let Some(mut entry) = data.get(block).cloned() {
            entry.remove("undo");
            data.set(block, entry);
        }
    }
    data.set(sidecar::UNDO, ways);
    data
}

fn json(value: &Value) -> String {
    match value {
        Value::Null => "null".into(),
        Value::Bool(value) => value.to_string(),
        Value::Int(value) => value.to_string(),
        Value::Float(value) if value.is_finite() => value.to_string(),
        // JSON has no word for these.
        Value::Float(_) => "null".into(),
        Value::Str(text) | Value::Raw(text) => json_text(text),
        Value::Seq(items) => {
            let items: Vec<_> = items.iter().map(json).collect();
            format!("[{}]", items.join(","))
        }
        Value::Map(pairs) => {
            let pairs: Vec<_> = pairs
                .iter()
                .map(|(key, value)| {
                    let key = match key {
                        Value::Str(name) => name.clone(),
                        other => other.repr(),
                    };
                    format!("{}:{}", json_text(&key), json(value))
                })
                .collect();
            format!("{{{}}}", pairs.join(","))
        }
    }
}

/// Whether a `Host` header, with or without a port, is a name only this machine goes by.
fn names_this_machine(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let (name, port) = match host.rsplit_once(':') {
        Some((name, port)) if !port.ends_with(']') => (name, port),
        _ => (host, "0"),
    };
    let name = name.trim_start_matches('[').trim_end_matches(']');
    port.parse::<u16>().is_ok()
        && (name.eq_ignore_ascii_case("localhost")
            || name.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback()))
}

/// A percent-encoded value as text; `None` where the encoding is broken.
fn decoded(text: &str) -> Option<String> {
    let mut bytes = Vec::with_capacity(text.len());
    let mut rest = text.bytes();
    while let Some(byte) = rest.next() {
        if byte != b'%' {
            bytes.push(byte);
            continue;
        }
        let digit = |byte: Option<u8>| char::from(byte?).to_digit(16);
        let (high, low) = (digit(rest.next())?, digit(rest.next())?);
        bytes.push((high * 16 + low) as u8);
    }
    String::from_utf8(bytes).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collection::tests::scratch;
    use crate::yaml;

    fn site(path: PathBuf, local_only: bool) -> Site {
        Site {
            path,
            extensions: None,
            local_only,
            seen: Mutex::new(None),
            progress: Progress::default(),
        }
    }

    fn text(answer: &Answer) -> &str {
        std::str::from_utf8(&answer.body).unwrap()
    }

    fn get(site: &Site, target: &str) -> Answer {
        site.answer(&format!(
            "GET {target} HTTP/1.1\r\nHost: localhost:7335\r\n\r\n"
        ))
    }

    #[test]
    fn only_names_of_this_machine_pass_as_host() {
        for host in [
            "localhost",
            "LOCALHOST:7335",
            "127.0.0.1:7335",
            "127.0.0.1",
            "[::1]:7335",
            "[::1]",
        ] {
            assert!(names_this_machine(host), "{host}");
        }
        for host in [
            "",
            "example.com",
            "example.com:7335",
            "localhost.example.com",
            "127.0.0.1.example.com:7335",
            "192.168.1.5:7335",
            "localhost:x",
        ] {
            assert!(!names_this_machine(host), "{host}");
        }
    }

    #[test]
    fn a_foreign_host_is_refused_on_loopback_and_taken_when_the_network_was_let_in() {
        let asked = "GET / HTTP/1.1\r\nhost: example.com\r\n\r\n";
        let folder = scratch("browser_host");
        let local = site(folder.clone(), true);
        assert_eq!(local.answer(asked).status, "403 Forbidden");
        assert_eq!(
            local.answer("GET / HTTP/1.1\r\n\r\n").status,
            "403 Forbidden"
        );
        assert_eq!(site(folder, false).answer(asked).status, "200 OK");
    }

    #[test]
    fn what_is_no_get_of_a_known_page_is_refused() {
        let site = site(scratch("browser_refused"), false);
        assert_eq!(site.answer("\r\n\r\n").status, "400 Bad Request");
        assert_eq!(
            site.answer("POST /api/collection HTTP/1.1\r\n\r\n").status,
            "405 Method Not Allowed"
        );
        assert_eq!(get(&site, "/etc/passwd").status, "404 Not Found");
        assert_eq!(get(&site, "/api/file").status, "400 Bad Request");
        assert_eq!(get(&site, "/api/file?path=%4").status, "400 Bad Request");
    }

    #[test]
    fn every_file_the_page_names_is_served_by_reel_itself() {
        let site = site(scratch("browser_files"), true);
        let (html, css) = (get(&site, "/"), get(&site, "/style.css"));
        let named: Vec<_> = [text(&html), text(&css)]
            .into_iter()
            .flat_map(|text| text.split('"'))
            .filter(|part| part.starts_with('/') || part.contains("://"))
            .collect();
        assert!(named.len() >= 7, "{named:?}");
        for file in named {
            assert_eq!(get(&site, file).status, "200 OK", "{file}");
        }
    }

    #[test]
    fn only_films_of_the_collection_can_be_asked_for() {
        let root = scratch("browser_films");
        let folder = root.join("video files");
        fs::create_dir(&folder).unwrap();
        fs::write(root.join("outside.mp4"), "").unwrap();
        fs::write(folder.join("Big Buck & Bunny ü.mp4"), "").unwrap();
        let outside = root.join("outside.mp4");
        let site = site(folder, true);

        let found = get(
            &site,
            "/api/file?path=Big%20Buck%20%26%20Bunny%20%C3%BC.mp4",
        );
        assert_eq!(found.status, "200 OK");
        assert!(text(&found).contains("not checked"), "{}", text(&found));
        assert_eq!(
            text(&get(&site, "/api/progress")),
            r#"{"read":0,"total":0}"#
        );
        for asked in ["../outside.mp4", outside.to_str().unwrap(), ""] {
            let refused = get(&site, &format!("/api/file?path={asked}"));
            assert_eq!(refused.status, "404 Not Found", "{asked}");
        }
    }

    #[test]
    fn a_sidecar_is_told_as_json_without_the_bytes_undo_writes_back() {
        let data = yaml::load(
            "reel: 1\nhealth:\n  seconds: 8.5\n  error: 'a \"b\"'\n  messages: []\n\
             chapters:\n  at: x\n  undo:\n    length: 7\nmine: .nan\n\
             undo:\n- did: repair\n  at: y\n  original: a.mp4\n  bytes:\n  - was: ff\n",
        )
        .unwrap();
        assert_eq!(
            json(&without_old_bytes(&data)),
            concat!(
                r#"{"reel":1,"health":{"seconds":8.5,"error":"a \"b\"","messages":[]},"#,
                r#""chapters":{"at":"x"},"mine":null,"undo":["#,
                r#"{"did":"chapters","at":"x"},{"did":"repair","at":"y","original":"a.mp4"}]}"#
            )
        );
    }

    #[test]
    fn a_config_with_a_mistake_is_told_instead_of_a_standing() {
        let folder = scratch("browser_config");
        fs::create_dir(folder.join(config::FOLDER)).unwrap();
        fs::write(
            folder.join(config::FOLDER).join(config::FILE),
            "chapter = 1\n",
        )
        .unwrap();
        let answer = get(&site(folder, true), "/api/collection");
        assert_eq!(answer.status, "500 Internal Server Error");
        assert!(text(&answer).contains("unknown key"), "{}", text(&answer));
    }

    #[test]
    fn a_request_cut_off_or_without_end_is_no_request() {
        let whole = "GET / HTTP/1.1\r\n\r\n";
        assert_eq!(head(&mut whole.as_bytes()).as_deref(), Some(whole));
        assert_eq!(head(&mut "GET / HTTP/1.1\r\n".as_bytes()), None);
        assert_eq!(head(&mut io::repeat(b'a')), None);
    }

    #[test]
    fn every_address_is_opened_at_loopback() {
        let opened = |address: &str| reachable(address.parse().unwrap()).to_string();
        assert_eq!(opened("0.0.0.0:7335"), "127.0.0.1:7335");
        assert_eq!(opened("[::]:7335"), "[::1]:7335");
        assert_eq!(opened("192.168.1.5:7335"), "192.168.1.5:7335");
    }
}

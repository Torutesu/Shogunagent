//! `shogun-context-watch`: the standalone, session-scoped context watcher (preview, synthetic data only).
//!
//! One Rust process: the macOS Accessibility sampler (`capture::ax_mac`), the capture session
//! (`capture::context_session`) and a sink that calls `capture.ingest` on the local server.
//!
//! ```text
//! shogun-context-watch run --store DIR --project P --port N --token-file F --bundle ID [--bundle ID …]
//!                          [--exclusions FILE]   # default DIR/exclusions.json
//! shogun-context-watch run … --replay          # read scripted screens from stdin (Linux end-to-end check)
//! shogun-context-watch pause|resume|stop --store DIR
//! shogun-context-watch revoke --store DIR --bundle ID
//! shogun-context-watch status --store DIR
//! shogun-context-watch check                   # Accessibility permission (macOS), without reading text
//! ```
//!
//! `run` prints one JSON status line per read decision (never captured text). The control file
//! (`DIR/watch-control.json`) is how `pause`, `resume`, `revoke` and `stop` reach a running
//! watcher; it is re-read every tick, and a malformed file pauses capture. The revision journal
//! (`DIR/journal-<project>.json`) holds salted hashes only. One watcher runs per store
//! (`DIR/watch.lock`), so starting another cannot reset the controls of a running one. The user's
//! capture exclusions (`exclusions.json`: apps and websites) apply on top of the built-in ones and
//! are re-read when the file changes; a damaged file refuses the start, or pauses a running watcher.

use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use shogun_core::capture::context_session::{ContextSession, Journal, PendingWrite};
use shogun_core::capture::context_watch::{Control, Frontmost, Outcome, Sampler, Sink, SinkError, WindowMeta, Watcher};
use shogun_core::capture::control::now_ms;
use shogun_core::capture::exclusion::{load_policy, try_load_policy};

/// Loop period when nothing happens; an Accessibility event ends the wait early.
const POLL: Duration = Duration::from_millis(250);

struct Args(Vec<String>);

impl Args {
    fn value(&self, name: &str) -> Option<String> {
        self.0.iter().position(|a| a == name).and_then(|i| self.0.get(i + 1).cloned())
    }
    fn values(&self, name: &str) -> Vec<String> {
        self.0.windows(2).filter(|w| w[0] == name).map(|w| w[1].clone()).collect()
    }
    fn flag(&self, name: &str) -> bool {
        self.0.iter().any(|a| a == name)
    }
}

fn valid_name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 120
        && value.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
        && value.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

fn fail(message: &str) -> ! {
    eprintln!("{message}"); // log-hygiene-ok: fixed operator messages and validated bundle ids, never captured text
    std::process::exit(2)
}

/// `capture.ingest` over the local MCP endpoint (loopback HTTP/1.1, std only: no TLS stack, so the
/// watcher builds for macOS from any host). Never logs the body or the token.
struct McpSink {
    port: u16,
    token_file: PathBuf,
}

/// The tool that stores a read; the core gates it by the user's capture controls.
const TOOL: &str = "capture.ingest";

/// Largest reply read from the local server.
const MAX_REPLY: usize = 8 << 20;

fn decode_chunked(mut body: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let line_end = body.windows(2).position(|w| w == b"\r\n")?;
        let size_text = std::str::from_utf8(&body[..line_end]).ok()?;
        let size = usize::from_str_radix(size_text.split(';').next()?.trim(), 16).ok()?;
        body = &body[line_end + 2..];
        if size == 0 {
            return Some(out);
        }
        out.extend_from_slice(body.get(..size)?);
        body = body.get(size + 2..)?;
    }
}

impl McpSink {
    fn token(&self) -> Result<String, String> {
        let token = std::fs::read_to_string(&self.token_file).map_err(|_| "Cannot read the token file.".to_string())?;
        let token = token.trim().to_string();
        if token.is_empty() || token.len() > 4096 || token.chars().any(char::is_whitespace) {
            return Err("The token file must contain one bearer token.".into());
        }
        Ok(token)
    }

    fn post(&self, body: &[u8]) -> Result<Value, String> {
        use std::io::Read;
        use std::net::{Ipv4Addr, SocketAddr, TcpStream};
        let address = SocketAddr::from((Ipv4Addr::LOCALHOST, self.port));
        let mut stream = TcpStream::connect_timeout(&address, Duration::from_secs(2))
            .map_err(|_| "The local server did not answer.".to_string())?;
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
        let head = format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\n\
             Accept: application/json\r\nMcp-Method: tools/call\r\nMcp-Name: {TOOL}\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n",
            self.port,
            self.token()?,
            body.len()
        );
        stream
            .write_all(head.as_bytes())
            .and_then(|()| stream.write_all(body))
            .map_err(|_| "The local server closed the connection.".to_string())?;
        let mut raw = Vec::new();
        stream
            .take(MAX_REPLY as u64 + 1)
            .read_to_end(&mut raw)
            .map_err(|_| "The local server did not finish its reply.".to_string())?;
        if raw.len() > MAX_REPLY {
            return Err("The server reply is too large.".into());
        }
        let split = raw.windows(4).position(|w| w == b"\r\n\r\n").ok_or("Malformed server reply.")?;
        let headers = String::from_utf8_lossy(&raw[..split]).to_ascii_lowercase();
        let status = headers.split_whitespace().nth(1).and_then(|s| s.parse::<u16>().ok()).unwrap_or(0);
        if status != 200 {
            return Err(format!("The local server answered HTTP {status}."));
        }
        let payload = &raw[split + 4..];
        let payload = if headers.contains("transfer-encoding: chunked") {
            decode_chunked(payload).ok_or("Malformed chunked reply.")?
        } else {
            payload.to_vec()
        };
        serde_json::from_slice(&payload).map_err(|_| "Unreadable server reply.".to_string())
    }
}

/// A refusal by the user's capture controls, as `shogun_mcp::capture_ingest_api` words it (that
/// crate is not linked here: the watcher build stays small). `context_capture_e2e.py` covers the
/// match against the real server.
fn refused_by_controls(message: &str) -> bool {
    message.starts_with("capture_paused:") || message.starts_with("capture_excluded:")
}

impl McpSink {
    fn store(&self, write: &PendingWrite) -> Result<(), SinkError> {
        let retry = |message: &str| SinkError::Retry(message.to_string());
        let body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {"name": TOOL, "arguments": {
                "bundle_id": write.provenance.application,
                "window_title": write.title,
                "website": write.website,
                "kind": write.kind.capture_kind(),
                "text": write.content,
                "idempotency_key": write.idempotency_key(),
            }},
        });
        let body = serde_json::to_vec(&body).map_err(|_| retry("Could not encode the write."))?;
        let reply = self.post(&body).map_err(SinkError::Retry)?;
        if reply.pointer("/error/message").and_then(Value::as_str).is_some_and(refused_by_controls) {
            return Err(SinkError::Refused);
        }
        let result = reply.get("result").ok_or_else(|| retry("The server refused the write."))?;
        if result.get("isError").and_then(Value::as_bool).unwrap_or(false) {
            return Err(retry("capture.ingest refused the write."));
        }
        // Only a receipt that names the stored event counts as saved.
        result
            .pointer("/content/0/text")
            .and_then(Value::as_str)
            .and_then(|text| serde_json::from_str::<Value>(text).ok())
            .and_then(|data| data.pointer("/result/event_id").and_then(Value::as_i64))
            .map(|_| ())
            .ok_or_else(|| retry("Unreadable capture.ingest result."))
    }
}

impl Sink for McpSink {
    fn ingest(&mut self, write: &PendingWrite) -> Result<(), SinkError> {
        self.store(write)
    }
}

/// Scripted screens, one JSON object per line on stdin. For the Linux end-to-end check.
#[derive(Default)]
struct Replay {
    screen: Value,
}

impl Replay {
    fn s(&self, key: &str) -> Option<String> {
        self.screen.get(key).and_then(Value::as_str).map(str::to_string)
    }
}

impl Sampler for Replay {
    fn trusted(&mut self) -> bool {
        self.screen.get("trusted").and_then(Value::as_bool).unwrap_or(true)
    }
    fn locked(&mut self) -> bool {
        self.screen.get("locked").and_then(Value::as_bool).unwrap_or(false)
    }
    fn frontmost(&mut self) -> Option<Frontmost> {
        Some(Frontmost { pid: 1, bundle_id: self.s("bundle")? })
    }
    fn window(&mut self, _pid: i32) -> Option<WindowMeta> {
        Some(WindowMeta {
            title: self.s("title"),
            document: self.s("document"),
            website: self.s("website"),
            standard: self.screen.get("standard").and_then(Value::as_bool).unwrap_or(true),
        })
    }
    fn read(&mut self, _pid: i32, _budget: Duration) -> Option<String> {
        self.s("text").filter(|t| !t.trim().is_empty())
    }
}

fn store_paths(store: &Path, project: Option<&str>) -> (PathBuf, PathBuf) {
    let control = store.join("watch-control.json");
    let journal = store.join(format!("journal-{}.json", project.unwrap_or("default")));
    (control, journal)
}

fn emit(outcome: &Outcome, saved: u64) {
    let mut line = serde_json::to_value(outcome).unwrap_or(Value::Null);
    if let Some(map) = line.as_object_mut() {
        map.insert("saved".into(), json!(saved));
    }
    let mut out = io::stdout().lock();
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
}

fn salt() -> String {
    use std::hash::{BuildHasher, RandomState};
    format!(
        "{:016x}{:016x}",
        RandomState::new().hash_one(now_ms()),
        RandomState::new().hash_one(std::process::id())
    )
}

fn run(args: &Args) -> io::Result<()> {
    let store = PathBuf::from(args.value("--store").unwrap_or_else(|| fail("Specify --store.")));
    let project = args.value("--project").filter(|p| valid_name(p)).unwrap_or_else(|| fail("Specify --project (letters, digits, . _ -)."));
    let port: u16 = args.value("--port").and_then(|p| p.parse().ok()).filter(|p| *p >= 1024).unwrap_or(7478);
    let token_file = PathBuf::from(args.value("--token-file").unwrap_or_else(|| fail("Specify --token-file.")));
    let bundles = args.values("--bundle");
    if bundles.is_empty() || !bundles.iter().all(|b| valid_name(b)) {
        fail("Specify at least one exact --bundle ID.");
    }
    let replay = args.flag("--replay");
    let (control_path, journal_path) = store_paths(&store, Some(&project));
    // One watcher per store: the lock is held for the life of this process and released by the OS
    // when it exits, so a crash leaves no stale lock behind.
    let lock = open_private(&store.join("watch.lock"))?;
    if lock.try_lock().is_err() {
        fail("Another watcher is running on this store. Stop it first (shogun-context-watch stop --store DIR).");
    }
    let exclusions_path = args.value("--exclusions").map_or_else(|| store.join("exclusions.json"), PathBuf::from);
    let policy = if exclusions_path.exists() {
        try_load_policy(&exclusions_path)
            .unwrap_or_else(|| fail("The capture exclusions file cannot be read. Fix or remove it, then run again."))
    } else {
        load_policy(&exclusions_path)
    };
    let journal = Journal::load(&journal_path, salt()).map_err(io::Error::other)?;
    let mut session = ContextSession::new(policy, &project, "agent:mac", journal);
    for bundle in &bundles {
        if let Err(reason) = session.grant(bundle) {
            fail(&format!("{bundle} cannot be captured ({reason:?})."));
        }
    }
    // Starting a run is the consent for this session: controls of an earlier run do not carry over.
    Control::default().save(&control_path).map_err(io::Error::other)?;
    let sink = McpSink { port, token_file };

    if replay {
        let mut watcher = Watcher::new(session, Replay::default(), sink)
            .with_control(control_path)
            .with_journal(journal_path)
            .with_exclusions(exclusions_path);
        let started = Instant::now();
        for (index, line) in io::stdin().lock().lines().enumerate() {
            let screen: Value = serde_json::from_str(&line?).unwrap_or(Value::Null);
            let event = screen.get("event").and_then(Value::as_bool).unwrap_or(true);
            let ts = screen.get("ts_ms").and_then(Value::as_i64).unwrap_or_else(now_ms);
            watcher.sampler.screen = screen;
            // Each scripted screen is 250 ms after the previous one.
            let now = started + POLL * u32::try_from(index).unwrap_or(u32::MAX);
            let outcome = watcher.tick(now, ts, event);
            emit(&outcome, watcher.saved);
            if outcome == Outcome::Stopped {
                break;
            }
        }
        return Ok(());
    }
    let result = run_mac(session, sink, control_path, journal_path, exclusions_path, &bundles);
    drop(lock);
    result
}

/// Open (creating if needed) an owner-only file.
fn open_private(path: &Path) -> io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

#[cfg(target_os = "macos")]
fn run_mac(
    session: ContextSession,
    sink: McpSink,
    control: PathBuf,
    journal: PathBuf,
    exclusions: PathBuf,
    bundles: &[String],
) -> io::Result<()> {
    use shogun_core::capture::ax_mac::MacSampler;
    if !MacSampler::is_trusted() {
        fail("Grant Accessibility to this terminal in System Settings → Privacy & Security, then run again.");
    }
    println!(
        "Reads the frontmost standard window (including drafts and possibly offscreen text) of: {}",
        bundles.join(", ")
    );
    println!("Changes are stored in the local store and readable by every client of it. Filters can miss sensitive data; use synthetic data.");
    println!("Control from another terminal: shogun-context-watch pause|resume|stop|revoke --store <dir>. Ctrl+C stops.");
    print!("Type WATCH to allow this session: ");
    io::stdout().flush()?;
    let mut answer = String::new();
    io::stdin().read_line(&mut answer)?;
    if answer.trim() != "WATCH" {
        println!("Cancelled.");
        return Ok(());
    }
    let sampler = MacSampler::new().ok_or_else(|| io::Error::other("Accessibility is unavailable."))?;
    let mut watcher = Watcher::new(session, sampler, sink)
        .with_control(control)
        .with_journal(journal)
        .with_exclusions(exclusions);
    let mut event = true;
    loop {
        let outcome = watcher.tick(Instant::now(), now_ms(), event);
        if outcome != Outcome::Idle {
            emit(&outcome, watcher.saved);
        }
        if outcome == Outcome::Stopped {
            return Ok(());
        }
        event = watcher.sampler.wait(POLL);
    }
}

#[cfg(not(target_os = "macos"))]
fn run_mac(_: ContextSession, _: McpSink, _: PathBuf, _: PathBuf, _: PathBuf, _: &[String]) -> io::Result<()> {
    fail("Live capture needs macOS. Use --replay to drive the watcher with scripted screens.")
}

fn update_control(args: &Args, change: impl FnOnce(&mut Control)) -> io::Result<()> {
    let store = PathBuf::from(args.value("--store").unwrap_or_else(|| fail("Specify --store.")));
    let (path, _) = store_paths(&store, None);
    let mut control = Control::load(&path);
    change(&mut control);
    control.save(&path).map_err(io::Error::other)?;
    println!("{}", serde_json::to_string(&control).unwrap_or_default());
    Ok(())
}

fn main() -> io::Result<()> {
    let args = Args(std::env::args().skip(1).collect());
    match args.0.first().map(String::as_str) {
        Some("run") => run(&args),
        Some("pause") => update_control(&args, |c| c.paused = true),
        Some("resume") => update_control(&args, |c| c.paused = false),
        Some("stop") => update_control(&args, |c| c.stop = true),
        Some("revoke") => {
            let bundle = args.value("--bundle").filter(|b| valid_name(b)).unwrap_or_else(|| fail("Specify --bundle."));
            update_control(&args, |c| {
                if !c.revoked.contains(&bundle) {
                    c.revoked.push(bundle);
                }
            })
        }
        Some("status") => update_control(&args, |_| {}),
        Some("check") => check(),
        _ => fail("Usage: shogun-context-watch run|pause|resume|stop|revoke|status|check (see the source header)."),
    }
}

#[cfg(target_os = "macos")]
fn check() -> io::Result<()> {
    if shogun_core::capture::ax_mac::MacSampler::is_trusted() {
        println!("Accessibility: granted");
        Ok(())
    } else {
        fail("Accessibility: not granted to this terminal.")
    }
}

#[cfg(not(target_os = "macos"))]
fn check() -> io::Result<()> {
    fail("Accessibility exists only on macOS.")
}

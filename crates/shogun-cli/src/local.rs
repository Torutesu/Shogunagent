//! The user's own local server: `shogun demo`, `start`, `stop`, `status`, `connect`, `disconnect`, `access`,
//! `records`, `forget`, `mcp` and `hook` ([`crate::hook`]).
//!
//! One encrypted store under `~/.shogunagent`, one `shogun-api` on loopback, one token per
//! connected client so every write says who made it. Nothing here calls a model, opens an account
//! or leaves the machine.
//!
//! **Who holds the port.** A token goes only to the server this module started. The server holds
//! an advisory lock on `server.lock` for as long as it lives (the locked file is its stdin, so the
//! kernel drops the lock when the process ends, however it ends), and the port is recorded only
//! after that process answered. Lock free means not running; the recorded port is then ignored.
//! A launcher that dies in between leaves `starting`, from which the next one takes the port.
//!
//! **After an update** the running server is replaced: `build` says which file it was started from,
//! and the same path with another size or time is a new version.

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{BufRead, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use shogun_core::search_index_compact::{FreeSpace, VolumeFreeSpace};
use shogun_mcp::memory_api::Tool;
use shogun_mcp::toolsets::Toolsets;

use crate::http;

pub const VERBS: &[&str] = &["demo", "start", "stop", "status", "connect", "disconnect", "access", "records", "forget", "mcp", "hook"];
/// Clients `connect` can set up, each with its own token (its writes carry its name).
pub const CONNECTABLE: &[&str] = &["claude-code", "codex", "cursor", "claude-desktop"];
/// Every token in the store: the connectable clients, any other MCP client, and this CLI.
const CLIENTS: &[&str] = &["claude-code", "codex", "cursor", "claude-desktop", "other", "cli"];
const PRINCIPAL: &str = "local";
/// The operator's credential: `shogun access`, `records` and `forget` use it, never a client.
const ADMIN_TOKEN: &str = "admin.token";
/// Tried first, so the address stays the same between starts; any free port when it is taken.
const PREFERRED_PORT: u16 = 7465;
const START_TIMEOUT: Duration = Duration::from_secs(20);
/// How long another process gets to record the port of the server it started.
const LAUNCHER_GRACE: Duration = Duration::from_secs(1);
/// Largest JSON-RPC message the stdio bridge forwards.
const MAX_MESSAGE: u64 = 8 * 1024 * 1024;

pub(crate) type Outcome<T> = Result<T, String>;

pub fn run(args: &[String]) -> ExitCode {
    let result = match parse(args) {
        Ok(verb) => match verb {
            Verb::Demo => demo(),
            Verb::Start => start(),
            Verb::Stop => stop(),
            Verb::Status => status(),
            Verb::Connect { client, print, auto } => connect(client, print, auto),
            Verb::Disconnect { client } => disconnect(client),
            Verb::Access(change) => access(change),
            Verb::Records(asked) => records(&asked),
            Verb::Forget { asked, yes } => forget(&asked, yes),
            Verb::Mcp { client, tools } => mcp(client, &tools),
            // A hook never fails the turn it runs in: whatever goes wrong, the prompt goes on.
            Verb::Hook(client) => {
                crate::hook::run(&client);
                Ok(())
            }
        },
        Err(why) => {
            eprintln!("error: {why}");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(why) => {
            eprintln!("error: {why}");
            ExitCode::from(1)
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Verb {
    Demo,
    Start,
    Stop,
    Status,
    Connect { client: &'static str, print: bool, auto: bool },
    Disconnect { client: &'static str },
    /// `None` lists what each client may read; writers `None` lifts the client's limit.
    Access(Option<(&'static str, Option<Vec<&'static str>>)>),
    /// What is stored: the body of `/v1/records/list`.
    Records(Value),
    Forget { asked: Value, yes: bool },
    Mcp { client: &'static str, tools: Toolsets },
    Hook(String),
}

/// Clients whose reads can be limited: every token but the user's own command line.
fn limitable() -> &'static [&'static str] {
    CLIENTS.split_last().map_or(&[], |(_, rest)| rest)
}

fn known(name: &str, among: &'static [&'static str]) -> Outcome<&'static str> {
    among
        .iter()
        .copied()
        .find(|client| *client == name)
        .ok_or_else(|| format!("unknown client `{name}` (expected {})", among.join(", ")))
}

/// What a client lists unless its entry says otherwise: the core set and the hand-offs the
/// handshake's guide names. A client sends every listed definition with every model request
/// (Codex: 45 KB for all of them); the others stay callable by name.
fn listed_by_default() -> Toolsets {
    match std::env::var_os(shogun_mcp::toolsets::ENV_VAR) {
        Some(_) => Toolsets::from_env(),
        None => Toolsets::parse(Some("core,handoff")).0,
    }
}

fn parse(args: &[String]) -> Outcome<Verb> {
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    match words.as_slice() {
        ["demo"] => Ok(Verb::Demo),
        ["start"] => Ok(Verb::Start),
        ["stop"] => Ok(Verb::Stop),
        ["status"] => Ok(Verb::Status),
        ["connect", name, flags @ ..] => {
            let client = known(name, CONNECTABLE)?;
            let auto = flags.contains(&"--auto");
            if let Some(other) = flags.iter().find(|flag| !matches!(**flag, "--auto" | "--print")) {
                return Err(format!("unknown flag `{other}` (expected --auto or --print)"));
            }
            if auto && crate::hook::title(client).is_none() {
                return Err("--auto works with claude-code and codex only".into());
            }
            Ok(Verb::Connect { client, print: flags.contains(&"--print"), auto })
        }
        ["disconnect", name] => Ok(Verb::Disconnect { client: known(name, CONNECTABLE)? }),
        ["connect" | "disconnect"] => Err(format!("which client? {}", CONNECTABLE.join(", "))),
        ["access"] => Ok(Verb::Access(None)),
        ["access", name, readable] => {
            let client = known(name, limitable())?;
            let writers = match *readable {
                "all" => None,
                "own" => Some(Vec::new()),
                list => Some(list.split(',').map(|writer| known(writer, CLIENTS)).collect::<Outcome<Vec<_>>>()?),
            };
            Ok(Verb::Access(Some((client, writers))))
        }
        ["access", ..] => Err("expected `shogun access`, or `shogun access <client> own | all | <client>,<client>`".into()),
        ["records", rest @ ..] => Ok(Verb::Records(selection(rest, now_ms())?)),
        ["forget", rest @ ..] => {
            let picks: Vec<&str> = rest.iter().copied().filter(|word| *word != "--yes").collect();
            if picks.is_empty() {
                return Err("forget what? Give record ids from `shogun records`, or --last, --by or --app".into());
            }
            if picks.contains(&"--limit") {
                return Err("--limit only shortens the list of `shogun records`; forget takes everything it selects".into());
            }
            Ok(Verb::Forget { asked: selection(&picks, now_ms())?, yes: picks.len() < rest.len() })
        }
        // Never a usage error: exit 2 from a hook would block the user's prompt.
        ["hook", rest @ ..] => Ok(Verb::Hook(rest.first().copied().unwrap_or_default().to_string())),
        ["mcp", flags @ ..] => {
            let (mut client, mut tools) = ("other", None);
            for flag in flags.chunks(2) {
                match flag {
                    ["--client", name] => client = known(name, CLIENTS)?,
                    ["--toolset", list] => match Toolsets::parse(Some(list)) {
                        (_, unknown) if unknown > 0 || list.trim().is_empty() => {
                            return Err(format!("--toolset must be core, full or group ids ({})", shogun_mcp::toolsets::known_ids()))
                        }
                        (chosen, _) => tools = Some(chosen),
                    },
                    _ => return Err("expected `shogun mcp [--client <name>] [--toolset core|full|<groups>]`".into()),
                }
            }
            Ok(Verb::Mcp { client, tools: tools.unwrap_or_else(listed_by_default) })
        }
        [verb, ..] => Err(format!("unexpected arguments after `{verb}` (see `shogun help`)")),
        [] => Err("missing command".into()),
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|since| i64::try_from(since.as_millis()).ok())
        .unwrap_or(0)
}

/// `90m`, `2h`, `3d` in milliseconds.
fn span_ms(text: &str) -> Option<i64> {
    let unit = match text.chars().last()? {
        'm' => 60_000,
        'h' => 3_600_000,
        'd' => 86_400_000,
        _ => return None,
    };
    text[..text.len() - 1].parse::<i64>().ok().filter(|n| *n > 0)?.checked_mul(unit)
}

/// `[<id>…] [--last 2h] [--older-than 90d] [--by <client>] [--app <name>] [--limit N]` as a `/v1/records` body.
fn selection(words: &[&str], now: i64) -> Outcome<Value> {
    let mut asked = json!({ "principal": PRINCIPAL });
    let mut ids: Vec<i64> = Vec::new();
    let mut words = words.iter();
    while let Some(word) = words.next() {
        if let Some(id) = word.parse::<i64>().ok().filter(|id| *id > 0) {
            ids.push(id);
            continue;
        }
        if !matches!(*word, "--last" | "--older-than" | "--by" | "--app" | "--limit") {
            return Err(format!("`{word}` is neither a record id nor one of --last, --older-than, --by, --app, --limit"));
        }
        let value = words.next().filter(|value| !value.starts_with("--")).ok_or_else(|| format!("{word} needs a value"))?;
        let ago = || {
            let span = span_ms(value).ok_or_else(|| format!("{word} takes minutes, hours or days: 90m, 2h, 3d"))?;
            Ok::<_, String>(json!(now.saturating_sub(span)))
        };
        let (key, value) = match *word {
            "--last" => ("from_ms", ago()?),
            "--older-than" => ("to_ms", ago()?),
            "--by" => ("writer", json!(if value.contains(':') { *value } else { known(value, CLIENTS)? })),
            "--app" => ("app", json!(value)),
            _ => ("limit", json!(value.parse::<u64>().ok().filter(|n| (1..=200).contains(n)).ok_or("--limit takes 1 to 200")?)),
        };
        asked[key] = value;
    }
    if !ids.is_empty() {
        asked["ids"] = json!(ids);
    }
    Ok(asked)
}

/// The store's folder: `SHOGUN_HOME`, else `~/.shogunagent`.
fn home_dir() -> Outcome<PathBuf> {
    if let Some(dir) = std::env::var_os("SHOGUN_HOME").filter(|d| !d.is_empty()) {
        let dir = PathBuf::from(dir);
        return if dir.is_absolute() { Ok(dir) } else { Err("SHOGUN_HOME must be an absolute path".into()) };
    }
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(|h| PathBuf::from(h).join(".shogunagent"))
        .ok_or_else(|| "HOME is not set; set SHOGUN_HOME to the folder for your store".into())
}

/// One local store and the server that runs on it.
pub(crate) struct Store {
    dir: PathBuf,
    /// Whether the server outlives the terminal that started it. The demo's does not: Ctrl+C
    /// ends both.
    detached: bool,
    /// When whoever waits for this gives up (the hook, which holds up the user's prompt).
    until: Option<Instant>,
}

const SEARCH_SETTINGS: [&str; 3] = ["ORT_DYLIB_PATH", "SHOGUN_EMBED_MODEL", "SHOGUN_MODELS_DIR"];

impl Store {
    pub(crate) fn home() -> Outcome<Self> {
        Ok(Self { dir: home_dir()?, detached: true, until: None })
    }

    /// The store, for a caller that gives up after `limit`.
    pub(crate) fn home_within(limit: Duration) -> Outcome<Self> {
        Ok(Self { until: Some(Instant::now() + limit), ..Self::home()? })
    }

    /// `limit` from now, or when the caller gives up.
    fn deadline(&self, limit: Duration) -> Instant {
        let at = Instant::now() + limit;
        self.until.map_or(at, |until| until.min(at))
    }

    fn read(&self, name: &str) -> Option<String> {
        std::fs::read_to_string(self.path(name)).ok().map(|text| text.trim().to_string())
    }

    pub(crate) fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    /// Refuse a store whose key is gone, rather than take it for none.
    fn key_kept(&self) -> Outcome<()> {
        if !self.path("db.key").exists() && self.path("principals").exists() {
            return Err(format!(
                "{} holds a store but its db.key is missing. Restore the original key file; a new key cannot open it",
                self.dir.display()
            ));
        }
        Ok(())
    }

    /// Create the folder, the store key and the tokens that are missing. An existing key is never
    /// replaced: without it the store cannot be opened again.
    fn initialize(&self) -> Outcome<()> {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.dir)
            .map_err(|e| format!("cannot create {}: {}", self.dir.display(), e.kind()))?;
        owner_only(&self.dir)?;
        self.key_kept()?;
        for name in ["db.key", ADMIN_TOKEN].map(String::from).into_iter().chain(CLIENTS.iter().map(|c| token_file(c))) {
            let path = self.path(&name);
            if !path.exists() {
                create_secret(&path)?;
            }
            self.secret(&name)?;
        }
        Ok(())
    }

    /// Where the search model and its runtime are, for a server an agent starts: it does not have
    /// the variables of the shell that set them. The last values given are kept with the store; an
    /// empty value forgets one.
    fn search_settings(&self, given: impl Fn(&str) -> Option<String>) -> Outcome<Vec<(String, String)>> {
        let path = self.path("search.json");
        let kept: BTreeMap<String, String> =
            std::fs::read_to_string(&path).ok().and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default();
        let mut now = kept.clone();
        now.retain(|name, _| SEARCH_SETTINGS.contains(&name.as_str()));
        for name in SEARCH_SETTINGS {
            match given(name) {
                Some(value) if value.trim().is_empty() => drop(now.remove(name)),
                Some(value) => drop(now.insert(name.to_string(), value)),
                None => {}
            }
        }
        if now != kept {
            write_private(&path, &serde_json::to_string(&now).map_err(|e| e.to_string())?)?;
        }
        Ok(now.into_iter().collect())
    }

    fn secret(&self, name: &str) -> Outcome<String> {
        let path = self.path(name);
        owner_only(&path)?;
        let text = std::fs::read_to_string(&path).map_err(|e| format!("cannot read {}: {}", path.display(), e.kind()))?;
        let secret = text.trim();
        if secret.len() != 64 || !secret.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!("{} is not a valid key file. Restore the original", path.display()));
        }
        Ok(secret.to_string())
    }

    /// The lock file, opened, and whether this call took the lock (nobody runs a server).
    fn lock(&self) -> Outcome<(File, bool)> {
        let path = self.path("server.lock");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&path)
            .map_err(|e| format!("cannot open {}: {}", path.display(), e.kind()))?;
        match file.try_lock() {
            Ok(()) => Ok((file, true)),
            Err(TryLockError::WouldBlock) => Ok((file, false)),
            Err(TryLockError::Error(e)) => Err(format!("cannot lock {}: {}", path.display(), e.kind())),
        }
    }

    /// The port of the running server; `None` when none runs or it is still starting.
    fn port(&self) -> Option<u16> {
        if !self.path("server.lock").is_file() || self.lock().ok()?.1 {
            return None;
        }
        self.read("port")?.parse().ok().filter(|port| *port != 0)
    }

    /// The port of a server whose launcher ended before recording it, once that server answers.
    fn adopt(&self) -> Option<u16> {
        let port: u16 = self.read("starting")?.parse().ok()?;
        http::request_within(port, "GET", "/v1/status", None, None, &[], Duration::from_secs(1)).ok().filter(|r| r.status != 0)?;
        // Ours is still alive, so the port is its own: it ends when it cannot have it.
        if self.lock().ok()?.1 {
            return None;
        }
        write_private(&self.path("port"), &port.to_string()).ok()?;
        Some(port)
    }

    /// The port of the server, started when it is not running.
    pub(crate) fn ensure_running(&self) -> Outcome<u16> {
        self.initialize()?;
        let asked = Instant::now();
        let deadline = self.deadline(START_TIMEOUT);
        let mut replaced: Option<u32> = None;
        loop {
            let (lock, free) = self.lock()?;
            if free {
                return self.spawn(lock);
            }
            drop(lock);
            // Read in the order opposite to `spawn`'s writes, so they are of one server.
            let pid = self.pid();
            let build = self.read("build");
            if let Some(port) = self.port() {
                if !outdated(build.as_deref(), &server_binary().map(|b| build_of(&b)).unwrap_or_default()) {
                    return Ok(port);
                }
                // Updated since it started. Told once; the loop starts the new one when it is gone.
                if pid.is_some() && pid != replaced {
                    replaced = pid;
                    pid.map(terminate);
                }
            } else if asked.elapsed() > LAUNCHER_GRACE {
                // Another client is starting it right now, or was and is gone.
                if let Some(port) = self.adopt() {
                    return Ok(port);
                }
            }
            if Instant::now() > deadline {
                return Err(format!(
                    "the server did not finish starting. Run `shogun stop`, then try again. See {}",
                    self.path("server.log").display()
                ));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn spawn(&self, lock: File) -> Outcome<u16> {
        // The process id too: after a restart of the machine it may be anyone's.
        for name in ["port", "starting", "build", "pid"] {
            let _ = std::fs::remove_file(self.path(name));
        }
        let binary = server_binary()?;
        let build = build_of(&binary);
        let port = free_port()?;
        let log = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(self.path("server.log"))
            .map_err(|e| format!("cannot write the server log: {}", e.kind()))?;
        let log_too = log.try_clone().map_err(|e| e.to_string())?;
        let mut tokens = Vec::new();
        for client in CLIENTS {
            tokens.push(format!("{PRINCIPAL}:{}:{client}", self.secret(&token_file(client))?));
        }
        let mut command = Command::new(&binary);
        command
            .arg("--multi")
            .arg(self.path("principals"))
            .args(["--key-provider", "env"])
            .current_dir(&self.dir)
            .env_remove("SHOGUN_API_TOKEN")
            .env_remove("SHOGUN_DB_KEY")
            .env("SHOGUN_API_PORT", port.to_string())
            .env("SHOGUN_PRINCIPAL_TOKENS", tokens.join(","))
            .env("SHOGUN_ADMIN_TOKEN", self.secret(ADMIN_TOKEN)?)
            .env("SHOGUN_DB_KEY_LOCAL", self.secret("db.key")?)
            .envs(self.search_settings(|name| std::env::var(name).ok())?)
            .stdin(Stdio::from(lock))
            .stdout(log)
            .stderr(log_too);
        if self.detached {
            // Its own process group: Ctrl+C in the client that started it does not end it.
            command.process_group(0);
        }
        let mut child = command.spawn().map_err(|e| format!("cannot start {}: {}", binary.display(), e.kind()))?;
        write_private(&self.path("starting"), &port.to_string())?;
        write_private(&self.path("pid"), &child.id().to_string())?;
        write_private(&self.path("build"), &build)?;
        let deadline = self.deadline(START_TIMEOUT);
        loop {
            if let Ok(Some(_)) = child.try_wait() {
                return Err(format!("the server stopped while starting. See {}", self.path("server.log").display()));
            }
            if http::request(port, "GET", "/v1/status", None, None).is_ok_and(|r| r.status != 0) {
                break;
            }
            if Instant::now() > deadline {
                if self.until.is_none() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
                // Otherwise it goes on starting, for the next call.
                return Err(format!("the server did not answer. See {}", self.path("server.log").display()));
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        // Another process that took the port first would answer too, but then ours has ended.
        std::thread::sleep(Duration::from_millis(25));
        if let Ok(Some(_)) = child.try_wait() {
            return Err("another program took the server's port. Try again".into());
        }
        write_private(&self.path("port"), &port.to_string())?;
        let _ = std::fs::remove_file(self.path("starting"));
        Ok(port)
    }

    fn pid(&self) -> Option<u32> {
        self.read("pid")?.parse().ok().filter(|pid| *pid > 1)
    }

    /// Stop the server; `false` when none was running.
    fn stop(&self) -> Outcome<bool> {
        if !self.path("server.lock").is_file() {
            return Ok(false);
        }
        // Another `shogun` holds the lock for an instant when it looks; a server keeps it.
        for _ in 0..4 {
            if self.lock()?.1 {
                return Ok(false);
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let pid = self.pid().ok_or("the running server's process id is not recorded")?;
        if !terminate(pid) {
            return Err(format!("cannot stop process {pid}"));
        }
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            // Held while the file goes, so it is never the one of a server started since.
            let held = self.lock()?;
            if held.1 {
                let _ = std::fs::remove_file(self.path("pid"));
                return Ok(true);
            }
            if self.pid().is_some_and(|now| now != pid) {
                eprintln!("A connected client has started it again already. Close the client first to keep it stopped.");
                return Ok(true);
            }
            if Instant::now() > deadline {
                return Err(format!("process {pid} is still shutting down"));
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    pub(crate) fn call(&self, port: u16, client: &str, path: &str, body: &Value) -> Outcome<Value> {
        let token = self.secret(&token_file(client))?;
        let limit = self.deadline(http::read_timeout_for(path)).saturating_duration_since(Instant::now());
        if limit.is_zero() {
            return Err("the local server is slow; gave up".into());
        }
        let reply = http::request_within(port, "POST", path, Some(&token), Some(&body.to_string()), &[], limit)
            .map_err(|e| format!("cannot reach the local server: {}", e.kind()))?;
        let value: Value = serde_json::from_str(&reply.body).unwrap_or(Value::Null);
        if reply.status != 200 {
            return Err(format!("{path} answered HTTP {} {}", reply.status, value["error"]));
        }
        Ok(value)
    }
}

/// Ask a process to end.
fn terminate(pid: u32) -> bool {
    Command::new("kill").arg(pid.to_string()).stderr(Stdio::null()).status().is_ok_and(|status| status.success())
}

/// Which file a server is started from: its size, its time and its path.
fn build_of(binary: &Path) -> String {
    let info = std::fs::metadata(binary).ok();
    let time = info.as_ref().and_then(|i| i.modified().ok()).and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
    format!("{} {} {}", info.map_or(0, |i| i.len()), time.map_or(0, |t| t.as_nanos()), binary.display())
}

/// Whether the server started from `running` was replaced on disk by `now`. Another path is another
/// installation, used in turn with this one: not newer, and no reason to restart.
fn outdated(running: Option<&str>, now: &str) -> bool {
    let path = |build: &str| build.splitn(3, ' ').nth(2).map(str::to_string);
    match running {
        Some(running) => running != now && path(running) == path(now) && !now.starts_with("0 "),
        // Started by a version that did not record it.
        None => !now.is_empty(),
    }
}

fn token_file(client: &str) -> String {
    format!("{client}.token")
}

fn owner_only(path: &Path) -> Outcome<()> {
    let info = std::fs::symlink_metadata(path).map_err(|e| format!("cannot read {}: {}", path.display(), e.kind()))?;
    if info.file_type().is_symlink() || info.permissions().mode() & 0o077 != 0 {
        return Err(format!("{} must be readable by you alone (chmod go-rwx) and not a link", path.display()));
    }
    Ok(())
}

fn create_secret(path: &Path) -> Outcome<()> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|_| "the system random source is not available".to_string())?;
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    // Written aside and linked into place, so a key file is whole or absent, and never replaced.
    let aside = path.with_extension(format!("new-{}", std::process::id()));
    let failed = |e: std::io::Error| format!("cannot write {}: {}", path.display(), e.kind());
    let mut file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&aside).map_err(failed)?;
    let written = file.write_all(format!("{hex}\n").as_bytes()).and_then(|()| file.sync_all());
    let placed = written.and_then(|()| std::fs::hard_link(&aside, path));
    let _ = std::fs::remove_file(&aside);
    match placed {
        // Another client initialized the store at the same moment: its key is the key.
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        other => other.map_err(failed),
    }
}

/// Replace a small file in one step.
pub(crate) fn write_private(path: &Path, text: &str) -> Outcome<()> {
    write_with_mode(path, text, 0o600)
}

fn write_with_mode(path: &Path, text: &str, mode: u32) -> Outcome<()> {
    let aside = path.with_extension(format!("tmp-{}", std::process::id()));
    let result = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(mode)
        .open(&aside)
        .and_then(|mut file| file.write_all(text.as_bytes()).and_then(|()| file.sync_all()))
        .and_then(|()| std::fs::rename(&aside, path));
    result.map_err(|e| format!("cannot write {}: {}", path.display(), e.kind()))
}

fn server_binary() -> Outcome<PathBuf> {
    if let Some(path) = std::env::var_os("SHOGUN_API_BIN").filter(|p| !p.is_empty()) {
        return PathBuf::from(&path).canonicalize().map_err(|e| format!("SHOGUN_API_BIN: {}", e.kind()));
    }
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    // Linux says so when an update replaced the file of this running process.
    let exe = exe.to_str().and_then(|path| path.strip_suffix(" (deleted)")).map_or(exe.clone(), PathBuf::from);
    let exe = exe.canonicalize().map_err(|e| format!("cannot find {}: {}", exe.display(), e.kind()))?;
    let beside = exe.with_file_name("shogun-api");
    if beside.is_file() {
        return Ok(beside);
    }
    Err(format!(
        "shogun-api is not beside this command ({}). Install both, or build it: cargo build --release -p shogun-core \
         --features daemon-server --bin shogun-api",
        beside.display()
    ))
}

fn free_port() -> Outcome<u16> {
    std::net::TcpListener::bind(("127.0.0.1", PREFERRED_PORT))
        .or_else(|_| std::net::TcpListener::bind(("127.0.0.1", 0)))
        .and_then(|listener| listener.local_addr())
        .map(|addr| addr.port())
        .map_err(|e| format!("no free local port: {}", e.kind()))
}

/// The local server's port and this CLI's token, for the plain commands: started when the user has
/// a local store and it is not running. `None` without a store; none is created here.
pub fn existing() -> Option<Outcome<(u16, String)>> {
    let store = Store::home().ok()?;
    if !store.path("db.key").is_file() {
        return None;
    }
    Some(store.ensure_running().and_then(|port| Ok((port, store.secret(&token_file("cli"))?))))
}

/// `offered` when it is this store's operator token (it is never sent to a server it is not for).
pub fn operator_token(offered: Option<String>) -> Option<String> {
    let own = Store::home().ok()?.secret(ADMIN_TOKEN).ok()?;
    offered.filter(|token| *token == own)
}

/// What to do when an operator's command had no token.
pub fn operator_hint() -> String {
    let path = home_dir().map_or_else(|_| "~/.shogunagent".into(), |dir| dir.display().to_string()) + "/" + ADMIN_TOKEN;
    format!("This decides as you, the owner, so it needs the operator token. Set it for this one command:\n  SHOGUN_ADMIN_TOKEN=\"$(cat {})\" shogun …", shell_quote(&path))
}

/// How the user can type this command: `shogun` when PATH finds this one, else its full path.
fn typed() -> String {
    let Ok(exe) = std::env::current_exe() else { return "shogun".into() };
    let real = |path: &Path| path.canonicalize().ok();
    let found = std::env::var_os("PATH")
        .and_then(|path| std::env::split_paths(&path).map(|dir| dir.join("shogun")).find(|file| file.is_file()));
    if found.is_some_and(|found| real(&found) == real(&exe)) { "shogun".into() } else { shell_quote(&exe.to_string_lossy()) }
}

fn start() -> Outcome<()> {
    let store = Store::home()?;
    let port = store.ensure_running()?;
    println!("Running at http://127.0.0.1:{port} (this machine only)");
    println!("Encrypted store: {}. Back up db.key: nothing else opens it.", store.dir.display());
    println!("\nNext: {} connect {}", typed(), CONNECTABLE.join(" | "));
    Ok(())
}

fn stop() -> Outcome<()> {
    let store = Store::home()?;
    println!("{}", if store.stop()? { "Stopped. Your store is kept." } else { "Not running." });
    Ok(())
}

// --- status ----------------------------------------------------------------------------------

/// What there is and whether it works, without starting or changing anything.
fn status() -> Outcome<()> {
    let store = Store::home()?;
    store.key_kept()?;
    if !store.path("db.key").is_file() {
        println!("No store yet in {}. `{} connect <client>` makes one.", store.dir.display(), typed());
        return Ok(());
    }
    let port = store.port();
    match port {
        Some(port) => println!("Server   running at http://127.0.0.1:{port} (this machine only)"),
        None => println!("Server   not running. It starts by itself when a connected client or a command needs it"),
    }
    let saved = |client: Option<&str>| -> Outcome<Option<String>> {
        let Some(port) = port else { return Ok(None) };
        let mut asked = json!({ "principal": PRINCIPAL, "limit": 1 });
        if let Some(client) = client {
            asked["writer"] = json!(client);
        }
        let reply = operator_post(&store, port, "/v1/records/list", &asked.to_string())?;
        let found: Value = serde_json::from_str(&reply.body).unwrap_or(Value::Null);
        if reply.status != 200 {
            return Err("the running server did not say what is stored. Run `shogun stop`, then `shogun start`".into());
        }
        Ok(Some(saved_line(&found, now_ms())))
    };
    println!("Store    {} (encrypted)", store.dir.display());
    if let Some(all) = saved(None)? {
        println!("         {all}");
    }
    if let Some(short) = VolumeFreeSpace::for_db(store.path("db.key")).available_bytes().and_then(low_space) {
        println!("         {short}");
    }
    println!();
    for client in CONNECTABLE {
        let mut about = connection(client).to_string();
        if let Some(own) = saved(Some(client))? {
            about = format!("{about:<40}{own}");
        }
        println!("{client:<16}{about}");
    }
    Ok(())
}

/// Below this much free space, a write may soon be refused.
const LOW_SPACE_MIB: u64 = 100;

fn low_space(free: u64) -> Option<String> {
    let mib = free / (1 << 20);
    (mib < LOW_SPACE_MIB).then(|| format!("disk almost full: {mib} MB free. When it is full, nothing new is saved; what is stored stays"))
}

fn saved_line(found: &Value, now: i64) -> String {
    match found["total"].as_u64().unwrap_or(0) {
        0 => "nothing saved".into(),
        total => {
            let last = found["records"][0]["ts"].as_i64().map(|ts| format!(", newest {}", age(now.saturating_sub(ts))));
            format!("{}{}", counted(total, "record"), last.unwrap_or_default())
        }
    }
}

/// Whether a client's own settings name this server, as far as they can be read.
fn connection(client: &str) -> &'static str {
    let text = |path: Outcome<PathBuf>| path.ok().and_then(|path| std::fs::read_to_string(path).ok());
    let named = text(client_settings(client)).and_then(|settings| server_command(client, &settings));
    // Moved or removed since: the client cannot start it. A bare name is the client's PATH to search.
    if named.as_deref().is_some_and(|command| command.starts_with('/') && !Path::new(command).is_file()) {
        return "broken: `shogun` moved, connect again";
    }
    let listed = named.is_some();
    let auto = crate::hook::title(client).is_some()
        && text(hook_settings(client)).is_some_and(|settings| crate::hook::without_hooks(Some(&settings)).is_ok_and(|rest| rest.is_some()));
    match (listed, auto) {
        (true, true) => "connected, automatic context on",
        (true, false) => "connected",
        (false, true) => "automatic context on, tools missing",
        (false, false) => "not connected",
    }
}

/// Where a client keeps the servers it knows.
fn client_settings(client: &str) -> Outcome<PathBuf> {
    match client {
        "codex" => Ok(hook_settings(client)?.with_file_name("config.toml")),
        // Beside `~/.claude`, but inside a folder the user chose.
        "claude-code" if std::env::var_os("CLAUDE_CONFIG_DIR").is_none_or(|dir| dir.is_empty()) => {
            Ok(PathBuf::from(std::env::var_os("HOME").filter(|h| !h.is_empty()).ok_or("HOME is not set")?).join(".claude.json"))
        }
        "claude-code" => Ok(hook_settings(client)?.with_file_name(".claude.json")),
        _ => config_file(client),
    }
}

/// The command a client's settings start this server with; empty when it is there but not readable.
fn server_command(client: &str, settings: &str) -> Option<String> {
    if client == "codex" {
        let mut lines = settings.lines().map(str::trim).skip_while(|line| *line != "[mcp_servers.shogunagent]");
        lines.next()?;
        let command = lines
            .take_while(|line| !line.starts_with('['))
            .find_map(|line| line.strip_prefix("command")?.trim_start().strip_prefix('=').map(str::trim));
        // A TOML string without escapes reads the same as a JSON one.
        return Some(command.and_then(|text| serde_json::from_str(text).ok()).unwrap_or_default());
    }
    let settings = serde_json::from_str::<Value>(settings).ok()?;
    let entry = settings["mcpServers"]["shogunagent"].as_object()?;
    Some(entry.get("command").and_then(Value::as_str).unwrap_or_default().to_string())
}

// --- access ----------------------------------------------------------------------------------

/// Show what each client may read, after `change` when there is one.
fn access(change: Option<(&'static str, Option<Vec<&'static str>>)>) -> Outcome<()> {
    let store = Store::home()?;
    let port = store.ensure_running()?;
    let unreachable = |e: std::io::Error| format!("cannot reach the local server: {}", e.kind());
    let reply = match &change {
        None => http::request(port, "GET", "/v1/acl", Some(&store.secret(&token_file("cli"))?), None).map_err(unreachable)?,
        Some((client, writers)) => {
            let writers = writers.as_ref().map_or_else(|| json!("all"), |writers| json!(writers));
            let body = json!({ "principal": PRINCIPAL, "agent": client, "writers": writers }).to_string();
            operator_post(&store, port, "/v1/acl/limit", &body)?
        }
    };
    let value: Value = serde_json::from_str(&reply.body).unwrap_or(Value::Null);
    // A server from before this command knows neither the operator's token nor the limits. Saying
    // "everything" for it would be right today and wrong after a downgrade, so it says so instead.
    if matches!(reply.status, 401 | 403 | 404) || (reply.status == 200 && !value["read_limits"].is_array()) {
        return Err("the running server is from an older version. Run `shogun stop`, then this command again".into());
    }
    if reply.status != 200 {
        return Err(format!("the server answered HTTP {} {}", reply.status, value["error"]));
    }
    for line in access_lines(&value["read_limits"]) {
        println!("{line}");
    }
    println!("\nThis limits what a client reads through ShogunAgent, from its next call on. It is not a sandbox: a program");
    println!("that can run commands or read files as you can still use `shogun` or the files in the store's folder.");
    Ok(())
}

fn access_lines(limits: &Value) -> Vec<String> {
    let rows = limits.as_array().cloned().unwrap_or_default();
    limitable()
        .iter()
        .map(|client| {
            let agent = format!("agent:{client}");
            let readable = match rows.iter().find(|row| row["agent"] == agent.as_str()) {
                None => "everything".to_string(),
                Some(row) => {
                    let others: Vec<&str> = row["writers"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .filter(|writer| *writer != agent)
                        .map(|writer| writer.strip_prefix("agent:").unwrap_or(writer))
                        .collect();
                    if others.is_empty() {
                        "only what it saved".to_string()
                    } else {
                        format!("what it saved, and what {} saved", others.join(", "))
                    }
                }
            };
            format!("{client:<16}reads {readable}")
        })
        .collect()
}

// --- records ---------------------------------------------------------------------------------

/// Ask the local server as its operator. The operator never creates a store, and a new one has no
/// file until a client first uses it, so that first use is made here.
fn operator_post(store: &Store, port: u16, path: &str, body: &str) -> Outcome<http::HttpResponse> {
    let unreachable = |e: std::io::Error| format!("cannot reach the local server: {}", e.kind());
    let admin = store.secret(ADMIN_TOKEN)?;
    let reply = http::request(port, "POST", path, Some(&admin), Some(body)).map_err(unreachable)?;
    if reply.status != 404 || !reply.body.contains("principal_not_found") {
        return Ok(reply);
    }
    http::request(port, "GET", "/v1/acl", Some(&store.secret(&token_file("cli"))?), None).map_err(unreachable)?;
    http::request(port, "POST", path, Some(&admin), Some(body)).map_err(unreachable)
}

fn as_operator(store: &Store, path: &str, body: &Value) -> Outcome<Value> {
    let port = store.ensure_running()?;
    let reply = operator_post(store, port, path, &body.to_string())?;
    let value: Value = serde_json::from_str(&reply.body).unwrap_or(Value::Null);
    match reply.status {
        200 => Ok(value),
        401 | 403 | 404 => Err("the running server is from an older version. Run `shogun stop`, then this command again".into()),
        status => Err(format!("the server answered HTTP {status}: {}", value["message"].as_str().unwrap_or("no reason given"))),
    }
}

fn records(asked: &Value) -> Outcome<()> {
    let found = as_operator(&Store::home()?, "/v1/records/list", asked)?;
    let whole = asked["ids"].is_array();
    let page = found["records"].as_array().cloned().unwrap_or_default();
    for record in &page {
        println!("{}", record_line(record, now_ms(), if whole { usize::MAX } else { 100 }));
    }
    let total = found["total"].as_u64().unwrap_or(0);
    match total {
        0 => println!("No records match."),
        _ if whole => {}
        _ => println!("\n{} of {total}, newest first. `shogun records <id>` shows one whole, `shogun forget <id>` removes it.", page.len()),
    }
    Ok(())
}

/// One record on one line. Its text came from screens and other programs, so nothing in it may
/// drive the terminal.
fn record_line(record: &Value, now: i64, width: usize) -> String {
    let plain = |text: &str| -> String {
        let hidden = |c: char| c.is_control() || matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
        let spaced: String = text.chars().map(|c| if hidden(c) { ' ' } else { c }).collect();
        spaced.split_whitespace().collect::<Vec<_>>().join(" ")
    };
    let field = |key: &str| record[key].as_str().map(plain).filter(|text| !text.is_empty());
    let text = field("text").unwrap_or_default();
    let mut shown: String = text.chars().take(width).collect();
    if shown.len() < text.len() || record["truncated"] == true {
        shown.push('…');
    }
    let writer = field("writer").map_or_else(|| "you".into(), |w| w.strip_prefix("agent:").map_or(w.clone(), String::from));
    // `agent` is every client's source; the writer already says which.
    let place = field("app").or_else(|| field("source").filter(|source| source != "agent"));
    let place = place.map(|place| format!(", {place}")).unwrap_or_default();
    let age = age(now.saturating_sub(record["ts"].as_i64().unwrap_or(now)));
    format!("{:>6}  {age:<8}  {writer}{place}: {shown}", record["id"].as_i64().unwrap_or(0))
}

fn age(ms: i64) -> String {
    match ms / 60_000 {
        ..=0 => "now".into(),
        minutes @ 1..=59 => format!("{minutes}m ago"),
        minutes @ 60..=1439 => format!("{}h ago", minutes / 60),
        minutes => format!("{}d ago", minutes / 1440),
    }
}

fn forget(asked: &Value, yes: bool) -> Outcome<()> {
    let store = Store::home()?;
    let mut preview = asked.clone();
    preview["limit"] = json!(5);
    let found = as_operator(&store, "/v1/records/list", &preview)?;
    let total = found["total"].as_u64().unwrap_or(0);
    if total == 0 {
        println!("No records match. Nothing was removed.");
        return Ok(());
    }
    let page = found["records"].as_array().cloned().unwrap_or_default();
    for record in &page {
        println!("{}", record_line(record, now_ms(), 100));
    }
    let more = total.saturating_sub(page.len() as u64);
    if more > 0 {
        println!("        and {more} more");
    }
    if !yes {
        use std::io::IsTerminal;
        if !std::io::stdin().is_terminal() {
            return Err(format!("nothing was removed. Add --yes to remove {}", counted(total, "record")));
        }
        print!("\nRemove {} for good, with what was derived only from them? [y/N] ", counted(total, "record"));
        std::io::stdout().flush().map_err(|e| e.to_string())?;
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer).map_err(|e| e.to_string())?;
        if !matches!(answer.trim(), "y" | "Y" | "yes") {
            println!("Nothing was removed.");
            return Ok(());
        }
    }
    // In parts, so whatever else uses the store waits for one part at most.
    let (mut done, mut kept) = (json!({}), 0);
    loop {
        let part = as_operator(&store, "/v1/records/forget", asked).map_err(|why| match done["records"].as_u64() {
            Some(n) if n > 0 => format!("{} removed, then: {why}. The same command goes on from there", counted(n, "record")),
            _ => why,
        })?;
        for (key, _) in REMOVED {
            done[key] = json!(done[key].as_u64().unwrap_or(0) + part[key].as_u64().unwrap_or(0));
        }
        kept += part["kept_edited"].as_u64().unwrap_or(0);
        if part["remaining"].as_u64().unwrap_or(0) == 0 || part["records"].as_u64().unwrap_or(0) == 0 {
            break;
        }
        // A short pause lets whoever is waiting for the store go first.
        std::thread::sleep(Duration::from_millis(20));
        let gone = done["records"].as_u64().unwrap_or(0);
        if gone.is_multiple_of(2_000) {
            eprintln!("{gone} of {total} removed");
        }
    }
    println!("{}", forgotten_line(&done));
    if kept > 0 {
        println!("Kept {} from those records that you had edited or pinned (`shogun state delete` removes such an entry).", counted(kept, "entry"));
    }
    println!("Not affected: notes and commitments entered directly, exports, backups, and what a client already sent to its model.");
    Ok(())
}

fn counted(n: u64, what: &str) -> String {
    let plural = match (n, what) {
        (1, one) => one.to_string(),
        (_, "person") => "people".into(),
        (_, "summary") => "summaries".into(),
        (_, "entry") => "entries".into(),
        (_, one) => format!("{one}s"),
    };
    format!("{n} {plural}")
}

/// What a deletion counts, and the word for one of each.
const REMOVED: [(&str, &str); 6] = [
    ("records", "record"), ("people", "person"), ("projects", "project"),
    ("commitments", "commitment"), ("open_loops", "open loop"), ("summaries", "summary"),
];

fn forgotten_line(done: &Value) -> String {
    let parts: Vec<String> = REMOVED
        .iter()
        .filter_map(|(key, what)| done[*key].as_u64().filter(|n| *n > 0 || *key == "records").map(|n| counted(n, what)))
        .collect();
    format!("Removed {}.", parts.join(", "))
}

// --- connect ---------------------------------------------------------------------------------

/// The command a client runs: this binary, plus the store folder when it is not the default.
fn client_entry(client: &str) -> Outcome<(String, Vec<String>, Option<String>)> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let exe = exe.to_str().ok_or("the path of this command is not valid text")?.to_string();
    let custom = std::env::var("SHOGUN_HOME").ok().filter(|d| !d.is_empty());
    Ok((exe, ["mcp", "--client", client].map(String::from).to_vec(), custom))
}

fn shell_quote(word: &str) -> String {
    let plain = !word.is_empty() && word.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_./=:@".contains(&b));
    if plain { word.to_string() } else { format!("'{}'", word.replace('\'', r"'\''")) }
}

/// The client's own command that adds the server, for the clients that have one.
fn add_command(client: &str, exe: &str, args: &[String], home: Option<&str>) -> Option<Vec<String>> {
    let mut words: Vec<String> = match client {
        "claude-code" => ["claude", "mcp", "add", "--scope", "user", "shogunagent"].map(String::from).to_vec(),
        "codex" => ["codex", "mcp", "add", "shogunagent"].map(String::from).to_vec(),
        _ => return None,
    };
    if let Some(home) = home {
        words.extend(["--env".into(), format!("SHOGUN_HOME={home}")]);
    }
    words.push("--".into());
    words.push(exe.into());
    words.extend(args.iter().cloned());
    Some(words)
}

fn json_entry(exe: &str, args: &[String], home: Option<&str>) -> Value {
    let mut entry = json!({ "command": exe, "args": args });
    if let Some(home) = home {
        entry["env"] = json!({ "SHOGUN_HOME": home });
    }
    entry
}

fn config_file(client: &str) -> Outcome<PathBuf> {
    let home = PathBuf::from(std::env::var_os("HOME").filter(|h| !h.is_empty()).ok_or("HOME is not set")?);
    Ok(match client {
        "cursor" => home.join(".cursor/mcp.json"),
        _ if cfg!(target_os = "macos") => home.join("Library/Application Support/Claude/claude_desktop_config.json"),
        _ => home.join(".config/Claude/claude_desktop_config.json"),
    })
}

/// `current` with the server added; every other setting stays. `None`: already there as wanted.
fn merged_config(current: Option<&str>, entry: &Value) -> Outcome<Option<String>> {
    let mut config: Value = match current.map(str::trim).filter(|text| !text.is_empty()) {
        Some(text) => serde_json::from_str(text).map_err(|_| "is not valid JSON; fix it first (nothing was changed)")?,
        None => json!({}),
    };
    let servers = config
        .as_object_mut()
        .ok_or("is not a JSON object (nothing was changed)")?
        .entry("mcpServers")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or("has an unexpected `mcpServers` (nothing was changed)")?;
    if servers.get("shogunagent") == Some(entry) {
        return Ok(None);
    }
    servers.insert("shogunagent".into(), entry.clone());
    serde_json::to_string_pretty(&config).map(|text| Some(text + "\n")).map_err(|e| e.to_string())
}

fn read_config(path: &Path) -> Outcome<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("cannot read {}: {}", path.display(), e.kind())),
    }
}

/// Apply `change` to a client's JSON settings. The previous file is kept beside it.
fn change_config(path: &Path, change: impl Fn(Option<&str>) -> Outcome<Option<String>>) -> Outcome<()> {
    let current = read_config(path)?;
    let Some(text) = change(current.as_deref()).map_err(|why| format!("{} {why}", path.display()))? else {
        println!("Nothing to change in {}", path.display());
        return Ok(());
    };
    if let Some(dir) = path.parent() {
        if !dir.exists() {
            println!("Note: {} did not exist. Is the client installed on this machine?", dir.display());
        }
        std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {}", dir.display(), e.kind()))?;
    }
    if let Some(current) = &current {
        // The first one is the user's own; a later one would hold our entry.
        let backup = path.with_extension("json.before-shogun");
        if !backup.exists() {
            write_private(&backup, current)?;
            println!("Previous settings kept in {}", backup.display());
        }
    }
    // Through a link (dotfiles), so the link stays a link, and as readable as it was.
    let mode = std::fs::metadata(path).map_or(0o600, |info| info.permissions().mode() & 0o777);
    write_with_mode(&path.canonicalize().unwrap_or_else(|_| path.to_path_buf()), &text, mode)?;
    println!("Changed {}", path.display());
    Ok(())
}

/// The client's user settings, where hooks live.
fn hook_settings(client: &str) -> Outcome<PathBuf> {
    let (variable, folder, file) = match client {
        "codex" => ("CODEX_HOME", ".codex", "hooks.json"),
        _ => ("CLAUDE_CONFIG_DIR", ".claude", "settings.json"),
    };
    let dir = std::env::var_os(variable)
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").filter(|h| !h.is_empty()).map(|h| PathBuf::from(h).join(folder)))
        .ok_or("HOME is not set")?;
    Ok(dir.join(file))
}

fn connect(client: &str, print: bool, auto: bool) -> Outcome<()> {
    let (exe, args, home) = client_entry(client)?;
    let command = add_command(client, &exe, &args, home.as_deref());
    let hook = crate::hook::command_line(client, &shell_quote(&exe), home.as_deref().map(shell_quote).as_deref());
    if print {
        match command {
            Some(words) => println!("{}", words.iter().map(|w| shell_quote(w)).collect::<Vec<_>>().join(" ")),
            None => {
                let entry = json!({ "mcpServers": { "shogunagent": json_entry(&exe, &args, home.as_deref()) } });
                println!("{}", serde_json::to_string_pretty(&entry).map_err(|e| e.to_string())?);
            }
        }
        if auto {
            println!("\n# {}\n{}", hook_settings(client)?.display(), crate::hook::with_hooks(None, &hook)?.unwrap_or_default());
        }
        return Ok(());
    }
    Store::home()?.ensure_running()?;
    let again = format!("{} connect {client}{}", typed(), if auto { " --auto" } else { "" });
    // First: they work without the client's own command.
    if auto {
        change_config(&hook_settings(client)?, |current| crate::hook::with_hooks(current, &hook))?;
    }
    if let Some(words) = command {
        // An earlier entry may name a moved binary or another store, and a client may refuse a name
        // it has. Nothing to remove is fine.
        if let Some(remove) = remove_command(client) {
            let _ = Command::new(remove[0]).args(&remove[1..]).stdout(Stdio::null()).stderr(Stdio::null()).status();
        }
        let shown = words.iter().map(|w| shell_quote(w)).collect::<Vec<_>>().join(" ");
        println!("Running: {shown}");
        let part = if auto { "Automatic context is on, but the tools are not connected: " } else { "" };
        match Command::new(&words[0]).args(&words[1..]).status() {
            Ok(status) if status.success() => {}
            Ok(_) => return Err(format!("{part}{} did not accept it (see above). Then run `{again}` again", words[0])),
            Err(_) => {
                return Err(format!("{part}`{}` is not installed or not on PATH. Fix that, then run `{again}` again", words[0]))
            }
        }
    } else {
        let entry = json_entry(&exe, &args, home.as_deref());
        change_config(&config_file(client)?, |current| merged_config(current, &entry))?;
    }
    if let Some(agent) = crate::hook::title(client).filter(|_| auto) {
        println!("\nAutomatic context is on for every {agent} session on this machine:");
        println!("  - your prompts and {agent}'s final answers are saved to your local encrypted store;");
        println!("  - what the store holds about a prompt is added to it, and so sent to your model provider.");
        if client == "codex" {
            println!("One more step: start `codex` and trust the 2 new hooks when it asks. Until then it does not run them.");
            println!("Codex hands their text to its model as developer instructions, marked by us as data.");
        }
    }
    println!("\nRestart {client}, then ask it: \"What does ShogunAgent know about my work?\"");
    println!("It can read and add to your local store. What it reads goes to its own model provider.");
    println!("Undo: {} disconnect {client}", typed());
    Ok(())
}

/// `current` without the server; `None` when it is not there.
fn config_without(current: Option<&str>) -> Outcome<Option<String>> {
    let Some(text) = current.filter(|text| !text.trim().is_empty()) else { return Ok(None) };
    let mut config: Value = serde_json::from_str(text).map_err(|_| "is not valid JSON; fix it first (nothing was changed)")?;
    if config["mcpServers"].as_object_mut().and_then(|servers| servers.remove("shogunagent")).is_none() {
        return Ok(None);
    }
    serde_json::to_string_pretty(&config).map(|text| Some(text + "\n")).map_err(|e| e.to_string())
}

/// The client's own command that removes the server.
fn remove_command(client: &str) -> Option<&'static [&'static str]> {
    match client {
        "claude-code" => Some(&["claude", "mcp", "remove", "--scope", "user", "shogunagent"]),
        "codex" => Some(&["codex", "mcp", "remove", "shogunagent"]),
        _ => None,
    }
}

/// Undo [`connect`]. The store stays.
fn disconnect(client: &str) -> Outcome<()> {
    let own = remove_command(client);
    if crate::hook::title(client).is_some() {
        change_config(&hook_settings(client)?, crate::hook::without_hooks)?;
    }
    match own {
        Some(words) => {
            println!("Running: {}", words.join(" "));
            let done = Command::new(words[0]).args(&words[1..]).status().is_ok_and(|status| status.success());
            if !done {
                return Err(format!("{} did not remove it (`{} mcp list` shows what is there)", words[0], words[0]));
            }
        }
        None => change_config(&config_file(client)?, config_without)?,
    }
    println!("Disconnected {client}. Your store is kept.");
    Ok(())
}

// --- mcp -------------------------------------------------------------------------------------

fn rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

/// The reply to one line from the client; `None` for a notification.
fn forward(line: &str, mut send: impl FnMut(&str, Option<&str>, &str) -> Outcome<http::HttpResponse>) -> Option<Value> {
    let Ok(message) = serde_json::from_str::<Value>(line) else {
        return Some(rpc_error(Value::Null, -32700, "Invalid JSON."));
    };
    let Some(method) = message.get("method").and_then(Value::as_str).filter(|_| message["jsonrpc"] == "2.0") else {
        return Some(rpc_error(message.get("id").cloned().unwrap_or(Value::Null), -32600, "Expected one JSON-RPC 2.0 request."));
    };
    let id = message.get("id").cloned();
    let tool = message["params"]["name"].as_str().filter(|_| method == "tools/call");
    let mut reply = send(method, tool, line);
    // The server ended before it answered. It may have done the work already, so only what cannot
    // happen twice is sent again.
    let repeats = tool.is_none() || message["params"]["arguments"]["idempotency_key"].is_string();
    if repeats && reply.as_ref().is_ok_and(|reply| reply.status == 0) {
        reply = send(method, tool, line);
    }
    let id = id?;
    Some(match reply {
        Err(why) => rpc_error(id, -32000, &why),
        Ok(reply) => match serde_json::from_str::<Value>(&reply.body) {
            Ok(value) if value.get("result").is_some() || value.get("error").is_some_and(Value::is_object) => value,
            _ if reply.status == 0 => rpc_error(id, -32000, "ShogunAgent stopped before it answered, so this may or may not have been done. It starts again with the next call."),
            _ => rpc_error(id, -32000, &format!("ShogunAgent answered HTTP {}. Run `shogun stop`, then `shogun start`.", reply.status)),
        },
    })
}

/// Leave only the tools of `tools` in a `tools/list` reply; any other reply is untouched.
fn keep_listed(reply: &mut Value, tools: &Toolsets) {
    if let Some(Value::Array(listed)) = reply.pointer_mut("/result/tools") {
        listed.retain(|tool| tool["name"].as_str().and_then(Tool::from_wire).is_some_and(|tool| tools.lists(tool)));
    }
}

/// The next line from the client; `None` at the end. A line that cannot be used is skipped whole
/// and says why, so one bad message does not end the connection.
fn next_message(input: &mut impl BufRead, max: u64) -> std::io::Result<Option<Result<String, &'static str>>> {
    let mut line = Vec::new();
    if input.by_ref().take(max + 1).read_until(b'\n', &mut line)? == 0 {
        return Ok(None);
    }
    if line.len() as u64 > max {
        while !line.ends_with(b"\n") {
            line.clear();
            if input.by_ref().take(max).read_until(b'\n', &mut line)? == 0 {
                break;
            }
        }
        return Ok(Some(Err("The message is over 8 MiB.")));
    }
    Ok(Some(String::from_utf8(line).map_err(|_| "Invalid JSON: the message is not UTF-8.")))
}

/// The stdio MCP server a client runs: every message goes to the local server under the client's
/// own token. The server is started when it is not running, so a client works after a reboot.
fn mcp(client: &str, tools: &Toolsets) -> Outcome<()> {
    let store = Store::home()?;
    store.ensure_running()?;
    let mut input = std::io::stdin().lock();
    let mut output = std::io::stdout().lock();
    loop {
        let line = match next_message(&mut input, MAX_MESSAGE).map_err(|e| format!("cannot read from the client: {}", e.kind()))? {
            None => return Ok(()),
            Some(Ok(line)) => line,
            Some(Err(why)) => {
                if writeln!(output, "{}", rpc_error(Value::Null, -32700, why)).and_then(|()| output.flush()).is_err() {
                    return Ok(());
                }
                continue;
            }
        };
        if line.trim().is_empty() {
            continue;
        }
        let reply = forward(line.trim(), |method, tool, body| {
            use std::io::ErrorKind::{BrokenPipe, ConnectionRefused, ConnectionReset};
            let token = store.secret(&token_file(client))?;
            let mut headers = vec![("Accept", "application/json"), ("Mcp-Method", method)];
            headers.extend(tool.map(|tool| ("Mcp-Name", tool)));
            let give_up = Instant::now() + Duration::from_secs(5);
            loop {
                let port = store.ensure_running()?;
                match http::request_with(port, "POST", "/mcp", Some(&token), Some(body), &headers) {
                    // Nothing was sent: the server is ending, and the next one takes over.
                    Err(e) if e.kind() == ConnectionRefused && Instant::now() < give_up => std::thread::sleep(Duration::from_millis(50)),
                    Err(e) if matches!(e.kind(), ConnectionReset | BrokenPipe) => {
                        return Ok(http::HttpResponse { status: 0, body: String::new() })
                    }
                    done => return done.map_err(|e| format!("Cannot reach the local ShogunAgent server ({}).", e.kind())),
                }
            }
        });
        if let Some(mut reply) = reply {
            keep_listed(&mut reply, tools);
            if writeln!(output, "{reply}").and_then(|()| output.flush()).is_err() {
                return Ok(()); // The client is gone.
            }
        }
    }
}

// --- demo ------------------------------------------------------------------------------------

/// A throwaway store: the server is stopped and the folder deleted when the demo ends. Ctrl+C ends
/// both processes at once and leaves the folder to the next demo ([`sweep`]).
struct Throwaway(Store);

/// Delete what an interrupted demo of this user left: folders of that name over an hour old.
fn sweep(temp: &Path, own: &Path) {
    use std::os::unix::fs::MetadataExt;
    let Ok(uid) = std::fs::symlink_metadata(own).map(|info| info.uid()) else { return };
    for entry in std::fs::read_dir(temp).into_iter().flatten().flatten() {
        let ours = entry.file_name().to_str().and_then(|name| name.strip_prefix("shogun-demo-"))
            .is_some_and(|rest| rest.len() == 12 && rest.bytes().all(|b| b.is_ascii_hexdigit()));
        let Ok(info) = std::fs::symlink_metadata(entry.path()) else { continue };
        let old = info.modified().ok().and_then(|at| at.elapsed().ok()).is_some_and(|age| age > Duration::from_secs(3_600));
        if ours && old && info.is_dir() && info.uid() == uid {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

impl Drop for Throwaway {
    fn drop(&mut self) {
        let _ = self.0.stop();
        let _ = std::fs::remove_dir_all(&self.0.dir);
    }
}

struct Style {
    on: bool,
}

impl Style {
    fn paint(&self, code: &str, text: &str) -> String {
        if self.on { format!("\x1b[{code}m{text}\x1b[0m") } else { text.to_string() }
    }
    fn bold(&self, text: &str) -> String {
        self.paint("1", text)
    }
    fn dim(&self, text: &str) -> String {
        self.paint("2", text)
    }
    fn good(&self, text: &str) -> String {
        self.paint("1;32", text)
    }
    fn bad(&self, text: &str) -> String {
        self.paint("1;31", text)
    }
}

/// (who saves it, when, title, text): the last one saved is the old brief, opened again.
const STORY: &[(&str, &str, i64, &str, &str)] = &[
    ("claude-code", "Mon", 1_780_304_400_000, "Kestrel brief", "Project Kestrel\nDeadline: June 18\nSubmission format: PDF\nReviewer: Mira"),
    ("cursor", "Tue", 1_780_390_800_000, "Mail from Mira", "The Kestrel deadline moved from June 18 to June 24."),
    ("cursor", "Wed", 1_780_477_200_000, "Old copy of the brief", "Project Kestrel\nOld copy, opened again\nDeadline: June 18"),
];

fn demo() -> Outcome<()> {
    let mut suffix = [0u8; 6];
    getrandom::fill(&mut suffix).map_err(|_| "the system random source is not available".to_string())?;
    let suffix: String = suffix.iter().map(|b| format!("{b:02x}")).collect();
    let demo = Throwaway(Store { dir: std::env::temp_dir().join(format!("shogun-demo-{suffix}")), detached: false, until: None });
    let store = &demo.0;
    use std::io::IsTerminal;
    let s = Style { on: std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none() };

    println!("{}", s.bold("Three agents, one project, one changed deadline."));
    println!("{}\n", s.dim("Synthetic data in a throwaway encrypted store. No account, no model call."));
    let port = store.ensure_running()?;
    sweep(&std::env::temp_dir(), &store.dir);
    for (index, (client, day, ts, title, text)) in STORY.iter().enumerate() {
        store.call(port, client, "/v1/memory/ingest", &json!({
            "source": client, "actor": format!("agent:{client}"), "thread_key": format!("kestrel-{index}"),
            "namespace": "world", "idempotency_key": format!("demo-{index}"),
            "events": [{ "content": text, "title": title, "ts_ms": ts }],
        }))?;
        // log-hygiene-ok: the demo's own synthetic story
        println!("  {}  {:<12} saves  {}: {}", s.dim(day), client, title, text.replace('\n', " / "));
    }

    println!("\n  {}  {:<12} asks   \"When is the Kestrel deadline?\"  {}", s.dim("Thu"), "codex", s.dim("(new session, no history)"));
    let asked = Instant::now();
    let recall = store.call(port, "codex", "/v1/memory/recall", &json!({ "query": "When is the Kestrel deadline?", "budget_tokens": 2000 }))?;
    let took = asked.elapsed().as_millis();
    let result = &recall["result"];
    let revision = result["revisions"]
        .as_array()
        .and_then(|all| all.iter().find(|r| r["attribute"] == "deadline" && r["status"] == "changed"))
        .ok_or("the demo did not get the answer it expected; please report this")?;
    let (now, was) = (&revision["current"], &revision["superseded"][0]);
    let text = |v: &Value| v.as_str().unwrap_or_default().to_string();
    println!("\n  Newest document says   {}  {}", s.bad(&text(&was["value"])), s.dim("the old copy, saved last"));
    println!("  ShogunAgent answers    {}  {}", s.good(&text(&now["value"])), s.dim(&format!("in {took} ms")));
    println!("    because  \"{}\" (event {})", text(&now["quote"]), now["event_id"]);
    println!("    replaced {} (event {}), kept and marked outdated", text(&was["value"]), was["event_id"]);

    println!("\n{}", s.dim("The throwaway store is deleted now. To keep one for your own agents:"));
    println!("  {}", s.bold(&format!("{} connect claude-code --auto", typed())));
    println!("  {}", s.bold(&format!("{} connect codex --auto", typed())));
    Ok(())
}

#[cfg(test)]
#[path = "local_tests.rs"]
mod tests;

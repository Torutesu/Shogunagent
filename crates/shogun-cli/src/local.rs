//! The user's own local server: `shogun demo`, `start`, `stop`, `connect`, `disconnect`, `access`,
//! `mcp` and `hook` ([`crate::hook`]).
//!
//! One encrypted store under `~/.shogunagent`, one `shogun-api` on loopback, one token per
//! connected client so every write says who made it. Nothing here calls a model, opens an account
//! or leaves the machine.
//!
//! **Who holds the port.** A token goes only to the server this module started. The server holds
//! an advisory lock on `server.lock` for as long as it lives (the locked file is its stdin, so the
//! kernel drops the lock when the process ends, however it ends), and the port is recorded only
//! after that process answered. Lock free means not running; the recorded port is then ignored.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::{BufRead, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::http;

pub const VERBS: &[&str] = &["demo", "start", "stop", "connect", "disconnect", "access", "mcp", "hook"];
/// Clients `connect` can set up, each with its own token (its writes carry its name).
pub const CONNECTABLE: &[&str] = &["claude-code", "codex", "cursor", "claude-desktop"];
/// Every token in the store: the connectable clients, any other MCP client, and this CLI.
const CLIENTS: &[&str] = &["claude-code", "codex", "cursor", "claude-desktop", "other", "cli"];
const PRINCIPAL: &str = "local";
/// The operator's credential: only `shogun access` uses it, never a client.
const ADMIN_TOKEN: &str = "admin.token";
/// Tried first, so the address stays the same between starts; any free port when it is taken.
const PREFERRED_PORT: u16 = 7465;
const START_TIMEOUT: Duration = Duration::from_secs(20);
/// Largest JSON-RPC message the stdio bridge forwards.
const MAX_MESSAGE: u64 = 8 * 1024 * 1024;

pub(crate) type Outcome<T> = Result<T, String>;

pub fn run(args: &[String]) -> ExitCode {
    let result = match parse(args) {
        Ok(verb) => match verb {
            Verb::Demo => demo(),
            Verb::Start => start(),
            Verb::Stop => stop(),
            Verb::Connect { client, print, auto } => connect(client, print, auto),
            Verb::Disconnect { client } => disconnect(client),
            Verb::Access(change) => access(change),
            Verb::Mcp { client } => mcp(client),
            // A hook never fails the turn it runs in: whatever goes wrong, the prompt goes on.
            Verb::Hook => {
                crate::hook::run();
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
    Connect { client: &'static str, print: bool, auto: bool },
    Disconnect { client: &'static str },
    /// `None` lists what each client may read; writers `None` lifts the client's limit.
    Access(Option<(&'static str, Option<Vec<&'static str>>)>),
    Mcp { client: &'static str },
    Hook,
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

fn parse(args: &[String]) -> Outcome<Verb> {
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    match words.as_slice() {
        ["demo"] => Ok(Verb::Demo),
        ["start"] => Ok(Verb::Start),
        ["stop"] => Ok(Verb::Stop),
        ["connect", name, flags @ ..] => {
            let client = known(name, CONNECTABLE)?;
            let auto = flags.contains(&"--auto");
            if let Some(other) = flags.iter().find(|flag| !matches!(**flag, "--auto" | "--print")) {
                return Err(format!("unknown flag `{other}` (expected --auto or --print)"));
            }
            if auto && client != "claude-code" {
                return Err("--auto works with claude-code only".into());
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
        // Never a usage error: exit 2 from a hook would block the user's prompt.
        ["hook", ..] => Ok(Verb::Hook),
        ["mcp"] => Ok(Verb::Mcp { client: "other" }),
        ["mcp", "--client", name] => Ok(Verb::Mcp { client: known(name, CLIENTS)? }),
        [verb, ..] => Err(format!("unexpected arguments after `{verb}` (see `shogun help`)")),
        [] => Err("missing command".into()),
    }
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
}

impl Store {
    pub(crate) fn home() -> Outcome<Self> {
        Ok(Self { dir: home_dir()?, detached: true })
    }

    pub(crate) fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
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
        if !self.path("db.key").exists() && self.path("principals").exists() {
            return Err(format!(
                "{} holds a store but its db.key is missing. Restore the original key file; a new key cannot open it",
                self.dir.display()
            ));
        }
        for name in ["db.key", ADMIN_TOKEN].map(String::from).into_iter().chain(CLIENTS.iter().map(|c| token_file(c))) {
            let path = self.path(&name);
            if !path.exists() {
                create_secret(&path)?;
            }
            self.secret(&name)?;
        }
        Ok(())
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
        std::fs::read_to_string(self.path("port")).ok()?.trim().parse().ok().filter(|port| *port != 0)
    }

    /// The port of the server, started when it is not running.
    pub(crate) fn ensure_running(&self) -> Outcome<u16> {
        self.initialize()?;
        let deadline = Instant::now() + START_TIMEOUT;
        loop {
            let (lock, free) = self.lock()?;
            if free {
                return self.spawn(lock);
            }
            drop(lock);
            // Running, or another client is starting it right now.
            if let Some(port) = self.port() {
                return Ok(port);
            }
            if Instant::now() > deadline {
                return Err(format!("the server did not finish starting. See {}", self.path("server.log").display()));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn spawn(&self, lock: File) -> Outcome<u16> {
        let _ = std::fs::remove_file(self.path("port"));
        let binary = server_binary()?;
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
            .env_remove("SHOGUN_API_TOKEN")
            .env_remove("SHOGUN_DB_KEY")
            .env("SHOGUN_API_PORT", port.to_string())
            .env("SHOGUN_PRINCIPAL_TOKENS", tokens.join(","))
            .env("SHOGUN_ADMIN_TOKEN", self.secret(ADMIN_TOKEN)?)
            .env("SHOGUN_DB_KEY_LOCAL", self.secret("db.key")?)
            .stdin(Stdio::from(lock))
            .stdout(log)
            .stderr(log_too);
        if self.detached {
            // Its own process group: Ctrl+C in the client that started it does not end it.
            command.process_group(0);
        }
        let mut child = command.spawn().map_err(|e| format!("cannot start {}: {}", binary.display(), e.kind()))?;
        write_private(&self.path("pid"), &child.id().to_string())?;
        let deadline = Instant::now() + START_TIMEOUT;
        loop {
            if let Ok(Some(_)) = child.try_wait() {
                return Err(format!("the server stopped while starting. See {}", self.path("server.log").display()));
            }
            if http::request(port, "GET", "/v1/status", None, None).is_ok_and(|r| r.status != 0) {
                break;
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                let _ = child.wait();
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
        Ok(port)
    }

    /// Stop the server; `false` when none was running.
    fn stop(&self) -> Outcome<bool> {
        if !self.path("server.lock").is_file() || self.lock()?.1 {
            return Ok(false);
        }
        let pid = std::fs::read_to_string(self.path("pid"))
            .ok()
            .and_then(|pid| pid.trim().parse::<u32>().ok())
            .filter(|pid| *pid > 1)
            .ok_or("the running server's process id is not recorded")?;
        let sent = Command::new("kill").arg(pid.to_string()).stderr(Stdio::null()).status();
        if !sent.is_ok_and(|status| status.success()) {
            return Err(format!("cannot stop process {pid}"));
        }
        let deadline = Instant::now() + Duration::from_secs(15);
        while !self.lock()?.1 {
            if Instant::now() > deadline {
                return Err(format!("process {pid} is still shutting down"));
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        Ok(true)
    }

    pub(crate) fn call(&self, port: u16, client: &str, path: &str, body: &Value) -> Outcome<Value> {
        let token = self.secret(&token_file(client))?;
        let reply = http::request(port, "POST", path, Some(&token), Some(&body.to_string()))
            .map_err(|e| format!("cannot reach the local server: {}", e.kind()))?;
        let value: Value = serde_json::from_str(&reply.body).unwrap_or(Value::Null);
        if reply.status != 200 {
            return Err(format!("{path} answered HTTP {} {}", reply.status, value["error"]));
        }
        Ok(value)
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
    let aside = path.with_extension(format!("tmp-{}", std::process::id()));
    let result = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&aside)
        .and_then(|mut file| file.write_all(text.as_bytes()).and_then(|()| file.sync_all()))
        .and_then(|()| std::fs::rename(&aside, path));
    result.map_err(|e| format!("cannot write {}: {}", path.display(), e.kind()))
}

fn server_binary() -> Outcome<PathBuf> {
    if let Some(path) = std::env::var_os("SHOGUN_API_BIN").filter(|p| !p.is_empty()) {
        return Ok(PathBuf::from(path));
    }
    let exe = std::env::current_exe().and_then(|exe| exe.canonicalize()).map_err(|e| e.to_string())?;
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

fn start() -> Outcome<()> {
    let store = Store::home()?;
    let port = store.ensure_running()?;
    println!("Running at http://127.0.0.1:{port} (this machine only)");
    println!("Encrypted store: {}. Back up db.key: nothing else opens it.", store.dir.display());
    println!("\nNext: shogun connect {}", CONNECTABLE.join(" | "));
    Ok(())
}

fn stop() -> Outcome<()> {
    let store = Store::home()?;
    println!("{}", if store.stop()? { "Stopped. Your store is kept." } else { "Not running." });
    Ok(())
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
            http::request(port, "POST", "/v1/acl/limit", Some(&store.secret(ADMIN_TOKEN)?), Some(&body)).map_err(unreachable)?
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
        std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {}", dir.display(), e.kind()))?;
    }
    if let Some(current) = &current {
        let backup = path.with_extension("json.before-shogun");
        write_private(&backup, current)?;
        println!("Previous settings kept in {}", backup.display());
    }
    // Through a link (dotfiles), so the link stays a link.
    write_private(&path.canonicalize().unwrap_or_else(|_| path.to_path_buf()), &text)?;
    println!("Changed {}", path.display());
    Ok(())
}

/// Claude Code's user settings, where hooks live.
fn hook_settings() -> Outcome<PathBuf> {
    let dir = std::env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").filter(|h| !h.is_empty()).map(|h| PathBuf::from(h).join(".claude")))
        .ok_or("HOME is not set")?;
    Ok(dir.join("settings.json"))
}

fn connect(client: &str, print: bool, auto: bool) -> Outcome<()> {
    let (exe, args, home) = client_entry(client)?;
    let command = add_command(client, &exe, &args, home.as_deref());
    let hook = crate::hook::command_line(&shell_quote(&exe), home.as_deref().map(shell_quote).as_deref());
    if print {
        match command {
            Some(words) => println!("{}", words.iter().map(|w| shell_quote(w)).collect::<Vec<_>>().join(" ")),
            None => {
                let entry = json!({ "mcpServers": { "shogunagent": json_entry(&exe, &args, home.as_deref()) } });
                println!("{}", serde_json::to_string_pretty(&entry).map_err(|e| e.to_string())?);
            }
        }
        if auto {
            println!("\n# {}\n{}", hook_settings()?.display(), crate::hook::with_hooks(None, &hook)?.unwrap_or_default());
        }
        return Ok(());
    }
    Store::home()?.ensure_running()?;
    if let Some(words) = command {
        let shown = words.iter().map(|w| shell_quote(w)).collect::<Vec<_>>().join(" ");
        println!("Running: {shown}");
        match Command::new(&words[0]).args(&words[1..]).status() {
            Ok(status) if status.success() => {}
            // Claude Code refuses a name it already has; with --auto the hooks are still to do.
            Ok(_) if auto => println!("(already connected, or `{} mcp list` says why not)", words[0]),
            Ok(_) => return Err(format!("{} did not accept it (already added? `{} mcp list` shows it)", words[0], words[0])),
            Err(_) => return Err(format!("`{}` is not installed or not on PATH. Install it, then run the line above", words[0])),
        }
    } else {
        let entry = json_entry(&exe, &args, home.as_deref());
        change_config(&config_file(client)?, |current| merged_config(current, &entry))?;
    }
    if auto {
        change_config(&hook_settings()?, |current| crate::hook::with_hooks(current, &hook))?;
        println!("\nAutomatic context is on for every Claude Code session on this machine:");
        println!("  - your prompts and Claude's final answers are saved to your local encrypted store;");
        println!("  - what the store holds about a prompt is added to it, and so sent to your model provider.");
    }
    println!("\nRestart {client}, then ask it: \"What does ShogunAgent know about my work?\"");
    println!("It can read and add to your local store. What it reads goes to its own model provider.");
    println!("Undo: shogun disconnect {client}");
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

/// Undo [`connect`]. The store stays.
fn disconnect(client: &str) -> Outcome<()> {
    let own: Option<&[&str]> = match client {
        "claude-code" => Some(&["claude", "mcp", "remove", "--scope", "user", "shogunagent"]),
        "codex" => Some(&["codex", "mcp", "remove", "shogunagent"]),
        _ => None,
    };
    if client == "claude-code" {
        change_config(&hook_settings()?, crate::hook::without_hooks)?;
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
    let reply = send(method, tool, line);
    let id = id?;
    Some(match reply {
        Err(why) => rpc_error(id, -32000, &why),
        Ok(reply) => match serde_json::from_str::<Value>(&reply.body) {
            Ok(value) if value.get("result").is_some() || value.get("error").is_some_and(Value::is_object) => value,
            _ => rpc_error(id, -32000, &format!("ShogunAgent answered HTTP {}. Run `shogun stop`, then `shogun start`.", reply.status)),
        },
    })
}

/// The stdio MCP server a client runs: every message goes to the local server under the client's
/// own token. The server is started when it is not running, so a client works after a reboot.
fn mcp(client: &str) -> Outcome<()> {
    let store = Store::home()?;
    store.ensure_running()?;
    let mut input = std::io::stdin().lock();
    let mut output = std::io::stdout().lock();
    loop {
        let mut line = String::new();
        match input.by_ref().take(MAX_MESSAGE + 1).read_line(&mut line) {
            Ok(0) => return Ok(()),
            Ok(n) if n as u64 > MAX_MESSAGE => return Err("a message is over 8 MiB".into()),
            Ok(_) => {}
            Err(e) => return Err(format!("cannot read from the client: {}", e.kind())),
        }
        if line.trim().is_empty() {
            continue;
        }
        let reply = forward(line.trim(), |method, tool, body| {
            let port = store.ensure_running()?;
            let token = store.secret(&token_file(client))?;
            let mut headers = vec![("Accept", "application/json"), ("Mcp-Method", method)];
            headers.extend(tool.map(|tool| ("Mcp-Name", tool)));
            http::request_with(port, "POST", "/mcp", Some(&token), Some(body), &headers)
                .map_err(|e| format!("Cannot reach the local ShogunAgent server ({}).", e.kind()))
        });
        if let Some(reply) = reply {
            if writeln!(output, "{reply}").and_then(|()| output.flush()).is_err() {
                return Ok(()); // The client is gone.
            }
        }
    }
}

// --- demo ------------------------------------------------------------------------------------

/// A throwaway store: the server is stopped and the folder deleted however the demo ends.
struct Throwaway(Store);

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
    let demo = Throwaway(Store { dir: std::env::temp_dir().join(format!("shogun-demo-{suffix}")), detached: false });
    let store = &demo.0;
    use std::io::IsTerminal;
    let s = Style { on: std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none() };

    println!("{}", s.bold("Three agents, one project, one changed deadline."));
    println!("{}\n", s.dim("Synthetic data in a throwaway encrypted store. No account, no model call."));
    let port = store.ensure_running()?;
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
    println!("  {}", s.bold("shogun connect claude-code --auto"));
    println!("  {}", s.bold("shogun connect codex"));
    Ok(())
}

#[cfg(test)]
#[path = "local_tests.rs"]
mod tests;

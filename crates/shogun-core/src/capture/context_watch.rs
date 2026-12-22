//! The standalone context watcher loop (feature `desktop`), platform-independent.
//!
//! One process replaces the earlier Swift sampler + Python router + Rust policy pipe: a
//! [`Sampler`] reads the frontmost window (the macOS adapter is [`super::ax_mac`]; tests and the
//! Linux end-to-end check use a scripted one), [`super::context_session::ContextSession`] decides
//! what is stored, and a [`Sink`] writes it (the binary's sink calls `capture.ingest` on the
//! local server). Everything here runs and is tested on Linux.
//!
//! Each [`Watcher::tick`]:
//! 1. applies the control file (pause / resume / revoked apps), then the lock and Accessibility
//!    state: any of them suspends the session, which drops writes read but not yet saved;
//! 2. retries writes whose save failed (each re-confirmed first);
//! 3. decides with [`super::focus_watch::FocusWatch`] whether a read is due (app switch, window
//!    change, an Accessibility event, or the 2 s content refresh);
//! 4. gates the window before reading, reads it, and drops the read if focus moved meanwhile;
//! 5. `observe` → `confirm` → `Sink::ingest` → `commit` (the baseline moves only after a save).

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::context_session::{ContextSession, Decision, PendingWrite, Skip, WriteKind};
use super::exclusion::{load_policy, try_load_policy};
use super::focus_watch::FocusWatch;
use super::secret_field::is_secret_field;
use super::walk_policy::Role;

/// Attempts per failed write before it is dropped (its change is read again later anyway).
pub const MAX_ATTEMPTS: u32 = 3;
/// Failed writes kept for retry.
pub const MAX_RETRY_QUEUE: usize = 16;
/// Time budget for one window read (spec FR-CAP-02).
pub const READ_BUDGET: Duration = Duration::from_millis(250);

/// The application in front.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frontmost {
    pub pid: i32,
    pub bundle_id: String,
}

/// The focused window's identity, read before its content.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WindowMeta {
    pub title: Option<String>,
    /// AXDocument (a URL or path) when exposed.
    pub document: Option<String>,
    /// The active web host when the sampler can read it.
    pub website: Option<String>,
    /// Only standard windows are read (no sheets, dialogs, panels).
    pub standard: bool,
}

impl WindowMeta {
    fn key(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        self.title.hash(&mut hasher);
        self.document.hash(&mut hasher);
        hasher.finish()
    }
}

/// Reads the screen. The macOS implementation uses Accessibility; nothing else touches AX.
pub trait Sampler {
    /// Whether the process still holds the Accessibility permission.
    fn trusted(&mut self) -> bool;
    /// Screen locked, at the login window, or the session is not on the console.
    fn locked(&mut self) -> bool;
    fn frontmost(&mut self) -> Option<Frontmost>;
    fn window(&mut self, pid: i32) -> Option<WindowMeta>;
    /// Read the focused window's text within `budget`. Secret fields are never read.
    fn read(&mut self, pid: i32, budget: Duration) -> Option<String>;
    /// Wait up to `timeout` for an Accessibility event; true when one arrived.
    fn wait(&mut self, timeout: Duration) -> bool {
        std::thread::sleep(timeout);
        false
    }
}

/// Why a prepared write was not stored. Either way the baseline stays where it was.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SinkError {
    /// The store could not be reached or failed: retried on later ticks.
    Retry(String),
    /// The user's capture controls refused it at the store (paused or excluded there): dropped,
    /// so text read before a pause is not stored after it.
    Refused,
}

/// Stores a prepared write.
pub trait Sink {
    fn ingest(&mut self, write: &PendingWrite) -> Result<(), SinkError>;
}

/// The user's controls, written by the CLI (`context_watch pause|resume|revoke`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Control {
    #[serde(default)]
    pub paused: bool,
    #[serde(default)]
    pub revoked: Vec<String>,
    #[serde(default)]
    pub stop: bool,
}

impl Control {
    /// A missing file is "no controls". An unreadable or malformed one fails closed (paused).
    pub fn load(path: &Path) -> Control {
        match std::fs::read_to_string(path) {
            Ok(text) => serde_json::from_str(&text).unwrap_or(Control { paused: true, ..Control::default() }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Control::default(),
            Err(_) => Control { paused: true, ..Control::default() },
        }
    }

    /// Write atomically, owner-only.
    pub fn save(&self, path: &Path) -> Result<(), String> {
        let text = serde_json::to_string(self).map_err(|_| "Could not encode the control file.".to_string())?;
        let tmp = path.with_extension("tmp");
        write_private(&tmp, text.as_bytes())
            .and_then(|()| std::fs::rename(&tmp, path))
            .map_err(|_| "Could not write the control file. Check permissions.".to_string())
    }
}

#[cfg(unix)]
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

#[cfg(not(unix))]
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    std::fs::write(path, bytes)
}

/// Map an Accessibility role to the walk's [`Role`]. Secure fields, secret-labelled text fields,
/// hidden elements, sheets and dialogs map to [`Role::SecureTextField`], whose subtree the walk
/// never reads. `hints` is consulted lazily and only for text-field-like roles.
pub fn classify_role<S: AsRef<str>>(
    role: &str,
    subrole: Option<&str>,
    hidden: bool,
    hints: impl IntoIterator<Item = S>,
) -> Role {
    if hidden || matches!(role, "AXSheet" | "AXDialog" | "AXSystemDialog") {
        return Role::SecureTextField;
    }
    if is_secret_field(role, subrole, hints) {
        return Role::SecureTextField;
    }
    match role {
        "AXStaticText" => Role::StaticText,
        "AXTextArea" => Role::TextArea,
        "AXTextField" | "AXComboBox" | "AXSearchField" => Role::TextField,
        "AXHeading" => Role::Heading,
        "AXLink" => Role::Link,
        "AXCell" => Role::Cell,
        "AXToolbar" | "AXTabGroup" | "AXMenuBar" | "AXMenuBarItem" => Role::DeferredChrome,
        "AXButton" | "AXRow" | "AXImage" | "AXCheckBox" | "AXRadioButton" | "AXMenuItem"
        | "AXPopUpButton" | "AXMenuButton" | "AXDisclosureTriangle" => Role::NamedControl,
        "AXWebArea" | "AXGroup" => Role::NamedContainer,
        _ => Role::Other,
    }
}

/// What one tick did (for the status line and tests). Never carries captured text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum Outcome {
    /// Nothing due, or nothing in front.
    Idle,
    Skipped { reason: Skip },
    /// Focus changed during the read; nothing was used.
    FocusMoved,
    Unchanged,
    Revisit,
    StateOnly,
    Saved { kind: WriteKind, id: String },
    /// The save failed; retried on later ticks.
    SaveFailed { id: String },
    /// The pre-save check refused the write (paused, revoked, superseded).
    Dropped { reason: Skip },
    /// The store refused it: capture is paused or the app or website excluded there. Not retried.
    Refused { id: String },
    /// The control file asked the watcher to stop.
    Stopped,
}

/// The watcher loop state.
pub struct Watcher<S: Sampler, K: Sink> {
    pub session: ContextSession,
    pub sampler: S,
    pub sink: K,
    control_path: Option<PathBuf>,
    journal_path: Option<PathBuf>,
    exclusions_path: Option<PathBuf>,
    /// Modification time and length of the exclusions file last applied (`None` inside: missing).
    exclusions_stamp: Option<Option<(std::time::SystemTime, u64)>>,
    /// The exclusions file exists but cannot be read: capture stays suspended until it is fixed.
    exclusions_broken: bool,
    applied: Control,
    locked: bool,
    focus: FocusWatch,
    retry: VecDeque<(PendingWrite, u32)>,
    pub saved: u64,
}

impl<S: Sampler, K: Sink> Watcher<S, K> {
    pub fn new(session: ContextSession, sampler: S, sink: K) -> Self {
        Self {
            session,
            sampler,
            sink,
            control_path: None,
            journal_path: None,
            exclusions_path: None,
            exclusions_stamp: None,
            exclusions_broken: false,
            applied: Control::default(),
            locked: false,
            focus: FocusWatch::new(),
            retry: VecDeque::new(),
            saved: 0,
        }
    }

    pub fn with_control(mut self, path: PathBuf) -> Self {
        self.control_path = Some(path);
        self
    }

    pub fn with_journal(mut self, path: PathBuf) -> Self {
        self.journal_path = Some(path);
        self
    }

    /// The user's capture exclusions (`exclusions.json`: apps, title words, websites). Re-read
    /// whenever the file changes; a file that exists but cannot be read suspends capture.
    pub fn with_exclusions(mut self, path: PathBuf) -> Self {
        self.exclusions_path = Some(path);
        self
    }

    pub fn retry_len(&self) -> usize {
        self.retry.len()
    }

    fn save_journal(&self) {
        if let Some(path) = &self.journal_path {
            // A journal that cannot be saved only costs a re-store after restart (replayed by key).
            let _ = self.session.journal().save(path);
        }
    }

    /// Apply the control file. Returns false when the watcher must stop.
    fn apply_control(&mut self) -> bool {
        let Some(path) = &self.control_path else { return true };
        let control = Control::load(path);
        if control == self.applied {
            return !control.stop;
        }
        for bundle in &control.revoked {
            if !self.applied.revoked.contains(bundle) {
                self.session.revoke(bundle);
                self.retry.retain(|(w, _)| &w.provenance.application != bundle);
            }
        }
        if control.paused && !self.applied.paused {
            self.session.suspend();
            self.retry.clear();
        }
        self.applied = control;
        !self.applied.stop
    }

    /// Apply the exclusions file when it changed since the last tick.
    fn apply_exclusions(&mut self) {
        let Some(path) = &self.exclusions_path else { return };
        let stamp = std::fs::metadata(path)
            .ok()
            .map(|m| (m.modified().unwrap_or(std::time::UNIX_EPOCH), m.len()));
        if self.exclusions_stamp.as_ref() == Some(&stamp) {
            return;
        }
        let policy = match stamp {
            // Missing: the built-in exclusions (and any sealed user rules) still apply.
            None => Some(load_policy(path)),
            Some(_) => try_load_policy(path),
        };
        self.exclusions_stamp = Some(stamp);
        match policy {
            Some(policy) => {
                self.exclusions_broken = false;
                self.session.set_policy(policy);
            }
            None => {
                self.exclusions_broken = true;
                self.session.suspend();
                self.retry.clear();
            }
        }
    }

    fn suspended_by_controls(&self) -> bool {
        self.applied.paused || self.locked || self.exclusions_broken
    }

    fn send(&mut self, write: PendingWrite, attempts: u32) -> Outcome {
        let id = write.idempotency_key().to_string();
        if let Err(reason) = self.session.confirm(&id) {
            self.session.abort(&id);
            return Outcome::Dropped { reason };
        }
        match self.sink.ingest(&write) {
            Ok(()) => {
                if self.session.commit(&id, super::control::now_ms()) {
                    self.save_journal();
                }
                self.saved += 1;
                Outcome::Saved { kind: write.kind, id }
            }
            Err(SinkError::Refused) => {
                self.session.abort(&id);
                Outcome::Refused { id }
            }
            Err(SinkError::Retry(_)) => {
                if attempts + 1 >= MAX_ATTEMPTS {
                    self.session.abort(&id);
                } else {
                    self.retry.push_back((write, attempts + 1));
                    while self.retry.len() > MAX_RETRY_QUEUE {
                        if let Some((old, _)) = self.retry.pop_front() {
                            self.session.abort(old.idempotency_key());
                        }
                    }
                }
                Outcome::SaveFailed { id }
            }
        }
    }

    fn retry_failed(&mut self, skip: Option<&str>) {
        let queued: Vec<_> = self.retry.drain(..).collect();
        for (write, attempts) in queued {
            if Some(write.idempotency_key()) == skip {
                continue;
            }
            let _ = self.send(write, attempts);
        }
    }

    /// One iteration. `event` is true when the sampler reported an Accessibility change.
    pub fn tick(&mut self, now: Instant, now_ms: i64, event: bool) -> Outcome {
        if !self.apply_control() {
            self.session.stop();
            self.retry.clear();
            self.save_journal();
            return Outcome::Stopped;
        }
        self.apply_exclusions();
        if !self.sampler.trusted() {
            // Lost permission ends the session: nothing read before may be saved.
            self.session.stop();
            self.retry.clear();
            self.save_journal();
            return Outcome::Stopped;
        }
        let locked = self.sampler.locked();
        if locked != self.locked {
            self.locked = locked;
            if locked {
                self.session.suspend();
                self.retry.clear();
            }
        }
        if self.suspended_by_controls() {
            if !self.session.is_suspended() {
                self.session.suspend();
            }
            self.focus.on_frontmost(None, now);
            return Outcome::Skipped { reason: Skip::Suspended };
        }
        if self.session.is_suspended() {
            self.session.resume();
        }

        let Some(front) = self.sampler.frontmost() else {
            self.focus.on_frontmost(None, now);
            self.retry_failed(None);
            return Outcome::Idle;
        };
        let walk = self.focus.on_frontmost(Some(front.pid), now);
        let switched = walk.as_ref().is_some_and(|w| w.reason == super::focus_watch::FocusWalkReason::AppSwitch);
        let mut due = walk.is_some() || event;
        if !self.session.granted().contains(&front.bundle_id.as_str()) {
            self.retry_failed(None);
            return Outcome::Skipped { reason: Skip::NotGranted };
        }
        let Some(meta) = self.sampler.window(front.pid) else {
            self.retry_failed(None);
            return Outcome::Idle;
        };
        if switched {
            self.focus.note_window(front.pid, meta.key());
        } else if self.focus.window_check_due(now) {
            due |= self.focus.on_window(front.pid, meta.key(), now).is_some();
        }
        if !due {
            self.retry_failed(None);
            return Outcome::Idle;
        }
        if !meta.standard {
            self.retry_failed(None);
            return Outcome::Idle;
        }
        if let Err(reason) = self.session.gate(&front.bundle_id, meta.title.as_deref(), meta.website.as_deref()) {
            self.retry_failed(None);
            return Outcome::Skipped { reason };
        }
        let Some(text) = self.sampler.read(front.pid, READ_BUDGET) else {
            self.retry_failed(None);
            return Outcome::Skipped { reason: Skip::Empty };
        };
        // Drop the read if focus moved while reading.
        let still = self.sampler.frontmost().is_some_and(|f| f == front)
            && self.sampler.window(front.pid).is_some_and(|m| m.key() == meta.key());
        if !still {
            self.retry_failed(None);
            return Outcome::FocusMoved;
        }
        let decision = self.session.observe(&super::context_session::Observation {
            bundle_id: &front.bundle_id,
            window_title: meta.title.as_deref(),
            document_url: meta.document.as_deref(),
            website: meta.website.as_deref(),
            text: &text,
            observed_at_ms: now_ms,
        });
        match decision {
            Decision::Skip(reason) => {
                self.retry_failed(None);
                Outcome::Skipped { reason }
            }
            Decision::Unchanged => {
                self.retry_failed(None);
                Outcome::Unchanged
            }
            Decision::StateOnly => {
                self.retry_failed(None);
                Outcome::StateOnly
            }
            Decision::Revisit { .. } => {
                self.save_journal();
                self.retry_failed(None);
                Outcome::Revisit
            }
            Decision::Write(write) => {
                let id = write.idempotency_key().to_string();
                let attempts = self
                    .retry
                    .iter()
                    .find(|(w, _)| w.idempotency_key() == id)
                    .map_or(0, |(_, a)| *a);
                self.retry.retain(|(w, _)| w.idempotency_key() != id);
                self.retry_failed(Some(&id));
                self.send(*write, attempts)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::context_session::Journal;
    use super::super::exclusion::ExclusionPolicy;
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    #[derive(Clone, Default)]
    struct Screen {
        front: Option<Frontmost>,
        meta: WindowMeta,
        text: String,
        locked: bool,
        untrusted: bool,
        /// Switch focus to this app during the next read.
        switch_during_read: Option<Frontmost>,
        reads: u32,
    }

    #[derive(Clone, Default)]
    struct Fake(Rc<RefCell<Screen>>);

    impl Sampler for Fake {
        fn trusted(&mut self) -> bool {
            !self.0.borrow().untrusted
        }
        fn locked(&mut self) -> bool {
            self.0.borrow().locked
        }
        fn frontmost(&mut self) -> Option<Frontmost> {
            self.0.borrow().front.clone()
        }
        fn window(&mut self, _pid: i32) -> Option<WindowMeta> {
            Some(self.0.borrow().meta.clone())
        }
        fn read(&mut self, _pid: i32, _budget: Duration) -> Option<String> {
            let mut s = self.0.borrow_mut();
            s.reads += 1;
            if let Some(next) = s.switch_during_read.take() {
                s.front = Some(next);
            }
            Some(s.text.clone())
        }
    }

    #[derive(Clone, Default)]
    struct Store(Rc<RefCell<(Vec<PendingWrite>, u32)>>, Rc<RefCell<bool>>);

    impl Sink for Store {
        fn ingest(&mut self, write: &PendingWrite) -> Result<(), SinkError> {
            if *self.1.borrow() {
                return Err(SinkError::Refused);
            }
            let mut s = self.0.borrow_mut();
            if s.1 > 0 {
                s.1 -= 1;
                return Err(SinkError::Retry("offline".into()));
            }
            s.0.push(write.clone());
            Ok(())
        }
    }

    const APP: &str = "com.example.Notes";

    fn setup() -> (Watcher<Fake, Store>, Fake, Store) {
        let mut session = ContextSession::new(ExclusionPolicy::new(), "Mercury", "agent:mac", Journal::new("0123456789abcdef0123"));
        session.grant(APP).expect("grant");
        let screen = Fake::default();
        {
            let mut s = screen.0.borrow_mut();
            s.front = Some(Frontmost { pid: 7, bundle_id: APP.into() });
            s.meta = WindowMeta { title: Some("Mercury brief".into()), standard: true, ..WindowMeta::default() };
            s.text = "Project Mercury\n提出期限 6月18日".into();
        }
        let store = Store::default();
        (Watcher::new(session, screen.clone(), store.clone()), screen, store)
    }

    fn at(base: Instant, ms: u64) -> Instant {
        base + Duration::from_millis(ms)
    }

    #[test]
    fn reads_on_switch_then_only_on_change_or_refresh() {
        let (mut w, screen, store) = setup();
        let t = Instant::now();
        assert!(matches!(w.tick(t, 1, false), Outcome::Saved { kind: WriteKind::Checkpoint, .. }));
        assert_eq!(w.tick(at(t, 250), 2, false), Outcome::Idle);
        assert_eq!(screen.0.borrow().reads, 1, "no read without a change, event or refresh");
        assert_eq!(w.tick(at(t, 2_100), 3, false), Outcome::Unchanged);
        screen.0.borrow_mut().text = "Project Mercury\n提出期限 6月24日".into();
        assert!(matches!(w.tick(at(t, 2_300), 4, true), Outcome::Saved { .. }));
        assert_eq!(store.0.borrow().0.len(), 2);
    }

    #[test]
    fn ungranted_front_app_is_never_read() {
        let (mut w, screen, store) = setup();
        screen.0.borrow_mut().front = Some(Frontmost { pid: 9, bundle_id: "com.example.Vault".into() });
        assert_eq!(w.tick(Instant::now(), 1, true), Outcome::Skipped { reason: Skip::NotGranted });
        assert_eq!(screen.0.borrow().reads, 0);
        assert!(store.0.borrow().0.is_empty());
    }

    #[test]
    fn focus_moving_during_read_drops_the_read() {
        let (mut w, screen, store) = setup();
        screen.0.borrow_mut().switch_during_read = Some(Frontmost { pid: 9, bundle_id: "com.example.Vault".into() });
        assert_eq!(w.tick(Instant::now(), 1, false), Outcome::FocusMoved);
        assert!(store.0.borrow().0.is_empty());
    }

    #[test]
    fn failed_save_is_retried_and_committed_once() {
        let (mut w, _screen, store) = setup();
        store.0.borrow_mut().1 = 1;
        let t = Instant::now();
        assert!(matches!(w.tick(t, 1, false), Outcome::SaveFailed { .. }));
        assert_eq!(w.retry_len(), 1);
        // The next tick has no new read due: the queued write is retried.
        assert_eq!(w.tick(at(t, 250), 2, false), Outcome::Idle);
        assert_eq!(w.retry_len(), 0);
        assert_eq!(store.0.borrow().0.len(), 1);
        assert_eq!(w.tick(at(t, 2_500), 3, false), Outcome::Unchanged);
    }

    #[test]
    fn a_write_the_store_refuses_is_dropped_and_read_again_later() {
        let (mut w, screen, store) = setup();
        let t = Instant::now();
        *store.1.borrow_mut() = true;
        assert!(matches!(w.tick(t, 1, false), Outcome::Refused { .. }));
        assert_eq!(w.retry_len(), 0, "never retried");
        // The controls are lifted: nothing is sent until the window is read again.
        *store.1.borrow_mut() = false;
        assert_eq!(w.tick(at(t, 250), 2, false), Outcome::Idle);
        assert!(store.0.borrow().0.is_empty());
        screen.0.borrow_mut().text = "Project Mercury".into();
        assert!(matches!(w.tick(at(t, 2_500), 3, true), Outcome::Saved { kind: WriteKind::Checkpoint, .. }));
        assert_eq!(store.0.borrow().0.len(), 1);
        assert!(!store.0.borrow().0[0].content.contains("6月18日"));
    }

    #[test]
    fn lock_pause_revoke_and_lost_permission() {
        let dir = std::env::temp_dir().join(format!("shogun-watch-{}-{}", std::process::id(), super::super::control::now_ms()));
        std::fs::create_dir_all(&dir).expect("dir");
        let control = dir.join("control.json");
        let (w, screen, store) = setup();
        let mut w = w.with_control(control.clone());
        let t = Instant::now();

        // A save fails, then the screen locks: the queued write must never be sent.
        store.0.borrow_mut().1 = 1;
        assert!(matches!(w.tick(t, 1, false), Outcome::SaveFailed { .. }));
        screen.0.borrow_mut().locked = true;
        assert_eq!(w.tick(at(t, 250), 2, true), Outcome::Skipped { reason: Skip::Suspended });
        assert_eq!(w.retry_len(), 0);
        screen.0.borrow_mut().locked = false;

        Control { paused: true, ..Control::default() }.save(&control).expect("save");
        assert_eq!(w.tick(at(t, 500), 3, true), Outcome::Skipped { reason: Skip::Suspended });
        Control::default().save(&control).expect("save");
        assert!(matches!(w.tick(at(t, 750), 4, true), Outcome::Saved { .. }));

        Control { revoked: vec![APP.into()], ..Control::default() }.save(&control).expect("save");
        screen.0.borrow_mut().text = "Codename Falcon".into();
        assert_eq!(w.tick(at(t, 1_000), 5, true), Outcome::Skipped { reason: Skip::NotGranted });

        std::fs::write(&control, "{broken").expect("write");
        assert_eq!(w.tick(at(t, 1_250), 6, true), Outcome::Skipped { reason: Skip::Suspended });

        Control::default().save(&control).expect("save");
        screen.0.borrow_mut().untrusted = true;
        assert_eq!(w.tick(at(t, 1_500), 7, true), Outcome::Stopped);
        assert!(w.session.granted().is_empty());
        assert!(store.0.borrow().0.iter().all(|w| !w.content.contains("Falcon")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stop_control_stops() {
        let dir = std::env::temp_dir().join(format!("shogun-watch-stop-{}-{}", std::process::id(), super::super::control::now_ms()));
        std::fs::create_dir_all(&dir).expect("dir");
        let control = dir.join("control.json");
        let (w, _screen, _store) = setup();
        let mut w = w.with_control(control.clone());
        Control { stop: true, ..Control::default() }.save(&control).expect("save");
        assert_eq!(w.tick(Instant::now(), 1, false), Outcome::Stopped);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn user_exclusions_apply_while_running_and_a_damaged_file_suspends() {
        let dir = std::env::temp_dir().join(format!("shogun-watch-excl-{}-{}", std::process::id(), super::super::control::now_ms()));
        std::fs::create_dir_all(&dir).expect("dir");
        let exclusions = dir.join("exclusions.json");
        let (w, screen, store) = setup();
        let mut w = w.with_exclusions(exclusions.clone());
        let t = Instant::now();
        // No file: built-in exclusions only, the granted app is read.
        assert!(matches!(w.tick(t, 1, true), Outcome::Saved { .. }));

        // The user excludes the app while the watcher runs: the next read is refused.
        std::fs::write(&exclusions, format!(r#"{{"apps":["{APP}"],"websites":[]}}"#)).expect("write");
        screen.0.borrow_mut().text = "Codename Falcon".into();
        assert_eq!(w.tick(at(t, 250), 2, true), Outcome::Skipped { reason: Skip::Excluded });

        // A damaged file never means "nothing excluded": capture is suspended until it is fixed.
        std::fs::write(&exclusions, "{broken").expect("write");
        assert_eq!(w.tick(at(t, 500), 3, true), Outcome::Skipped { reason: Skip::Suspended });
        std::fs::write(&exclusions, r#"{"apps":[],"websites":[]}"#).expect("write");
        screen.0.borrow_mut().text = "Project Mercury\n提出期限 6月24日".into();
        assert!(matches!(w.tick(at(t, 750), 4, true), Outcome::Saved { .. }));
        assert!(store.0.borrow().0.iter().all(|w| !w.content.contains("Falcon")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn non_standard_windows_are_not_read() {
        let (mut w, screen, _store) = setup();
        screen.0.borrow_mut().meta.standard = false;
        assert_eq!(w.tick(Instant::now(), 1, false), Outcome::Idle);
        assert_eq!(screen.0.borrow().reads, 0);
    }

    #[test]
    fn roles_map_and_secrets_are_skipped() {
        let none: [&str; 0] = [];
        assert_eq!(classify_role("AXStaticText", None, false, none), Role::StaticText);
        assert_eq!(classify_role("AXTextArea", None, false, ["Notes"]), Role::TextArea);
        assert_eq!(classify_role("AXTextField", None, false, ["Password"]), Role::SecureTextField);
        assert_eq!(classify_role("AXTextField", Some("AXSecureTextField"), false, none), Role::SecureTextField);
        assert_eq!(classify_role("AXTextField", None, false, ["カード番号"]), Role::SecureTextField);
        assert_eq!(classify_role("AXSheet", None, false, none), Role::SecureTextField);
        assert_eq!(classify_role("AXStaticText", None, true, none), Role::SecureTextField);
        assert_eq!(classify_role("AXToolbar", None, false, none), Role::DeferredChrome);
        assert_eq!(classify_role("AXWebArea", None, false, none), Role::NamedContainer);
        assert_eq!(classify_role("AXSplitter", None, false, none), Role::Other);
    }
}

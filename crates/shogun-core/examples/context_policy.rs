//! Private stdin/stdout adapter between the local Mac watcher and the Rust capture session
//! (`shogun_core::capture::context_session`). One JSON request per line, one JSON reply per line.
//! It never logs content and never writes captured text anywhere: the only file it writes is the
//! body-free revision journal given by `--journal`.
//!
//! Requests (`op`):
//! - `grant {bundle}` / `revoke {bundle}` / `suspend` / `resume` / `stop` / `status`
//! - `allow {bundle, title?, website?}` — pre-read gate; `true` or `false`
//! - `field {role, subrole?, hints[]}` — whether a text element may be read
//! - `observe {bundle, title?, document?, website?, text, ts_ms}` — returns a decision; a `write`
//!   carries `id`, `kind`, `title`, `content`, `ts_ms`, `idempotency_key` and `metadata`
//! - `confirm {id}` — the pre-save check; `commit {id}` after the store acknowledged; `abort {id}`
use serde_json::{json, Value};
use shogun_core::capture::context_session::{ContextSession, Decision, Journal, Observation};
use std::io::{self, BufRead, Write};
use std::path::PathBuf;

fn now_ms() -> i64 {
    shogun_core::capture::control::now_ms()
}

struct Adapter {
    session: ContextSession,
    journal: Option<PathBuf>,
}

impl Adapter {
    fn persist_journal(&self) -> bool {
        self.journal.as_ref().is_none_or(|path| self.session.journal().save(path).is_ok())
    }

    fn handle(&mut self, input: &Value) -> Value {
        let s = |key: &str| input.get(key).and_then(Value::as_str);
        let Some(op) = s("op") else { return Value::Null };
        match op {
            "grant" => match self.session.grant(s("bundle").unwrap_or_default()) {
                Ok(_) => json!(true),
                Err(reason) => json!({"refused": reason}),
            },
            "revoke" => json!(self.session.revoke(s("bundle").unwrap_or_default())),
            "suspend" => {
                self.session.suspend();
                json!(true)
            }
            "resume" => {
                self.session.resume();
                json!(true)
            }
            "stop" => {
                self.session.stop();
                json!(self.persist_journal())
            }
            "status" => json!({
                "granted": self.session.granted(),
                "suspended": self.session.is_suspended(),
                "epoch": self.session.epoch(),
                "pending": self.session.pending_count(),
            }),
            "allow" => json!(self
                .session
                .gate(s("bundle").unwrap_or_default(), s("title"), s("website"))
                .is_ok()),
            "field" => {
                let hints = input
                    .get("hints")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(Value::as_str).collect::<Vec<_>>())
                    .unwrap_or_default();
                json!(ContextSession::field_allowed(
                    s("role").unwrap_or_default(),
                    s("subrole").filter(|v| !v.is_empty()),
                    hints
                ))
            }
            "observe" => {
                let obs = Observation {
                    bundle_id: s("bundle").unwrap_or_default(),
                    window_title: s("title"),
                    document_url: s("document"),
                    website: s("website"),
                    text: s("text").unwrap_or_default(),
                    observed_at_ms: input.get("ts_ms").and_then(Value::as_i64).unwrap_or_else(now_ms),
                };
                match self.session.observe(&obs) {
                    Decision::Skip(reason) => json!({"decision": "skip", "reason": reason}),
                    Decision::Unchanged => json!({"decision": "unchanged"}),
                    Decision::StateOnly => json!({"decision": "state_only"}),
                    Decision::Revisit { .. } => {
                        self.persist_journal();
                        json!({"decision": "revisit"})
                    }
                    Decision::Write(w) => json!({
                        "decision": "write",
                        "id": w.idempotency_key(),
                        "idempotency_key": w.idempotency_key(),
                        "kind": w.kind.event_kind(),
                        "title": w.title,
                        "content": w.content,
                        "ts_ms": w.provenance.observed_at_ms,
                        "metadata": w.provenance.metadata(),
                    }),
                }
            }
            "confirm" => json!(self.session.confirm(s("id").unwrap_or_default()).is_ok()),
            "commit" => {
                let ok = self.session.commit(s("id").unwrap_or_default(), now_ms());
                json!(ok && self.persist_journal())
            }
            "abort" => json!(self.session.abort(s("id").unwrap_or_default())),
            _ => Value::Null,
        }
    }
}

fn arg(name: &str) -> Option<String> {
    let args: Vec<String> = std::env::args().collect();
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1).cloned())
}

fn main() -> io::Result<()> {
    let project = arg("--project").unwrap_or_else(|| "default".into());
    let actor = arg("--actor").unwrap_or_else(|| "agent:mac".into());
    let journal_path = arg("--journal").map(PathBuf::from);
    let salt = format!("{:032x}", rand_salt());
    let journal = match &journal_path {
        Some(path) => Journal::load(path, salt).map_err(io::Error::other)?,
        None => Journal::new(salt),
    };
    let policy = arg("--exclusions")
        .map(|p| shogun_core::capture::exclusion::load_policy(std::path::Path::new(&p)))
        .unwrap_or_default();
    let mut adapter = Adapter {
        session: ContextSession::new(policy, &project, &actor, journal),
        journal: journal_path,
    };
    let mut out = io::stdout().lock();
    for line in io::stdin().lock().lines() {
        let response = serde_json::from_str::<Value>(&line?)
            .map(|v| adapter.handle(&v))
            .unwrap_or(Value::Null);
        writeln!(out, "{response}")?;
        out.flush()?;
    }
    adapter.session.stop();
    adapter.persist_journal();
    Ok(())
}

/// A fresh journal salt. `RandomState` is seeded from the OS RNG per instance; the salt only
/// keeps revision hashes unlinkable across stores and never protects text (none is stored).
fn rand_salt() -> u128 {
    use std::hash::{BuildHasher, RandomState};
    let a = RandomState::new().hash_one(now_ms());
    let b = RandomState::new().hash_one(std::process::id());
    (u128::from(a) << 64) | u128::from(b)
}

#[cfg(test)]
mod tests {
    use super::*;
    use shogun_core::capture::exclusion::ExclusionPolicy;

    fn adapter() -> Adapter {
        Adapter {
            session: ContextSession::new(ExclusionPolicy::new(), "Mercury", "agent:mac", Journal::new("0123456789abcdef0123")),
            journal: None,
        }
    }

    #[test]
    fn protocol_round_trip() {
        let mut a = adapter();
        assert_eq!(a.handle(&json!({"op":"grant","bundle":"demo.app"})), json!(true));
        assert!(a.handle(&json!({"op":"grant","bundle":"com.apple.Passwords"})).get("refused").is_some());
        assert_eq!(a.handle(&json!({"op":"allow","bundle":"demo.app","title":"Doc"})), json!(true));
        assert_eq!(a.handle(&json!({"op":"field","role":"AXTextArea","hints":["password"]})), json!(false));
        let w = a.handle(&json!({"op":"observe","bundle":"demo.app","title":"Doc","text":"Release June 18","ts_ms":5}));
        assert_eq!(w["decision"], "write");
        let id = w["id"].as_str().expect("id").to_string();
        assert_eq!(a.handle(&json!({"op":"confirm","id":id})), json!(true));
        assert_eq!(a.handle(&json!({"op":"commit","id":id})), json!(true));
        let again = a.handle(&json!({"op":"observe","bundle":"demo.app","title":"Doc","text":"Release June 18"}));
        assert_eq!(again["decision"], "unchanged");
        let w2 = a.handle(&json!({"op":"observe","bundle":"demo.app","title":"Doc","text":"Release June 24"}));
        let id2 = w2["id"].as_str().expect("id").to_string();
        assert_eq!(a.handle(&json!({"op":"suspend"})), json!(true));
        assert_eq!(a.handle(&json!({"op":"confirm","id":id2})), json!(false));
        assert_eq!(a.handle(&json!({"op":"commit","id":id2})), json!(false));
    }
}

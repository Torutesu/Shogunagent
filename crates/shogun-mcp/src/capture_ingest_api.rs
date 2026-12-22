//! `capture.ingest`: a local screen-capture watcher's write (`shogun-context-watch`).
//!
//! One consented read of a window becomes one `capture` event, the same rows the desktop's own
//! Accessibility capture writes (`Db::ingest_capture_checkpoint` / `ingest_capture_delta`). The
//! point of a separate tool, rather than `memory.ingest`, is who decides: the *core* refuses the
//! write while capture is paused (`capture.set_paused`) or while the app or website is excluded
//! (`capture_exclusions.set`), so those controls govern a watcher from MCP, REST and CLI alike,
//! even one that is out of date or misbehaving. The watcher still gates before it reads; this is
//! the second gate, at the store.
//!
//! L1 (it only adds local evidence and never sends anything), metered as ingest. Bodies are never
//! logged. A repeated `idempotency_key` replays the first receipt and stores nothing, even when
//! other captures landed in between.

use serde::Deserialize;
use serde_json::{json, Value};

use crate::ingest_api::Refusal;
use crate::memory_api::Tool;

/// Largest `text`, in bytes (the watcher keeps a view under 15 KB plus its provenance header).
pub const MAX_TEXT_BYTES: usize = 64 * 1024;
const MAX_BUNDLE_CHARS: usize = 255;
const MAX_TITLE_CHARS: usize = 512;
const MAX_WEBSITE_CHARS: usize = 255;

pub const DESCRIPTION: &str = "Store one window read from a local screen-capture watcher (shogun-context-watch) as a \
capture event: kind checkpoint (the full cleaned view) or delta (only added or removed lines), with the app bundle id, \
window title and, for browsers, the website host. The core refuses it while capture is paused or the app or website is \
excluded, so capture.set_paused and capture_exclusions.set govern the watcher. Not for an agent's own notes or \
findings: use memory.ingest. Local L1 write; nothing leaves the device. Metered per event (ingest).";

/// The input schema (MCP `inputSchema`, REST body, CLI flags).
pub fn schema() -> Value {
    json!({
        "bundle_id": { "type": "string", "maxLength": MAX_BUNDLE_CHARS, "description": "The captured app's bundle id" },
        "window_title": { "type": ["string", "null"], "maxLength": MAX_TITLE_CHARS },
        "website": { "type": ["string", "null"], "maxLength": MAX_WEBSITE_CHARS, "description": "Active web host, for browsers" },
        "kind": { "type": "string", "enum": ["checkpoint", "delta"] },
        "text": { "type": "string", "maxLength": MAX_TEXT_BYTES, "description": "Cleaned, redacted window text with the watcher's provenance line" },
        "idempotency_key": { "type": "string", "maxLength": crate::ingest_api::MAX_KEY_CHARS, "description": "Required; the watcher's source event id" }
    })
}

/// What a capture read stores as.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureKind {
    Checkpoint,
    Delta,
}

/// A validated `capture.ingest` body.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaptureIngest {
    pub bundle_id: String,
    #[serde(default)]
    pub window_title: Option<String>,
    #[serde(default)]
    pub website: Option<String>,
    pub kind: CaptureKind,
    pub text: String,
    pub idempotency_key: String,
}

impl CaptureIngest {
    /// Parse and bound a body. Errors start with `invalid ` so REST answers 400, and say what to
    /// change; they never echo the text.
    pub fn parse(body: &str) -> Result<Self, String> {
        let request: CaptureIngest = serde_json::from_str(body).map_err(|_| {
            "invalid capture.ingest request: send bundle_id, kind (checkpoint or delta), text and idempotency_key".to_string()
        })?;
        let bundle_ok = !request.bundle_id.trim().is_empty()
            && request.bundle_id.chars().count() <= MAX_BUNDLE_CHARS
            && !request.bundle_id.chars().any(char::is_control);
        if !bundle_ok {
            return Err("invalid capture.ingest request: bundle_id must be a non-empty app bundle id".into());
        }
        if request.text.trim().is_empty() || request.text.len() > MAX_TEXT_BYTES {
            return Err(format!("invalid capture.ingest request: text must be non-empty and at most {MAX_TEXT_BYTES} bytes"));
        }
        let key = request.idempotency_key.trim();
        if key.is_empty() || key.chars().count() > crate::ingest_api::MAX_KEY_CHARS {
            return Err("invalid capture.ingest request: idempotency_key is required".into());
        }
        if request.window_title.as_ref().is_some_and(|t| t.chars().count() > MAX_TITLE_CHARS) {
            return Err(format!("invalid capture.ingest request: window_title is longer than {MAX_TITLE_CHARS} characters"));
        }
        if request.website.as_ref().is_some_and(|w| w.chars().count() > MAX_WEBSITE_CHARS) {
            return Err(format!("invalid capture.ingest request: website is longer than {MAX_WEBSITE_CHARS} characters"));
        }
        Ok(request)
    }
}

/// What storing one read produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaptureOutcome {
    pub event_id: i64,
    /// The newest capture already held this exact text, so its row was touched instead.
    pub deduplicated: bool,
    /// The key was used before: nothing was stored now.
    pub replayed: bool,
}

/// Why the store did not take a read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureRefusal {
    Paused,
    Excluded,
    Unavailable,
}

/// Whether `message` is a refusal by the user's capture controls: the same body cannot succeed
/// until the user changes them (REST 409), so a watcher drops it instead of retrying.
pub fn refused_by_controls(message: &str) -> bool {
    message.starts_with("capture_paused:") || message.starts_with("capture_excluded:")
}

/// Parse, store and render one call for any face ([`crate::ingest_api::serve`] dispatches here).
pub fn serve<B: crate::backend::MemoryBackend + ?Sized>(args: &Value, backend: &B) -> Result<String, Refusal> {
    let started = std::time::Instant::now();
    let request = CaptureIngest::parse(&args.to_string()).map_err(Refusal::BadArguments)?;
    let outcome = backend.capture_ingest(&request).map_err(|refusal| match refusal {
        CaptureRefusal::Paused => Refusal::BadArguments(PAUSED_REFUSAL.into()),
        CaptureRefusal::Excluded => Refusal::BadArguments(EXCLUDED_REFUSAL.into()),
        CaptureRefusal::Unavailable => Refusal::Unavailable("ingest_unavailable"),
    })?;
    Ok(json!({
        "tool": Tool::CaptureIngest.wire_name(),
        "result": {
            "event_id": outcome.event_id,
            "deduplicated": outcome.deduplicated,
            "replayed": outcome.replayed,
            "idempotency_key": request.idempotency_key,
        },
        "usage": { "unit": "events", "quantity": u8::from(!outcome.replayed) },
        "latency_ms": u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        "next_action": Value::Null,
    })
    .to_string())
}

/// The refusal while capture is paused.
pub const PAUSED_REFUSAL: &str =
    "capture_paused: capture is paused; nothing was stored. Resume capture in ShogunAI or with capture.set_paused";
/// The refusal for an excluded app or website.
pub const EXCLUDED_REFUSAL: &str =
    "capture_excluded: this app or website is excluded from capture; nothing was stored. Change capture_exclusions to allow it";

#[cfg(test)]
mod tests {
    use super::*;

    fn body(text: &str) -> String {
        json!({"bundle_id": "com.apple.TextEdit", "window_title": "Brief", "kind": "checkpoint",
               "text": text, "idempotency_key": "ctx_1"})
        .to_string()
    }

    #[test]
    fn parses_a_watcher_write() {
        let request = CaptureIngest::parse(&body("Project Mercury")).expect("valid");
        assert_eq!(request.kind, CaptureKind::Checkpoint);
        assert_eq!(request.window_title.as_deref(), Some("Brief"));
        assert_eq!(request.website, None);
    }

    #[test]
    fn refuses_bad_bodies_without_echoing_text() {
        for bad in [
            body(""),
            body(&"x".repeat(MAX_TEXT_BYTES + 1)),
            json!({"bundle_id": "", "kind": "delta", "text": "t", "idempotency_key": "k"}).to_string(),
            json!({"bundle_id": "a", "kind": "full", "text": "t", "idempotency_key": "k"}).to_string(),
            json!({"bundle_id": "a", "kind": "delta", "text": "secret-ish", "idempotency_key": ""}).to_string(),
            json!({"bundle_id": "a", "kind": "delta", "text": "t", "idempotency_key": "k", "extra": 1}).to_string(),
        ] {
            let error = CaptureIngest::parse(&bad).expect_err("refused");
            assert!(error.starts_with("invalid capture.ingest request"), "{error}");
            assert!(!error.contains("secret-ish"));
        }
    }

    #[test]
    fn schema_matches_the_parser() {
        let schema = schema();
        for key in ["bundle_id", "window_title", "website", "kind", "text", "idempotency_key"] {
            assert!(schema.get(key).is_some(), "{key}");
        }
        assert!(DESCRIPTION.contains("memory.ingest") && DESCRIPTION.contains("(ingest)"));
    }
}

//! V109: an agent under a read limit reads the events of the writers the user named, and nothing
//! else, on MCP and REST. The real multi-principal server runs with three agents on one store;
//! two leave marked records, the third is limited and then calls **every** tool there is.
#![cfg(feature = "daemon-server")]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::{mpsc, Arc};
use std::time::Duration;

use serde_json::{json, Value};
use shogun_cli::http::{request, request_with, HttpResponse};
use shogun_core::tenancy::{EnvKeyProvider, PrincipalStore, TokenPrincipalMap};
use shogun_mcp::memory_api::ALL_TOOLS;
use shogun_mcp::server::{bind_local, serve_on};
use shogun_memory::DbKey;

const HIDDEN: &str = "token-claude-code-01";
const SHARED: &str = "token-codex-000001";
const LIMITED: &str = "token-cursor-00001";
const ADMIN: &str = "admin-credential-0123456789";

struct Server {
    port: u16,
    root: std::path::PathBuf,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl Server {
    fn start(label: &str) -> Self {
        let root = std::env::temp_dir().join(format!("shogun_read_limits_{label}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let clock: shogun_core::daemon::Clock = Arc::new(|| {
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap();
            i64::try_from(now.as_millis()).unwrap()
        });
        let keys = Arc::new(EnvKeyProvider::with_default(DbKey::new([0x5a; 32])));
        let store = Arc::new(PrincipalStore::new(root.clone(), keys, clock.clone(), 8));
        let tokens = format!("local:{HIDDEN}:claude-code,local:{SHARED}:codex,local:{LIMITED}:cursor");
        let resolver = Arc::new(TokenPrincipalMap::parse(&tokens).unwrap());
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            rt.block_on(async move {
                let state = shogun_core::tenancy::multi::app_state(store, resolver, clock).with_admin_token(Some(ADMIN));
                let listener = bind_local(0).await.unwrap();
                let port = listener.local_addr().unwrap().port();
                tx.send(port).unwrap();
                let _ = serve_on(listener, state.with_port(port)).await;
            });
        });
        let port = rx.recv().unwrap();
        std::thread::sleep(Duration::from_millis(200));
        Self { port, root }
    }

    fn post(&self, token: &str, path: &str, body: &Value) -> HttpResponse {
        request(self.port, "POST", path, Some(token), Some(&body.to_string())).unwrap()
    }

    fn get(&self, token: &str, path: &str) -> HttpResponse {
        request(self.port, "GET", path, Some(token), None).unwrap()
    }

    fn tool(&self, token: &str, name: &str, arguments: &Value) -> String {
        let call = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": { "name": name, "arguments": arguments } });
        let headers = [("Accept", "application/json"), ("Mcp-Method", "tools/call"), ("Mcp-Name", name)];
        request_with(self.port, "POST", "/mcp", Some(token), Some(&call.to_string()), &headers).unwrap().body
    }

    fn tool_list(&self, token: &str) -> String {
        let call = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }).to_string();
        let headers = [("Accept", "application/json"), ("Mcp-Method", "tools/list")];
        request_with(self.port, "POST", "/mcp", Some(token), Some(&call), &headers).unwrap().body
    }

    fn save(&self, token: &str, text: &str, key: &str) -> i64 {
        let body = json!({ "events": [{ "content": text }], "source": "harness", "actor": "codex", "idempotency_key": key });
        let reply = self.post(token, "/v1/memory/ingest", &body);
        let value: Value = serde_json::from_str(&reply.body).unwrap();
        value["result"]["event_ids"][0].as_i64().unwrap_or_else(|| panic!("{}", reply.body))
    }

    fn limit(&self, token: &str, writers: &Value) -> HttpResponse {
        self.post(token, "/v1/acl/limit", &json!({ "principal": "local", "agent": "cursor", "writers": writers }))
    }
}

/// The marks only the hidden agent's records carry.
const MARKS: [&str; 3] = ["xylophone", "Xylophone", "marimba"];

fn clean(what: &str, answer: &str) {
    for mark in MARKS {
        // The caller's own query text may be echoed; the searches below never use a mark.
        assert!(!answer.contains(mark), "{what} leaked `{mark}`: {answer}");
    }
}

#[test]
fn a_limited_agent_reads_the_named_writers_and_nothing_else_on_any_tool() {
    let server = Server::start("tools");
    let hidden = server.save(HIDDEN, "Kestrel deadline moved from June 18 to June 24. Reviewer is Xylophone.", "h1");
    let shared = server.save(SHARED, "Kestrel budget approved by Tamsin.", "s1");
    let own = server.save(LIMITED, "Kestrel slides drafted by me.", "o1");
    assert_eq!(server.get(HIDDEN, "/v1/memory/search?q=Kestrel").status, 200);
    let note = request(server.port, "POST", "/v1/memory/notes", Some(HIDDEN), Some("Kestrel marimba preference")).unwrap();
    assert_eq!(note.status, 202, "{}", note.body);
    for table in [json!({ "table": "commitments", "description": "Kestrel xylophone review" }), json!({ "table": "commitments", "description": "Send Kestrel notes to Xylophone" })] {
        let made = server.post(HIDDEN, "/v1/state/create", &table);
        assert!(matches!(made.status, 200 | 202), "{} {}", made.status, made.body);
    }

    // Without a limit the agent reads everything, as before.
    let before = server.tool(LIMITED, "memory.recall", &json!({ "query": "Kestrel" }));
    assert!(before.contains("Xylophone") && before.contains("Tamsin"), "{before}");

    // Only the operator sets it.
    for token in [LIMITED, HIDDEN] {
        assert_eq!(server.limit(token, &json!("all")).status, 403);
    }
    assert_eq!(server.limit(ADMIN, &json!("codex")).status, 400);
    let set = server.limit(ADMIN, &json!(["codex"]));
    assert_eq!(set.status, 200, "{}", set.body);
    assert!(set.body.contains(r#""writers":["agent:codex","agent:cursor"]"#), "{}", set.body);

    // Every tool, over MCP, with arguments that would return the hidden records.
    let arguments = json!({
        "query": "Kestrel", "q": "Kestrel", "task": "Kestrel", "to_agent": "other", "ids": [hidden, shared, own], "id": 1,
        "event_id": hidden, "from_ms": 0, "to_ms": 4_102_444_800_000_i64, "table": "commitments", "command": "view",
        "path": "/memories", "limit": 50, "include_scratch": true, "budget_tokens": 4000, "kind": "local_search",
        "description": "x", "text": "x", "name": "x", "day": "2026-01-01",
    });
    let mut readable = Vec::new();
    for tool in ALL_TOOLS {
        let name = tool.wire_name();
        // Once with everything, once with only what each schema knows (unknown keys can be refused).
        let mut answers = vec![server.tool(LIMITED, name, &arguments), server.tool(LIMITED, name, &json!({}))];
        let minimal = match name {
            "memory.recall" | "memory.search" | "memory.get_context_pack" => json!({ "query": "Kestrel" }),
            "memory.get_events" => json!({ "ids": [hidden, shared, own] }),
            "memory.processing_status" => json!({ "id": hidden }),
            "memory.read_session" => json!({ "from_ms": 0, "to_ms": 4_102_444_800_000_i64 }),
            "handoff.create" => json!({ "task": "Kestrel", "to_agent": "other" }),
            "actions.execute" => json!({ "kind": "local_search", "query": "Kestrel" }),
            _ => json!({ "id": 1 }),
        };
        answers.push(server.tool(LIMITED, name, &minimal));
        for answer in &answers {
            clean(name, answer);
        }
        if answers.iter().any(|answer| answer.contains("Tamsin")) {
            readable.push(name);
        }
    }
    for name in ["memory.recall", "memory.search", "memory.get_context_pack", "memory.get_events", "actions.execute"] {
        assert!(readable.contains(&name), "{name} must still answer with what the agent may read: {readable:?}");
    }

    // The tool list offers what works, and a refusal says why.
    let listed = server.tool_list(LIMITED);
    assert!(listed.contains("\"memory.recall\"") && !listed.contains("\"state.commitments.list\""), "{listed}");
    let refused = server.tool(LIMITED, "state.commitments.list", &json!({}));
    assert!(refused.contains("source_not_allowed") && refused.contains("memory.recall"), "{refused}");

    // REST gives the same answers.
    for path in [
        "/v1/memory/search?q=Kestrel&include_scratch", "/v1/memory/search?q=Kestrel&mode=ai", "/v1/memory/user-notes", "/v1/state/commitments",
        "/v1/state/projects", "/v1/state/commitments/1", "/v1/acl", "/v1/audit", "/v1/approvals", "/v1/status", "/v1/profile/whoami",
        "/v1/state/commitments?principal=local", "/v1/state/export",
    ] {
        clean(path, &server.get(LIMITED, path).body);
    }
    let search = server.get(LIMITED, "/v1/memory/search?q=Kestrel");
    assert!(search.status == 200 && search.body.contains("Tamsin") && search.body.contains("slides"), "{}", search.body);
    let state = server.get(LIMITED, "/v1/state/commitments");
    assert!(state.status == 403 && state.body.contains("source_not_allowed"), "{} {}", state.status, state.body);
    let events: Value = serde_json::from_str(&server.post(LIMITED, "/v1/memory/events", &json!({ "ids": [hidden, shared, own] })).body).unwrap();
    assert_eq!(events["missing"], json!([hidden]), "a hidden id answers like one that does not exist: {events}");
    let recall = server.post(LIMITED, "/v1/memory/recall", &json!({ "query": "Kestrel deadline" }));
    assert!(recall.status == 200 && !recall.body.contains("June 24"), "{}", recall.body);
    assert!(recall.body.contains(r#""read_limited":true"#) && !before.contains("read_limited"), "{}", recall.body);

    // The marks are really there to leak: an agent without a limit gets them from these tools.
    for (name, arguments) in [
        ("state.commitments.list", json!({})), ("memory.search", json!({ "query": "Kestrel" })),
        ("memory.get_context_pack", json!({ "query": "Kestrel" })), ("memory.get_events", json!({ "ids": [hidden] })),
        ("actions.execute", json!({ "kind": "local_search", "query": "Kestrel" })),
    ] {
        let answer = server.tool(SHARED, name, &arguments);
        assert!(MARKS.iter().any(|mark| answer.contains(mark)), "{name}: {answer}");
    }

    // The others read as before, and lifting restores the agent.
    assert!(server.tool(SHARED, "memory.recall", &json!({ "query": "Kestrel" })).contains("Xylophone"));
    assert_eq!(server.limit(ADMIN, &json!("all")).status, 200);
    assert!(server.tool(LIMITED, "memory.recall", &json!({ "query": "Kestrel" })).contains("Xylophone"));
    let audit = server.get(HIDDEN, "/v1/audit?limit=500").body;
    assert!(audit.contains("\"acl.limit\""), "{audit}");
}

/// `records.list` and `records.forget` are the owner's: what goes is gone from every tool.
#[test]
fn the_owner_forgets_records_and_no_tool_finds_them_again() {
    let server = Server::start("forget");
    let gone = server.save(HIDDEN, "Kestrel deadline moved from June 18 to June 24. Reviewer is Xylophone.", "h1");
    let kept = server.save(SHARED, "Kestrel budget approved by Tamsin.", "s1");
    let made = server.post(HIDDEN, "/v1/state/create", &json!({ "table": "commitments", "description": "Book the Heron room" }));
    assert!(matches!(made.status, 200 | 202), "{}", made.body);
    assert!(server.tool(SHARED, "memory.recall", &json!({ "query": "Kestrel" })).contains("Xylophone"));
    let ask = |token: &str, op: &str, body: Value| server.post(token, &format!("/v1/records/{op}"), &body);
    let hidden = |extra: Value| {
        let mut body = json!({ "principal": "local", "writer": "claude-code" });
        body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        body
    };

    for op in ["list", "forget"] {
        assert_eq!(ask(HIDDEN, op, hidden(json!({}))).status, 403, "an agent does neither");
        assert_eq!(ask("nobody", op, hidden(json!({}))).status, 401);
        assert_eq!(ask(ADMIN, op, hidden(json!({ "aap": "Mail" }))).status, 400, "a typo must not widen it");
    }
    assert_eq!(ask(ADMIN, "forget", json!({ "principal": "local" })).status, 400, "never the whole store by omission");

    let listed: Value = serde_json::from_str(&ask(ADMIN, "list", hidden(json!({}))).body).unwrap();
    let ids: Vec<i64> = listed["records"].as_array().unwrap().iter().map(|r| r["id"].as_i64().unwrap()).collect();
    assert!(ids.contains(&gone) && !ids.contains(&kept), "{listed}");
    let done = ask(ADMIN, "forget", hidden(json!({})));
    assert_eq!(done.status, 200, "{}", done.body);
    let done: Value = serde_json::from_str(&done.body).unwrap();
    assert_eq!(done["records"], listed["total"], "{done}");

    for (name, arguments) in [
        ("memory.recall", json!({ "query": "Kestrel" })), ("memory.search", json!({ "query": "Kestrel" })),
        ("memory.get_context_pack", json!({ "query": "Kestrel" })), ("memory.get_events", json!({ "ids": [gone] })),
        ("state.commitments.list", json!({})), ("state.people.list", json!({})), ("memory.changes", json!({})),
    ] {
        clean(name, &server.tool(SHARED, name, &arguments));
    }
    assert!(server.tool(SHARED, "memory.recall", &json!({ "query": "Kestrel" })).contains("Tamsin"));
    assert!(server.get(SHARED, "/v1/audit?limit=500").body.contains("\"records.forget\""));
    let entered = server.get(SHARED, "/v1/state/commitments").body;
    assert!(entered.contains("Heron room"), "entered directly, not read from a record: {entered}");

    // The same save again is still a repeat, not a way back in.
    let body = json!({ "events": [{ "content": "Kestrel deadline moved from June 18 to June 24. Reviewer is Xylophone." }], "source": "harness", "actor": "codex", "idempotency_key": "h1" });
    server.post(HIDDEN, "/v1/memory/ingest", &body);
    clean("after a retry", &server.tool(SHARED, "memory.recall", &json!({ "query": "Kestrel" })));
}

/// Deduplication must neither lose a limited agent's save nor tell it that a hidden text exists.
#[test]
fn a_limited_agent_keeps_its_own_copy_of_a_text_it_may_not_read() {
    let server = Server::start("dedup");
    let text = "The Osprey launch is planned for the first week of March.";
    let hidden = server.save(HIDDEN, text, "h1");
    assert_eq!(server.limit(ADMIN, &json!([])).status, 200);
    let body = json!({ "events": [{ "content": text }], "source": "harness", "actor": "cursor", "idempotency_key": "o1" });
    let first: Value = serde_json::from_str(&server.post(LIMITED, "/v1/memory/ingest", &body).body).unwrap();
    assert_ne!(first["result"]["event_ids"][0], json!(hidden), "{first}");
    assert_eq!(first["result"]["inserted"], json!(1), "{first}");
    let found = server.tool(LIMITED, "memory.recall", &json!({ "query": "Osprey launch" }));
    assert!(found.contains("first week of March"), "{found}");
    let again = server.save(LIMITED, text, "o2");
    assert_eq!(json!(again), first["result"]["event_ids"][0], "its own repeats still deduplicate");
}

use super::*;

fn args(line: &str) -> Vec<String> {
    line.split_whitespace().map(String::from).collect()
}

struct Dir(PathBuf);
impl Dir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("shogun-local-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        Self(dir)
    }
    fn store(&self) -> Store {
        Store { dir: self.0.clone(), detached: false, until: None }
    }
}
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn parses_the_local_verbs_and_refuses_the_rest() {
    assert_eq!(parse(&args("demo")).unwrap(), Verb::Demo);
    assert_eq!(parse(&args("connect codex")).unwrap(), Verb::Connect { client: "codex", print: false, auto: false });
    assert_eq!(parse(&args("connect cursor --print")).unwrap(), Verb::Connect { client: "cursor", print: true, auto: false });
    assert_eq!(parse(&args("mcp --client claude-code")).unwrap(), Verb::Mcp { client: "claude-code", tools: listed_by_default() });
    assert!(parse(&args("connect")).unwrap_err().contains("claude-code"));
    assert!(parse(&args("connect emacs")).unwrap_err().contains("unknown client"));
    assert_eq!(parse(&args("connect claude-code --auto")).unwrap(), Verb::Connect { client: "claude-code", print: false, auto: true });
    assert!(matches!(parse(&args("connect codex --auto")), Ok(Verb::Connect { client: "codex", auto: true, .. })));
    assert!(parse(&args("connect cursor --auto")).unwrap_err().contains("claude-code and codex only"));
    assert!(parse(&args("connect codex --force")).is_err());
    assert_eq!(parse(&args("disconnect cursor")).unwrap(), Verb::Disconnect { client: "cursor" });
    assert!(parse(&args("start now")).is_err());
}

#[test]
fn access_names_one_client_and_what_it_may_read() {
    assert_eq!(parse(&args("access")).unwrap(), Verb::Access(None));
    assert_eq!(parse(&args("access cursor all")).unwrap(), Verb::Access(Some(("cursor", None))));
    assert_eq!(parse(&args("access cursor own")).unwrap(), Verb::Access(Some(("cursor", Some(vec![])))));
    assert_eq!(
        parse(&args("access cursor codex,claude-code")).unwrap(),
        Verb::Access(Some(("cursor", Some(vec!["codex", "claude-code"]))))
    );
    // A typo never becomes a wider or an empty limit, and the user's own command line has none.
    for bad in ["access cursor", "access cursor codx", "access cursor codex,", "access cli own", "access cursor own all"] {
        assert!(parse(&args(bad)).is_err(), "{bad}");
    }
    let lines = access_lines(&json!([
        { "agent": "agent:cursor", "writers": ["agent:codex", "agent:cursor"] },
        { "agent": "agent:codex", "writers": ["agent:codex"] },
    ]));
    assert!(lines.contains(&"cursor          reads what it saved, and what codex saved".to_string()), "{lines:?}");
    assert!(lines.contains(&"codex           reads only what it saved".to_string()), "{lines:?}");
    assert!(lines.contains(&"claude-code     reads everything".to_string()), "{lines:?}");
}

#[test]
fn the_search_model_s_settings_outlive_the_shell_that_set_them() {
    let dir = Dir::new("search-settings");
    let store = dir.store();
    store.initialize().unwrap();
    let start = |given: &[(&str, &str)]| {
        store.search_settings(|name| given.iter().find(|(n, _)| *n == name).map(|(_, v)| (*v).to_string())).unwrap()
    };
    let pair = |name: &str, value: &str| (name.to_string(), value.to_string());
    assert!(start(&[]).is_empty());
    assert_eq!(start(&[("ORT_DYLIB_PATH", "/a/lib.so")]), [pair("ORT_DYLIB_PATH", "/a/lib.so")]);
    assert_eq!(start(&[]), [pair("ORT_DYLIB_PATH", "/a/lib.so")]);
    assert_eq!(start(&[("SHOGUN_EMBED_MODEL", "m")]).len(), 2);
    assert_eq!(start(&[("ORT_DYLIB_PATH", "")]), [pair("SHOGUN_EMBED_MODEL", "m")]);
    assert_eq!(start(&[]), [pair("SHOGUN_EMBED_MODEL", "m")]);
}

#[test]
fn keys_are_private_kept_and_never_regenerated_over_a_store() {
    let dir = Dir::new("keys");
    let store = dir.store();
    store.initialize().unwrap();
    let key = store.secret("db.key").unwrap();
    assert_ne!(key, store.secret("codex.token").unwrap());
    let mode = |name: &str| std::fs::metadata(store.path(name)).unwrap().permissions().mode() & 0o777;
    assert_eq!((mode(""), mode("db.key"), mode("codex.token")), (0o700, 0o600, 0o600));
    store.initialize().unwrap();
    assert_eq!(store.secret("db.key").unwrap(), key);
    assert_eq!(std::fs::read_dir(&dir.0).unwrap().count(), CLIENTS.len() + 2, "no partial files left");

    std::fs::set_permissions(store.path("db.key"), std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(store.initialize().unwrap_err().contains("readable by you alone"));
    std::fs::remove_file(store.path("db.key")).unwrap();
    std::fs::create_dir(store.path("principals")).unwrap();
    assert!(store.initialize().unwrap_err().contains("Restore the original key"));
    assert!(!store.path("db.key").exists());
}

#[test]
fn a_recorded_port_counts_only_while_the_server_holds_the_lock() {
    let dir = Dir::new("lock");
    let store = dir.store();
    store.initialize().unwrap();
    std::fs::write(store.path("port"), "4242").unwrap();
    assert_eq!(store.port(), None);
    let (held, free) = store.lock().unwrap();
    assert!(free);
    assert_eq!(store.port(), Some(4242));
    drop(held);
    assert_eq!(store.port(), None, "a dead server's port gets no token");
    assert!(!store.stop().unwrap());
}

#[test]
fn a_client_config_keeps_everything_else() {
    let entry = json_entry("/opt/shogun", &args("mcp --client cursor"), None);
    let current = r#"{"theme":"dark","mcpServers":{"other":{"command":"x"}}}"#;
    let text = merged_config(Some(current), &entry).unwrap().unwrap();
    let merged: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(merged["theme"], "dark");
    assert_eq!(merged["mcpServers"]["other"]["command"], "x");
    assert_eq!(merged["mcpServers"]["shogunagent"], entry);
    assert_eq!(merged_config(Some(&text), &entry).unwrap(), None, "already set up");
    assert!(merged_config(None, &entry).unwrap().is_some());
    let removed: Value = serde_json::from_str(&config_without(Some(&text)).unwrap().unwrap()).unwrap();
    assert_eq!(removed, serde_json::from_str::<Value>(current).unwrap(), "disconnect undoes connect");
    assert_eq!(config_without(Some(current)).unwrap(), None);
    for broken in ["{ // comment\n}", "[]", r#"{"mcpServers":[]}"#] {
        assert!(merged_config(Some(broken), &entry).unwrap_err().contains("nothing was changed"));
    }
}

#[test]
fn client_commands_carry_no_secret_and_quote_paths() {
    let words = add_command("claude-code", "/my apps/shogun", &args("mcp --client claude-code"), Some("/x")).unwrap();
    assert_eq!(
        words.iter().map(|w| shell_quote(w)).collect::<Vec<_>>().join(" "),
        "claude mcp add --scope user shogunagent --env SHOGUN_HOME=/x -- '/my apps/shogun' mcp --client claude-code"
    );
    assert!(add_command("cursor", "x", &[], None).is_none());
    assert_eq!(shell_quote("it's"), r"'it'\''s'");
}

#[test]
fn the_bridge_names_the_method_and_tool_and_answers_every_request() {
    let ok = |body: &str| Ok(http::HttpResponse { status: 200, body: body.to_string() });
    let line = r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"memory.recall"}}"#;
    let reply = forward(line, |method, tool, body| {
        assert_eq!((method, tool, body), ("tools/call", Some("memory.recall"), line));
        ok(r#"{"jsonrpc":"2.0","id":7,"result":{}}"#)
    });
    assert_eq!(reply.unwrap()["id"], 7);
    // A notification is sent on and never answered, even when it fails.
    let notice = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
    assert_eq!(forward(notice, |_, _, _| Err("down".into())), None);
    let failed = forward(line, |_, _, _| Err("down".into())).unwrap();
    assert_eq!((failed["id"].clone(), failed["error"]["message"].clone()), (json!(7), json!("down")));
    let refused = forward(line, |_, _, _| Ok(http::HttpResponse { status: 401, body: r#"{"error":"unauthorized"}"#.into() }));
    assert!(refused.unwrap()["error"]["message"].as_str().unwrap().contains("HTTP 401"));
    assert_eq!(forward("nope", |_, _, _| ok("")).unwrap()["error"]["code"], -32700);
    assert_eq!(forward("[1]", |_, _, _| ok("")).unwrap()["error"]["code"], -32600);
}

#[test]
fn the_bridge_lists_the_core_tools_unless_told_otherwise() {
    let verb = |words: &[&str]| parse(&words.iter().map(|w| w.to_string()).collect::<Vec<_>>());
    let Ok(Verb::Mcp { client: "codex", tools }) = verb(&["mcp", "--client", "codex"]) else { panic!("mcp --client codex") };
    let mut reply = json!({ "id": 1, "result": { "ttlMs": 1, "tools": [
        { "name": "memory.recall" }, { "name": "handoff.create" }, { "name": "audit.list" }, { "name": "no.such.tool" }] } });
    keep_listed(&mut reply, &tools);
    assert_eq!(reply["result"], json!({ "ttlMs": 1, "tools": [{ "name": "memory.recall" }, { "name": "handoff.create" }] }));
    let mut called = json!({ "id": 2, "result": { "content": [] } });
    keep_listed(&mut called, &tools);
    assert_eq!(called, json!({ "id": 2, "result": { "content": [] } }));
    let Ok(Verb::Mcp { tools, .. }) = verb(&["mcp", "--toolset", "full", "--client", "cursor"]) else { panic!("full") };
    assert!(tools.is_all());
    for wrong in [&["mcp", "--toolset", "everything"][..], &["mcp", "--toolset"], &["mcp", "--toolset", ""], &["mcp", "codex"]] {
        assert!(verb(wrong).is_err(), "{wrong:?}");
    }
}

#[test]
fn a_selection_is_read_whole_or_refused() {
    let read = |words: &[&str]| selection(words, 10_000_000);
    assert_eq!(read(&["--older-than", "1h"]).unwrap(), json!({ "principal": "local", "to_ms": 6_400_000 }));
    assert_eq!(read(&["42", "7", "--last", "2h"]).unwrap(), json!({ "principal": "local", "ids": [42, 7], "from_ms": 2_800_000 }));
    assert_eq!(read(&["--by", "codex", "--app", "Slack"]).unwrap(), json!({ "principal": "local", "writer": "codex", "app": "Slack" }));
    for bad in [
        &["--last"][..], &["--older-than"], &["--older-than", "90"], &["--last", "2"], &["--last", "-2h"], &["--last", "h"], &["--last", "2時"], &["--by", "codx"], &["--by", "--app"],
        &["-4"], &["0"], &["all"], &["--limit", "0"],
    ] {
        assert!(read(bad).is_err(), "{bad:?}");
    }
    let words = |list: &[&str]| list.iter().map(ToString::to_string).collect::<Vec<_>>();
    assert!(parse(&words(&["forget"])).is_err() && parse(&words(&["forget", "--yes"])).is_err());
    assert!(parse(&words(&["forget", "--by", "codex", "--limit", "5"])).is_err());
    assert!(matches!(parse(&words(&["forget", "--yes", "3"])), Ok(Verb::Forget { yes: true, .. })));
    assert!(matches!(parse(&words(&["forget", "3"])), Ok(Verb::Forget { yes: false, .. })));
}

#[test]
fn a_record_stays_on_one_line_whatever_it_says() {
    let record = json!({ "id": 3, "ts": 0, "writer": "agent:codex", "app": null, "source": "harness",
        "text": "one\r\ntwo\u{1b}[31m \u{202e}three", "truncated": false });
    assert_eq!(record_line(&record, 7_200_000, 100), "     3  2h ago    codex, harness: one two [31m three");
    assert!(record_line(&record, 0, 3).ends_with(": one…"));
    assert_eq!(
        forgotten_line(&json!({ "records": 1, "people": 2, "commitments": 0, "summaries": 1 })),
        "Removed 1 record, 2 people, 1 summary."
    );
}

#[test]
fn status_reads_each_client_s_own_settings() {
    assert_eq!(parse(&["status".to_string()]), Ok(Verb::Status));
    let codex = "model = \"x\"\n[mcp_servers.shogunagent]\ncommand = \"/opt/shogun\"\nargs = []\n";
    assert_eq!(server_command("codex", codex).as_deref(), Some("/opt/shogun"));
    assert_eq!(server_command("codex", "[mcp_servers.shogunagent]\n[mcp_servers.b]\ncommand = \"b\"\n").as_deref(), Some(""));
    assert_eq!(server_command("codex", "[mcp_servers.other]\n# [mcp_servers.shogunagent]\n"), None);
    assert_eq!(server_command("cursor", r#"{"mcpServers":{"shogunagent":{"command":"shogun"}}}"#).as_deref(), Some("shogun"));
    assert_eq!(server_command("claude-code", r#"{"mcpServers":{"other":{}}}"#), None);
    assert_eq!(server_command("cursor", "not json"), None);
}

#[test]
fn status_says_how_much_is_saved_and_when() {
    assert_eq!(saved_line(&json!({ "total": 0, "records": [] }), 0), "nothing saved");
    assert_eq!(saved_line(&json!({ "total": 2, "records": [{ "ts": 0 }] }), 7_200_000), "2 records, newest 2h ago");
}

#[test]
fn a_nearly_full_disk_is_said() {
    assert_eq!(low_space(100 << 20), None);
    assert!(low_space(3 << 20).unwrap().starts_with("disk almost full: 3 MB free"));
}

#[test]
fn a_call_the_server_did_not_answer_is_repeated_only_when_it_cannot_happen_twice() {
    let sent = |line: &str| {
        let mut times = 0;
        let reply = forward(line, |_, _, _| {
            times += 1;
            Ok(match times {
                1 => http::HttpResponse { status: 0, body: String::new() },
                _ => http::HttpResponse { status: 200, body: r#"{"jsonrpc":"2.0","id":1,"result":{}}"#.into() },
            })
        });
        (times, reply.unwrap()["error"]["message"].as_str().map(String::from))
    };
    let keyed = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"memory.ingest","arguments":{"idempotency_key":"k"}}}"#;
    assert_eq!(sent(keyed), (2, None));
    assert_eq!(sent(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#), (2, None));
    let (times, why) = sent(r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"actions.run","arguments":{}}}"#);
    assert_eq!(times, 1);
    assert!(why.unwrap().contains("may or may not have been done"));
}

#[test]
fn a_message_that_cannot_be_used_is_skipped_and_the_next_one_is_read() {
    let mut input = &b"\xff\xfe\nfirst\n123456789012345678901234567890\nlast"[..];
    let mut next = || next_message(&mut input, 10).unwrap();
    assert!(next().unwrap().is_err());
    assert_eq!(next().unwrap().unwrap(), "first\n");
    assert!(next().unwrap().is_err());
    assert_eq!(next().unwrap().unwrap(), "last");
    assert!(next().is_none());
}

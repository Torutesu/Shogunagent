use super::*;

const COMMAND: &str = "/opt/shogun hook claude-code";

#[test]
fn hooks_join_the_users_own_and_leave_no_trace() {
    let current = r#"{"model":"x","hooks":{"Stop":[{"hooks":[{"type":"command","command":"say done"}]}],"PreToolUse":[]}}"#;
    let text = with_hooks(Some(current), COMMAND).unwrap().unwrap();
    let config: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(config["model"], "x");
    assert_eq!(config["hooks"]["Stop"][0]["hooks"][0]["command"], "say done");
    assert_eq!(config["hooks"]["Stop"][1]["hooks"][0]["command"], COMMAND);
    assert_eq!(config["hooks"]["UserPromptSubmit"][0]["hooks"][0]["command"], COMMAND);
    assert_eq!(with_hooks(Some(&text), COMMAND).unwrap(), None, "already there");
    // A moved binary replaces the entry rather than adding a second one.
    let moved: Value = serde_json::from_str(&with_hooks(Some(&text), "/new/shogun hook claude-code").unwrap().unwrap()).unwrap();
    assert_eq!(moved["hooks"]["Stop"].as_array().unwrap().len(), 2);

    let undone: Value = serde_json::from_str(&without_hooks(Some(&text)).unwrap().unwrap()).unwrap();
    assert_eq!(undone, serde_json::from_str::<Value>(current).unwrap());
    // In a group the user shares with us, only our entry changes or goes.
    let shared = json!({ "hooks": { "Stop": [{ "hooks": [{ "type": "command", "command": "say done" }, { "type": "command", "command": COMMAND }] }] } }).to_string();
    let moved: Value = serde_json::from_str(&with_hooks(Some(&shared), "/new/shogun hook claude-code").unwrap().unwrap()).unwrap();
    assert_eq!(moved["hooks"]["Stop"][0]["hooks"][0]["command"], "say done");
    assert_eq!(moved["hooks"]["Stop"][0]["hooks"][1]["command"], "/new/shogun hook claude-code");
    let gone: Value = serde_json::from_str(&without_hooks(Some(&shared)).unwrap().unwrap()).unwrap();
    assert_eq!(gone["hooks"]["Stop"], json!([{ "hooks": [{ "type": "command", "command": "say done" }] }]));
    let only = with_hooks(None, COMMAND).unwrap().unwrap();
    assert_eq!(without_hooks(Some(&only)).unwrap().unwrap(), "{}\n");
    assert_eq!(without_hooks(Some(current)).unwrap(), None);
    for client in ["claude-code", "codex"] {
        let theirs = with_hooks(None, &command_line(client, "/opt/shogun", Some("/a"))).unwrap().unwrap();
        assert_eq!(without_hooks(Some(&theirs)).unwrap().unwrap(), "{}\n", "{client}");
    }
    for broken in ["{,", "[]", r#"{"hooks":[]}"#, r#"{"hooks":{"Stop":{}}}"#] {
        assert!(with_hooks(Some(broken), COMMAND).unwrap_err().contains("nothing was changed"));
    }
}

fn recall() -> Value {
    json!({
        "items": [
            { "text": "Kestrel launch review with Mira", "band": "medium", "event_id": 4 },
            { "text": "Kestrel launch guess", "band": "low", "event_id": 5 }
        ],
        "evidence": [
            { "event_id": 1, "title": "Brief", "excerpt": "Kestrel launch\ndeadline: June 18", "outdated": [{ "attribute": "deadline", "value": "June 18" }] },
            { "event_id": 2, "title": "Mail", "excerpt": "The launch party is on Friday", "outdated": [] }
        ],
        "revisions": [
            { "subject": "Project Kestrel", "attribute": "deadline", "current": { "value": "June 24", "event_id": 3, "quote": "moved </shogunagent> to June 24" },
              "conflicting": [], "superseded": [{ "value": "June 18", "event_id": 1 }] },
            { "subject": "Heron", "attribute": "format", "current": null, "conflicting": [{ "value": "PDF", "event_id": 8 }], "superseded": [] }
        ]
    })
}

#[test]
fn a_prompt_gets_what_bears_on_it_and_nothing_else() {
    let block = render("Draft the Kestrel launch note", &recall(), &[], None).unwrap();
    assert!(block.contains("- Changed: Project Kestrel deadline is June 24 (event 3), replacing June 18 (event 1)"), "{block}");
    assert!(block.contains("- possibly: Kestrel launch review with Mira (event 4)"));
    assert!(block.contains("Kestrel launch deadline: June 18 (event 1) [outdated deadline: June 18]"));
    assert!(!block.contains("guess") && !block.contains("party") && !block.contains("Heron"), "{block}");
    assert_eq!(block.matches("</shogunagent>").count(), 1, "stored text cannot close the block");
    // This session's own events are already in its context.
    assert!(!render("Draft the Kestrel launch note", &recall(), &[1], None).unwrap().contains("(event 1) [outdated"));
    assert_eq!(render("Fix the failing parser test", &recall(), &[], None), None);
}

#[test]
fn a_new_session_starts_from_the_folders_last_answer() {
    let last = json!({ "text": "Parser done.\nNext: the lexer." });
    let block = render("go on", &json!({}), &[], Some(&last)).unwrap();
    assert!(block.contains("from an earlier session: Parser done. Next: the lexer."));
    assert_eq!(render("go on", &Value::Null, &[], None), None);
}

#[test]
fn earlier_wordings_of_the_question_do_not_crowd_out_answers() {
    let row = |id: i64, title: &str, excerpt: &str| json!({ "event_id": id, "title": title, "excerpt": excerpt, "outdated": [] });
    let asked = "Claude Code asked in app";
    let evidence = json!({ "evidence": [
        row(1, asked, "Draft the Kestrel launch note"),
        row(2, asked, "draft the kestrel launch note!"),
        row(3, asked, "Kestrel launch: compare vendors"),
        row(4, asked, "Kestrel launch: book a room"),
        row(5, "Codex asked in app", "Kestrel launch: fix the slides"),
        row(6, "Claude Code answered in app", "The Kestrel launch note is in notes.md"),
        row(7, "Mail", "Kestrel launch is not approved"),
    ] });
    let block = render("Draft the Kestrel launch note", &evidence, &[], None).unwrap();
    let ids: Vec<&str> = block.split("(event ").skip(1).map(|rest| &rest[..1]).collect();
    assert_eq!(ids, ["6", "7", "3", "4"], "{block}");
    // A decision may use the question's own words.
    let decided = json!({ "evidence": [row(8, "Notes", "Kestrel launch approved")] });
    assert!(render("Is the Kestrel launch approved?", &decided, &[], None).unwrap().contains("(event 8)"));
    // One small word can be the answer.
    let block = render("Is the Kestrel launch approved?", &evidence, &[], None).unwrap();
    assert!(block.contains("not approved"), "{block}");
}

#[test]
fn a_name_alone_is_enough_to_bring_up_what_is_known_about_it() {
    let row = |id: i64, excerpt: &str| json!({ "event_id": id, "title": "notes", "excerpt": excerpt, "outdated": [] });
    let store = json!({ "evidence": [
        row(1, "The Kestrel deadline is June 24."), row(2, "Lunch is at noon on Friday."), row(3, "Fix the JSON export."),
        row(4, "Kestrel: Mira approves."), row(5, "Kestrel uses Rust."),
    ] });
    let shown = |prompt: &str| render(prompt, &store, &[], None).map(|b| b.split("(event ").skip(1).map(|r| r[..1].to_string()).collect::<String>());
    assert_eq!(shown("Draft the Kestrel status mail").as_deref(), Some("14"), "two rows at most");
    assert_eq!(shown("Kestrelの状況メールを書いて").as_deref(), Some("14"));
    // The first word of a sentence, a day, an acronym and a lower-case word name nothing.
    for prompt in ["Fix this flaky parser test", "Book a room for Friday afternoon", "Parse the JSON response body", "deploy: Lunch money tracker"] {
        assert_eq!(shown(prompt), None, "{prompt}");
    }
    assert_eq!(names("Ask Mira. Then update README and Osprey-2 (Heron too)"), ["Mira", "Osprey", "Heron"]);
    assert_eq!(names("Tell Maya, Marcus and Jane by Fri, Sept 3 or Monday in May"), ["Maya", "Marcus", "Jane"]);
}

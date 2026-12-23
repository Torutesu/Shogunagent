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
    let only = with_hooks(None, COMMAND).unwrap().unwrap();
    assert_eq!(without_hooks(Some(&only)).unwrap().unwrap(), "{}\n");
    assert_eq!(without_hooks(Some(current)).unwrap(), None);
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

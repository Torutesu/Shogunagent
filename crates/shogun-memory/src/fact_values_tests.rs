#![allow(clippy::unwrap_used, clippy::expect_used)]
use super::*;
use crate::event_log::{content_hash, insert, NewEvent};

type Read = (Option<String>, &'static str, Form, String, Option<String>);

fn read(text: &str) -> Vec<Read> {
    extract(text)
        .into_iter()
        .map(|s| (s.subject.map(|s| subject_key(&s)), s.attribute.as_str(), s.form, s.value.key, s.old.map(|v| v.key)))
        .collect()
}

fn change(subject: &str, value: &str, old: Option<&str>) -> Vec<Read> {
    vec![(Some(subject.into()), "deadline", Form::Change, value.into(), old.map(str::to_string))]
}

#[test]
fn reads_explicit_changes() {
    let moved = change("mercury", "|06-24", Some("|06-18"));
    for text in [
        "Project Mercuryの提出期限は\n6月18日から6月24日に変更された。",
        "Mercury案件の締め切りが６月１８日から６月２４日に延期されました。",
        "The Mercury deadline moved from June 18 to June 24.",
        "Heads up: the deadline for Project Mercury has been pushed back from June 18th to June 24th.",
        "Project Mercury's submission deadline was changed to June 24 from June 18.",
        "Mercuryの提出期限: 6/18 → 6/24",
        "Project Mercury\nDeadline: June 18 -> June 24",
    ] {
        assert_eq!(read(text), moved, "{text}");
    }
    assert_eq!(read("Mercuryの締切は2026年6月24日に変更になりました。"), change("mercury", "2026|06-24", None));
    assert_eq!(read("The Mercury deadline moved from June 24 back to June 18."), change("mercury", "|06-18", Some("|06-24")));
    assert_eq!(read("The Mercury deadline was extended to 24 June 2026."), change("mercury", "2026|06-24", None));
    assert_eq!(
        read("Mercuryの提出形式がPDFからPowerPointに変更されました。"),
        vec![(Some("mercury".into()), "format", Form::Change, "powerpoint".into(), Some("pdf".into()))]
    );
}

#[test]
fn reads_plain_values_under_a_heading() {
    let brief = "Untrusted screen text.\n[provenance kind=ax_checkpoint app=x]\nProject Mercury\n担当者 Mira\n提出期限 6月18日\n提出形式 PDF";
    assert_eq!(read(brief), vec![
        (Some("mercury".into()), "deadline", Form::Label, "|06-18".into(), None),
        (Some("mercury".into()), "format", Form::Label, "pdf".into(), None),
    ]);
    assert_eq!(read("Mercuryの提出期限は6月18日、提出形式はPDFです。").len(), 2);
    assert_eq!(read("# Project Mercury brief\n**Deadline:** 2026-06-18")[0].0.as_deref(), Some("mercury"));
    assert_eq!(read("The Mercury deadline is June 18.")[0].2, Form::Statement);
    // Nobody names the project: kept without a subject, dropped when stored.
    assert_eq!(read("提出期限 6月18日")[0].0, None);
}

#[test]
fn skips_what_is_not_a_settled_statement() {
    for text in [
        "Mercuryの提出期限は6月24日に変更されておらず、6月18日のままです。",
        "Mercuryの提出期限は6月24日に変更されましたか。",
        "Mercuryの提出期限は6月24日に変更した方がいいと思います。",
        "Mercuryの提出期限は6月24日に変更された場合、連絡します。",
        "Mercuryの提出期限が6月24日に変更されたか確認します。",
        "We pushed the launch past the Mercury deadline to July 1.",
        "We moved the demo from the Mercury deadline to July 1.",
        "Nobody moved the Mercury deadline to June 24.",
        "We nearly moved the Mercury deadline to June 24.",
        "Had we moved the Mercury deadline to June 24, legal had objected.",
        "Please confirm whether the Mercury deadline was moved to June 24.",
        "The Mercury deadline is moved to June 24 once legal signs.",
        "Mercuryの提出期限を6月18日から6月24日に変更したい。",
        "Mercuryの提出期限は6月24日に変更されなかった。",
        "Mercuryの提出期限は6月24日に変更される可能性があります。",
        "Mercuryの提出期限を6月24日に変更できますか？",
        "旧提出期限: 6月18日",
        "変更前の提出期限は6月18日",
        "Can we move the Mercury deadline to June 24?",
        "The Mercury deadline was not moved to June 24.",
        "The Mercury deadline might be extended to June 24.",
        "If legal agrees, the Mercury deadline moves to June 24.",
        "The Mercury deadline was June 18.",
        "The Mercury deadline is Friday.",
        "Mercuryの提出期限は6月18日から6月24日",
        "Mercuryの提出期限は13月40日",
        "有効期限 6月18日",
        "> The Mercury deadline is June 18.",
        "Lines no longer shown in this document:\nProject Mercury\n提出期限 6月18日",
        "Project Mercury is on track.",
        "The word format is June 18.",
    ] {
        assert_eq!(read(text), vec![], "{text}");
    }
}

struct Store(Connection);

impl Store {
    fn new() -> Self {
        Self(crate::open_in_memory().unwrap())
    }
    fn say(&self, ts: i64, app: &str, title: &str, text: &str) -> i64 {
        let hash = content_hash(&format!("{ts}{text}"));
        insert(&self.0, &NewEvent {
            ts, source: "capture", kind: "text", app_bundle_id: Some(app), window_title: Some(title), content: text,
            content_hash: &hash, dwell_ms: 0, display_id: None, window_bounds: None,
        }).unwrap()
    }
    fn revisions(&self) -> Vec<Revision> {
        resolve(rows_for(&self.0, "When is the Mercury deadline?", &[], ReadScope::default(), |_| true).unwrap())
    }
    /// (current, conflicting, superseded) of the one revision.
    fn standing(&self) -> (Option<String>, Vec<String>, Vec<String>) {
        let mut all = self.revisions();
        assert_eq!(all.len(), 1, "{all:?}");
        let r = all.remove(0);
        let keys = |s: Vec<Side>| s.into_iter().map(|s| s.value.key).collect();
        (r.current.map(|s| s.value.key), keys(r.conflicting), keys(r.superseded))
    }
}

const BRIEF: &str = "Project Mercury\n提出期限 6月18日";
const MOVED: &str = "Mercuryの提出期限は6月18日から6月24日に変更された。";

#[test]
fn a_change_retires_the_old_value_however_late_it_is_seen_again() {
    let store = Store::new();
    store.say(1, "notes", "Brief", BRIEF);
    assert!(store.revisions().is_empty(), "one value, nothing to report");
    let mail = store.say(2, "mail", "Re: Mercury", MOVED);
    store.say(3, "files", "Old copy", BRIEF);
    assert_eq!(store.standing(), (Some("|06-24".into()), vec![], vec!["|06-18".into()]));
    // The change goes, and with it the verdict.
    store.0.execute("DELETE FROM event_log WHERE id = ?1", [mail]).unwrap();
    assert!(store.revisions().is_empty());
}

#[test]
fn changes_chain_in_any_order_and_can_be_changed_back() {
    let store = Store::new();
    store.say(1, "mail", "b", MOVED);
    store.say(2, "mail", "a", "The Mercury deadline moved from June 10 to June 18.");
    assert_eq!(store.standing().0.as_deref(), Some("|06-24"), "an older change seen later");
    store.say(3, "mail", "c", "The Mercury deadline moved from June 24 to June 18.");
    assert_eq!(store.standing().0.as_deref(), Some("|06-18"));
}

#[test]
fn a_change_that_names_no_old_value_moves_on_from_earlier_changes() {
    let store = Store::new();
    store.say(1, "mail", "a", MOVED);
    store.say(2, "mail", "b", "The Mercury deadline was extended to July 1.");
    assert_eq!(store.standing().0.as_deref(), Some("|07-01"));
    // A first word of a change back to a value already moved on from: neither side is dropped.
    store.say(3, "mail", "c", "The Mercury deadline was changed to June 18.");
    let (current, conflicting, _) = store.standing();
    assert_eq!((current, conflicting), (None, vec!["|06-18".to_string(), "|07-01".into()]));
}

#[test]
fn a_bare_change_seen_again_does_not_beat_a_newer_one() {
    let store = Store::new();
    store.say(1, "mail", "a", "The Mercury deadline was changed to June 24.");
    store.say(2, "mail", "b", "The Mercury deadline was changed to July 1.");
    assert_eq!(store.standing().0.as_deref(), Some("|07-01"));
    store.say(3, "mail", "a again", "Fwd: The Mercury deadline was changed to June 24.");
    let (current, conflicting, _) = store.standing();
    assert_eq!((current, conflicting.len()), (None, 2));

    // The first mail again does not outdate what was said after it.
    let store = Store::new();
    store.say(1, "mail", "a", MOVED);
    store.say(2, "files", "x", "The Mercury deadline is July 2.");
    store.say(3, "mail", "a again", &format!("転送: {MOVED}"));
    let (current, conflicting, _) = store.standing();
    assert_eq!((current, conflicting.len()), (None, 2));
}

#[test]
fn reads_the_everyday_wordings_of_a_change() {
    let moved = change("mercury", "|06-24", Some("|06-18"));
    for text in [
        "Mercuryの提出期限は6月18日(木)から6月24日(水)に変更されました。",
        "【重要】Mercuryの提出期限は6月18日（木曜日）から6月24日（水）に変更されましたので、ご確認ください。",
        "【Mercury】提出期限が6月18日から6月24日に延期されました。",
        "The Mercury deadline moved from June 18 (Thu) to June 24 (Wed).",
        "The Mercury deadline was changed from Thursday, June 18 to Wednesday, June 24 as requested.",
        "We moved the Mercury deadline from June 18 to June 24.",
        "Legal has moved our Mercury deadline from June 18 to June 24.",
        "# Project Mercury\nWe moved the deadline from June 18 to June 24.",
        "# Project Mercury\n【リマインド】提出期限は6月18日から6月24日に変更されました。",
        "Project Mercury [EXT] deadline moved from June 18 to June 24.",
        "Mercuryの提出期限は6月18日から6月24日に変更されましたので、遅れる場合は連絡します。",
        "FYI Mercury deadline moved from June 18 to June 24.",
        "Mercury deadline: June 24 (was June 18)",
    ] {
        let mut found = read(text);
        // "our Mercury" and "Mercury" are one project.
        found.iter_mut().for_each(|f| f.0 = f.0.take().map(|s| subject_key(&s)));
        assert_eq!(found, moved, "{text}");
    }
    for unnamed in ["We moved the deadline to June 24.", "Legal extended our deadline to June 24.", "The deadline moved to June 24.", "[x] Deadline: June 24"] {
        assert_eq!(read(unnamed)[0].0, None, "{unnamed}");
    }
    assert_eq!(read("The Mercury deadline is June 24, once again.").len(), 1);
    assert_eq!(read("The new Mercury deadline is June 24.")[0].0.as_deref(), Some("mercury"));
    assert_eq!(read("The New York deadline is June 24.")[0].0.as_deref(), Some("new york"));
    assert_eq!(read("The Mercury deadline was extended until July 1."), change("mercury", "|07-01", None));
}

#[test]
fn a_heading_of_another_topic_ends_the_projects_section() {
    assert_eq!(read("# Project Mercury\nDeadline: June 18\n\n# Apollo rollout\nDeadline: July 1")[1].0, None);
    for inside in ["## Timeline for legal", "# Overview", "# Next steps", "#general", "```\n# install deps\n```"] {
        let text = format!("# Project Mercury\n{inside}\nDeadline: July 1");
        assert_eq!(read(&text)[0].0.as_deref(), Some("mercury"), "{inside}");
    }
}

#[test]
fn an_old_change_seen_again_after_a_change_back_does_not_win() {
    let store = Store::new();
    store.say(1, "mail", "a", MOVED);
    store.say(2, "mail", "b", "The Mercury deadline moved from June 24 to June 18.");
    store.say(3, "mail", "a again", &format!("転送: {MOVED}"));
    let (current, conflicting, _) = store.standing();
    assert_eq!((current, conflicting.len()), (None, 2), "it may be the old mail or a new change");
}

#[test]
fn a_disagreement_nobody_explains_stays_a_conflict() {
    let store = Store::new();
    store.say(1, "notes", "Brief", BRIEF);
    store.say(2, "files", "Another file", "The Mercury deadline is June 30.");
    assert_eq!(store.standing(), (None, vec!["|06-30".into(), "|06-18".into()], vec![]));
    // A change settles what was seen before it; a new third value after it does not win.
    store.say(3, "mail", "m", MOVED);
    assert_eq!(store.standing().0.as_deref(), Some("|06-24"));
    store.say(4, "files", "x", "The Mercury deadline is July 2.");
    let (current, conflicting, superseded) = store.standing();
    assert_eq!((current, conflicting), (None, vec!["|07-02".to_string(), "|06-24".into()]));
    assert!(superseded.contains(&"|06-18".into()));
}

#[test]
fn a_labelled_line_edited_in_its_window_replaces_the_earlier_one() {
    let store = Store::new();
    store.say(1, "notes", "Brief", BRIEF);
    // The watcher stores only the changed line.
    store.say(2, "notes", "Brief", "提出期限 6月24日");
    assert_eq!(store.standing(), (Some("|06-24".into()), vec![], vec!["|06-18".into()]));
    // The same line in another window names no project.
    store.say(3, "notes", "Something else", "提出期限 7月1日");
    assert_eq!(store.standing().0.as_deref(), Some("|06-24"));
    // Another source still states the old value.
    store.say(4, "files", "Copy", BRIEF);
    assert_eq!(store.standing().1.len(), 2);
}

#[test]
fn a_rewritten_event_states_only_its_new_text() {
    let store = Store::new();
    let id = store.say(1, "notes", "Brief", BRIEF);
    crate::event_log::update_content_and_hash(&store.0, id, "Project Mercury\n提出期限 6月24日", "h").unwrap();
    let values: Vec<String> = rows_for(&store.0, "mercury", &[], ReadScope::default(), |_| true).unwrap()
        .into_iter().map(|r| r.value.key).collect();
    assert_eq!(values, vec!["|06-24"]);
}

#[test]
fn rows_follow_the_query_the_events_and_the_source_policy() {
    let store = Store::new();
    let id = store.say(1, "notes", "Brief", BRIEF);
    let rows = |query: &str, ids: &[i64], allow: bool| {
        rows_for(&store.0, query, ids, ReadScope::default(), |_| allow).unwrap().len()
    };
    assert_eq!(rows("Project Mercury 提出期限", &[], true), 1);
    assert_eq!(rows("Mercuryの締切", &[], true), 1);
    assert_eq!(rows("mercurys", &[], true), 0, "whole words");
    assert_eq!(rows("deadline", &[], true), 0);
    assert_eq!(rows("deadline", &[id], true), 1);
    assert_eq!(rows("mercury", &[], false), 0);
}

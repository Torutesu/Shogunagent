//! Lexical relevance contracts for the public recall path. Synthetic state and source
//! fixtures exercise retrieval only; no embedder or extraction model is involved.
#![cfg(feature = "db")]
#![allow(clippy::expect_used)]

use std::sync::Arc;

use serde_json::json;
use shogun_core::daemon::Db;
use shogun_mcp::ingest_api::{recall_request, RecallOutcome, RecallRequest};
use shogun_memory::event_log::NewEvent;
use shogun_memory::state::{
    CommitmentDirection, CommitmentStatus, NewCommitment, NewOpenLoop, OpenLoopKind, Provenance,
};

const NOW: i64 = 1_000_000;

fn source(db: &Db, text: &str) -> i64 {
    db.capture(&NewEvent {
        ts: NOW - 1,
        source: "capture",
        kind: "text",
        app_bundle_id: None,
        window_title: Some("Synthetic source"),
        content: text,
        content_hash: text,
        dwell_ms: 0,
        display_id: None,
        window_bounds: None,
    })
    .expect("capture source")
    .0
}

fn commitment(db: &Db, text: &str) -> (i64, i64) {
    let event_id = source(db, text);
    let id = db
        .insert_commitment(
            &NewCommitment {
                direction: CommitmentDirection::Mine,
                counterparty_id: None,
                description: text,
                due_at: None,
                status: CommitmentStatus::Open,
                project_id: None,
                confidence: 0.9,
                now: NOW,
            },
            &[Provenance::new(event_id)],
        )
        .expect("insert supported commitment");
    (id, event_id)
}

fn open_loop(db: &Db, text: &str) -> (i64, i64) {
    let event_id = source(db, text);
    let id = db
        .insert_open_loop(
            &NewOpenLoop {
                kind: OpenLoopKind::WaitingOnThem,
                description: text,
                counterparty_id: None,
                project_id: None,
                opened_at: NOW,
                confidence: 0.9,
                now: NOW,
            },
            &[Provenance::new(event_id)],
        )
        .expect("insert supported open loop");
    (id, event_id)
}

fn recall(db: &Db, query: &str) -> RecallOutcome {
    db.agent_recall(
        &recall_request(&json!({ "query": query, "budget_tokens": 4000 }))
            .expect("valid recall request"),
    )
    .expect("recall")
}

#[test]
fn unknown_natural_questions_do_not_match_typed_state_through_function_words() {
    let db = Db::open_in_memory(Arc::new(|| NOW)).expect("store");
    commitment(&db, "send the launch deck to Bob");
    open_loop(&db, "waiting for the venue confirmation from Alice");

    for query in [
        "What is the weather in Tokyo?",
        "Where is my scuba certificate?",
        "Who has the telescope?",
        "Please tell me about the volcano",
        "the and for from what where",
    ] {
        let outcome = recall(&db, query);
        assert!(
            outcome.items.is_empty(),
            "unrelated query {query:?} must not return authoritative typed items: {:?}",
            outcome.items
        );
        assert!(
            outcome.facts.is_empty() && outcome.possibly.is_empty() && outcome.evidence.is_empty(),
            "unrelated query {query:?} must not retrieve these sources: {outcome:?}"
        );
    }
}

#[test]
fn topical_natural_questions_keep_typed_ids_confidence_and_source_attribution() {
    let db = Db::open_in_memory(Arc::new(|| NOW)).expect("store");
    let (deck, deck_source) = commitment(&db, "send the launch deck to Bob");
    let (venue, venue_source) = open_loop(&db, "waiting for the venue confirmation from Alice");

    for (query, kind, id, event_id) in [
        ("launch deck", "commitment", deck, deck_source),
        (
            "When should I send the launch deck?",
            "commitment",
            deck,
            deck_source,
        ),
        (
            "What is the venue confirmation?",
            "open_loop",
            venue,
            venue_source,
        ),
    ] {
        let outcome = recall(&db, query);
        assert_eq!(outcome.items.len(), 1, "{query:?}: {:?}", outcome.items);
        let item = &outcome.items[0];
        assert_eq!((item.kind, item.id), (kind, id));
        assert_eq!(item.band, "high");
        assert_eq!(item.event_id, Some(event_id));
    }
}

#[test]
fn short_identifiers_and_japanese_subjects_remain_searchable() {
    let db = Db::open_in_memory(Arc::new(|| NOW)).expect("store");
    let (review, _) = commitment(&db, "review the PR");
    let (meeting, _) = open_loop(&db, "会議の日程を確認する");

    for (query, kind, id) in [
        ("PR", "commitment", review),
        ("会議", "open_loop", meeting),
        ("会議はいつですか", "open_loop", meeting),
    ] {
        let outcome = recall(&db, query);
        assert_eq!(outcome.items.len(), 1, "{query:?}: {:?}", outcome.items);
        assert_eq!((outcome.items[0].kind, outcome.items[0].id), (kind, id));
    }
}

#[test]
fn empty_queries_keep_the_existing_request_and_typed_recall_behavior() {
    let db = Db::open_in_memory(Arc::new(|| NOW)).expect("store");
    commitment(&db, "send the launch deck to Bob");

    for query in ["", "   "] {
        assert!(recall_request(&json!({ "query": query })).is_err());
        // Internal callers can construct the request directly; empty text must still
        // produce no typed items rather than matching every row.
        let outcome = db
            .agent_recall(&RecallRequest {
                query: query.into(),
                budget_tokens: 4000,
                include_scratch: false,
            })
            .expect("internal empty recall");
        assert!(outcome.items.is_empty());
    }
}

fn seen(db: &Db, ts: i64, title: &str, text: &str) -> i64 {
    db.capture(&NewEvent {
        ts,
        source: "capture",
        kind: "text",
        app_bundle_id: Some("com.example.Notes"),
        window_title: Some(title),
        content: text,
        content_hash: text,
        dwell_ms: 0,
        display_id: None,
        window_bounds: None,
    })
    .expect("capture")
    .0
}

#[test]
fn an_old_deadline_seen_after_its_correction_is_reported_as_outdated() {
    let db = Db::open_in_memory(Arc::new(|| NOW)).expect("store");
    let mail = seen(&db, NOW - 20, "Re: Mercury", "Project Mercuryの提出期限は\n6月18日から6月24日に変更された。");
    let old = seen(&db, NOW - 10, "Old copy", "Project Mercury\n提出期限 6月18日\n提出形式 PDF");

    let out = recall(&db, "Project Mercury 提出期限");
    assert_eq!(out.revisions.len(), 1, "{out:?}");
    let revision = &out.revisions[0];
    assert_eq!(revision.attribute, "deadline");
    let current = revision.current.as_ref().expect("one value stands");
    assert_eq!((current.value.as_str(), current.event_id), ("6月24日", mail));
    assert!(current.quote.contains("6月18日から6月24日に変更された"));
    assert_eq!(revision.superseded[0].value, "6月18日");
    assert_eq!(revision.superseded[0].event_id, old);

    let copy = out.evidence.iter().find(|e| e.event_id == old).expect("the old copy stays readable");
    assert_eq!(copy.outdated.len(), 1);
    assert_eq!((copy.outdated[0].value.as_str(), copy.outdated[0].current.as_deref()), ("6月18日", Some("6月24日")));
    assert!(out.evidence.iter().filter(|e| e.event_id != old).all(|e| e.outdated.is_empty()));
    assert_eq!(out.evidence.last().map(|e| e.event_id), Some(old), "after the sources that stand");
    // What the rules read is a report of the sources, never a fact.
    assert!(out.items.is_empty() && out.facts.is_empty() && out.possibly.is_empty());

    let tight = db
        .agent_recall(&recall_request(&json!({ "query": "Project Mercury 提出期限", "budget_tokens": 100 })).expect("request"))
        .expect("recall");
    assert!(tight.used_tokens <= 100);
    assert_eq!(tight.revisions.len(), 1, "the revision comes before the evidence it corrects");
}

#[test]
fn unexplained_disagreement_is_a_conflict_and_unrelated_recall_has_no_revisions() {
    let db = Db::open_in_memory(Arc::new(|| NOW)).expect("store");
    seen(&db, NOW - 20, "Brief", "Project Mercury\nSubmission format: PDF");
    seen(&db, NOW - 10, "Notes", "The Mercury submission format is PowerPoint.");
    let out = recall(&db, "Mercury submission format");
    assert_eq!(out.revisions.len(), 1, "{out:?}");
    assert!(out.revisions[0].current.is_none());
    assert_eq!(out.revisions[0].conflicting.len(), 2);
    assert!(out.evidence.iter().all(|e| e.outdated.is_empty()));
    assert!(recall(&db, "Where is my scuba certificate?").revisions.is_empty());
}

#[test]
fn a_word_naming_a_kind_of_row_does_not_hide_the_sources() {
    let db = Db::open_in_memory(Arc::new(|| NOW)).expect("store");
    let event = seen(&db, NOW - 10, "Notes", "Osprey ships on May 3 and Mira reviews it.");
    for query in [
        "Osprey deadline",
        "What is the status of the Osprey project?",
        "Osprey meeting",
        "Who is the Osprey contact person?",
        "Osprey brief",
        "Osprey plan by month",
        "Osprey conversation",
    ] {
        let out = recall(&db, query);
        assert!(out.evidence.iter().any(|e| e.event_id == event), "{query:?}: {out:?}");
    }
    assert!(recall(&db, "scuba project deadline").evidence.is_empty(), "still only what matches");
}

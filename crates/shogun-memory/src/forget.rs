//! The user's own view of what is stored, and taking a chosen part of it back out.
//!
//! [`maintenance::delete_since`](crate::maintenance::delete_since) empties the end of the store.
//! This removes chosen records, whatever their age, with everything that was read from them: the
//! index entries, the summaries and briefs that may quote them, and the people, projects,
//! commitments and open loops that nothing else supports. State another record also supports
//! stays, with the evidence that is left.
//!
//! What it does not reach: what was written down directly rather than read from a record (saved
//! notes, and commitments and open loops made with `state.create`), state the user pinned or edited,
//! meetings (`session::delete_meeting`
//! takes the transcript with them), and copies that left the store: exports, backups, and what an
//! agent already sent to its model.

use rusqlite::{params, Connection, Row};

use crate::actor::WriteContext;

/// Most records one page lists.
pub const MAX_PAGE: usize = 200;
/// Most records one [`forget`] removes. The store answers nothing else meanwhile (about 1 ms a
/// record), and a prompt may be waiting for it.
pub const MAX_FORGET: usize = 200;

/// Which records. Every field that is set must match.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Selection {
    pub ids: Vec<i64>,
    /// The app's bundle id or the source's name, in any letter case.
    pub app: Option<String>,
    /// Who saved it: an actor id such as `agent:codex`.
    pub writer: Option<String>,
    pub from_ms: Option<i64>,
    /// Exclusive.
    pub to_ms: Option<i64>,
}

impl Selection {
    /// Whether nothing narrows it: that would be the whole store.
    pub fn is_everything(&self) -> bool {
        *self == Self::default()
    }

    fn ids_json(&self) -> Option<String> {
        (!self.ids.is_empty()).then(|| serde_json::json!(self.ids).to_string())
    }
}

/// One stored record, as its owner sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub id: i64,
    pub ts: i64,
    pub source: String,
    pub app: Option<String>,
    pub window: Option<String>,
    pub writer: Option<String>,
    pub content: String,
}

/// What [`forget`] removed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Forgotten {
    /// The records' ids, for whoever holds copies in memory.
    pub records: Vec<i64>,
    pub people: usize,
    pub projects: usize,
    pub commitments: usize,
    pub open_loops: usize,
    /// Records that match and are still there: ask again until this is 0.
    pub remaining: usize,
    /// State that came from these records and stays because the user pinned or edited it.
    pub kept: usize,
    /// Period summaries and briefs. They are written again from what is left when they are due.
    pub summaries: usize,
}

/// Meetings are indexed as records but owned by their session, which outlives the row.
const MATCHES: &str = "(?1 IS NULL OR id IN (SELECT value FROM json_each(?1)))
    AND (?2 IS NULL OR lower(app_bundle_id) = lower(?2) OR lower(source) = lower(?2))
    AND (?3 IS NULL OR actor = ?3)
    AND (?4 IS NULL OR ts >= ?4)
    AND (?5 IS NULL OR ts < ?5)
    AND source <> 'meeting'";

fn record(row: &Row<'_>) -> rusqlite::Result<Record> {
    Ok(Record {
        id: row.get(0)?,
        ts: row.get(1)?,
        source: row.get(2)?,
        app: row.get(3)?,
        window: row.get(4)?,
        writer: row.get(5)?,
        content: row.get(6)?,
    })
}

/// How many records match, and the newest `limit` of them.
pub fn list(conn: &Connection, which: &Selection, limit: usize) -> rusqlite::Result<(usize, Vec<Record>)> {
    let ids = which.ids_json();
    let total = conn.query_row(
        &format!("SELECT count(*) FROM event_log WHERE {MATCHES}"),
        params![ids, which.app, which.writer, which.from_ms, which.to_ms],
        |row| row.get(0),
    )?;
    let limit = i64::try_from(limit.min(MAX_PAGE)).unwrap_or(0);
    let mut stmt = conn.prepare(&format!(
        "SELECT id, ts, source, app_bundle_id, window_title, actor, content FROM event_log
          WHERE {MATCHES} ORDER BY ts DESC, id DESC LIMIT ?6"
    ))?;
    let page = stmt
        .query_map(params![ids, which.app, which.writer, which.from_ms, which.to_ms, limit], record)?
        .collect::<Result<_, _>>()?;
    Ok((total, page))
}

/// Remove the first [`MAX_FORGET`] records that match, in one transaction. The caller refuses a selection that
/// [`is_everything`](Selection::is_everything).
pub fn forget(
    conn: &mut Connection,
    which: &Selection,
    now: i64,
    ctx: &WriteContext,
) -> rusqlite::Result<Forgotten> {
    let tx = conn.transaction()?;
    let doomed: Vec<(i64, i64)> = {
        let mut stmt = tx.prepare(&format!("SELECT id, ts FROM event_log WHERE {MATCHES} ORDER BY id LIMIT {MAX_FORGET}"))?;
        let rows = stmt.query_map(
            params![which.ids_json(), which.app, which.writer, which.from_ms, which.to_ms],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        rows.collect::<Result<_, _>>()?
    };
    let Some(oldest) = doomed.iter().map(|(_, ts)| *ts).min() else {
        return Ok(Forgotten::default());
    };
    let records: Vec<i64> = doomed.iter().map(|(id, _)| *id).collect();
    let ids = serde_json::json!(records).to_string();

    let threads: Vec<String> = {
        let mut stmt = tx.prepare(
            "SELECT DISTINCT thread_key FROM event_log
              WHERE thread_key IS NOT NULL AND id IN (SELECT value FROM json_each(?1))",
        )?;
        let keys = stmt.query_map([&ids], |row| row.get(0))?.collect::<Result<_, _>>()?;
        keys
    };
    let threads = serde_json::json!(threads).to_string();

    // A mail estimate was read from its thread's newest message.
    tx.execute("DELETE FROM mail_triage WHERE latest_event_id IN (SELECT value FROM json_each(?1))", [&ids])?;
    // A chat answer that cites a record quotes it.
    tx.execute(
        "DELETE FROM chat_messages WHERE json_valid(citations) AND EXISTS (
            SELECT 1 FROM json_each(citations) c
             WHERE json_extract(c.value, '$.event_id') IN (SELECT value FROM json_each(?1)))",
        [&ids],
    )?;
    let summaries = remove_summaries(&tx, &ids, oldest)?;
    let candidates = crate::maintenance::supported_by(&tx, &ids)?;

    for id in &records {
        crate::search_documents::delete_canonical_event_in(&tx, *id)?;
    }

    // As `delete_since` does: an empty thread goes, one with records left is re-dated from them and
    // loses what was written about it.
    tx.execute(
        "DELETE FROM threads WHERE thread_key IN (SELECT value FROM json_each(?1))
            AND NOT EXISTS (SELECT 1 FROM event_log e WHERE e.thread_key = threads.thread_key)",
        [&threads],
    )?;
    tx.execute(
        "UPDATE threads SET
                first_activity_at = (SELECT MIN(ts) FROM event_log e WHERE e.thread_key = threads.thread_key),
                last_activity_at = (SELECT MAX(ts) FROM event_log e WHERE e.thread_key = threads.thread_key),
                event_count = (SELECT count(*) FROM event_log e WHERE e.thread_key = threads.thread_key),
                summary = NULL, participants = NULL, updated_at = ?2
          WHERE thread_key IN (SELECT value FROM json_each(?1))",
        params![threads, now],
    )?;

    let swept = crate::maintenance::sweep_state(&tx, &candidates, i64::MAX)?;
    let mut kept = 0;
    for (table, ids) in candidates.tables() {
        kept += tx.query_row(
            &format!(
                "SELECT count(*) FROM {table} WHERE id IN (SELECT value FROM json_each(?1))
                    AND id NOT IN (SELECT state_id FROM state_provenance WHERE state_table = '{table}')"
            ),
            [serde_json::json!(ids).to_string()],
            |row| row.get::<_, usize>(0),
        )?;
    }
    for (table, ids) in swept.tables() {
        for id in ids {
            crate::state_edit::tombstone(&tx, table, *id, now, ctx)?;
        }
    }
    crate::maintenance::settle_event_ids(&tx)?;
    // The index entries of the threads and state rows that just went; their triggers only queue it.
    tx.execute(
        "DELETE FROM search_documents WHERE source_table = 'threads'
            AND source_id NOT IN (SELECT CAST(id AS TEXT) FROM threads)",
        [],
    )?;
    let remaining = tx.query_row(
        &format!("SELECT count(*) FROM event_log WHERE {MATCHES}"),
        params![which.ids_json(), which.app, which.writer, which.from_ms, which.to_ms],
        |row| row.get(0),
    )?;
    tx.commit()?;
    Ok(Forgotten {
        records,
        remaining,
        kept,
        people: swept.people.len(),
        projects: swept.projects.len(),
        commitments: swept.commitments.len(),
        open_loops: swept.open_loops.len(),
        summaries,
    })
}

/// Remove every summary that covers a doomed record, and every brief built after the oldest one:
/// a brief does not say which records it quotes, so it errs toward removing.
fn remove_summaries(tx: &Connection, ids: &str, oldest: i64) -> rusqlite::Result<usize> {
    const COVERS: &str = "EXISTS (SELECT 1 FROM event_log e
        WHERE e.id IN (SELECT value FROM json_each(?1))
          AND e.ts >= period_start_ms AND e.ts < period_end_ms)";
    tx.execute(
        &format!(
            "DELETE FROM search_documents WHERE source_table = 'period_summaries'
                AND source_id IN (SELECT CAST(id AS TEXT) FROM period_summaries WHERE {COVERS})"
        ),
        [ids],
    )?;
    tx.execute(
        &format!(
            "INSERT OR IGNORE INTO period_summary_shard_runs
                    (level, period_start_ms, period_end_ms, state, attempts, updated_at_ms)
             SELECT level, period_start_ms, period_end_ms, 'pending', 0, 0 FROM period_summaries WHERE {COVERS}"
        ),
        [ids],
    )?;
    let periods = tx.execute(&format!("DELETE FROM period_summaries WHERE {COVERS}"), [ids])?;
    tx.execute(
        &format!("UPDATE period_summary_shard_runs SET state = 'pending', failure_class = NULL WHERE {COVERS}"),
        [ids],
    )?;
    for ledger in ["brief_generation", "wrap_generation"] {
        tx.execute(&format!("DELETE FROM {ledger} WHERE input_to_ts > ?1"), [oldest])?;
    }
    tx.execute(
        "DELETE FROM search_documents WHERE source_table = 'briefs'
            AND source_id IN (SELECT date FROM briefs WHERE built_at >= ?1)",
        [oldest],
    )?;
    Ok(periods + tx.execute("DELETE FROM briefs WHERE built_at >= ?1", [oldest])?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actor::{Actor, Namespace};
    use crate::event_log::{insert_with_thread_as, NewEvent};
    use crate::state::{insert_commitment, insert_person, CommitmentDirection, CommitmentStatus, NewCommitment, NewPerson, Provenance};

    fn as_agent(id: &str) -> WriteContext {
        WriteContext { actor: Actor::agent(id).unwrap(), namespace: Namespace::World }
    }

    fn save(conn: &Connection, agent: &str, app: &str, ts: i64, text: &str) -> i64 {
        let event = NewEvent {
            ts,
            source: "harness",
            kind: "text",
            app_bundle_id: Some(app),
            window_title: None,
            content: text,
            content_hash: text,
            dwell_ms: 0,
            display_id: None,
            window_bounds: None,
        };
        insert_with_thread_as(conn, &event, Some(&format!("thread-{agent}")), &as_agent(agent)).unwrap()
    }

    fn count(conn: &Connection, sql: &str) -> i64 {
        conn.query_row(sql, [], |row| row.get(0)).unwrap()
    }

    /// Every table, index tables included, with `word` in a text column.
    fn tables_with(conn: &Connection, word: &str) -> Vec<String> {
        let mut names = conn.prepare("SELECT name FROM sqlite_master WHERE type = 'table'").unwrap();
        let names: Vec<String> = names.query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect();
        names
            .into_iter()
            .filter(|table| {
                let mut stmt = conn.prepare(&format!("SELECT * FROM \"{table}\"")).unwrap();
                let width = stmt.column_count();
                let mut rows = stmt.query([]).unwrap();
                while let Ok(Some(row)) = rows.next() {
                    for column in 0..width {
                        if let Ok(rusqlite::types::ValueRef::Text(text)) = row.get_ref(column) {
                            if String::from_utf8_lossy(text).contains(word) {
                                return true;
                            }
                        }
                    }
                }
                false
            })
            .collect()
    }

    fn commitment(conn: &mut Connection, person: Option<i64>, what: &str, evidence: &[i64]) -> i64 {
        let provenance: Vec<Provenance> = evidence.iter().map(|id| Provenance::new(*id)).collect();
        insert_commitment(
            conn,
            &NewCommitment {
                direction: CommitmentDirection::Mine,
                counterparty_id: person,
                description: what,
                due_at: None,
                status: CommitmentStatus::Open,
                project_id: None,
                confidence: 0.8,
                now: 1,
            },
            &provenance,
        )
        .unwrap()
    }

    #[test]
    fn records_are_listed_newest_first_and_narrowed() {
        let conn = crate::open_in_memory().unwrap();
        let first = save(&conn, "codex", "com.apple.Mail", 10, "one");
        let second = save(&conn, "cursor", "com.apple.Mail", 20, "two");
        let third = save(&conn, "codex", "Slack", 30, "three");
        let ids = |which: Selection| {
            let (total, page) = list(&conn, &which, MAX_PAGE).unwrap();
            assert_eq!(total, page.len());
            page.iter().map(|r| r.id).collect::<Vec<_>>()
        };
        assert_eq!(ids(Selection::default()), [third, second, first]);
        assert_eq!(ids(Selection { app: Some("COM.APPLE.MAIL".into()), ..Default::default() }), [second, first]);
        assert_eq!(ids(Selection { writer: Some("agent:codex".into()), from_ms: Some(11), ..Default::default() }), [third]);
        assert_eq!(ids(Selection { to_ms: Some(20), ..Default::default() }), [first]);
        assert_eq!(ids(Selection { ids: vec![second, 999], ..Default::default() }), [second]);
        let (total, page) = list(&conn, &Selection::default(), 1).unwrap();
        assert_eq!((total, page.len()), (3, 1));
    }

    #[test]
    fn a_record_goes_with_what_only_it_supports() {
        let mut conn = crate::open_in_memory().unwrap();
        let secret = save(&conn, "codex", "Mail", 100, "Xylophone wants the quarterly report");
        let shared = save(&conn, "codex", "Mail", 200, "Tamsin approved the budget");
        let person = |conn: &mut Connection, name: &str, evidence: &[i64]| {
            let provenance: Vec<Provenance> = evidence.iter().map(|id| Provenance::new(*id)).collect();
            insert_person(conn, &NewPerson { display_name: name, confidence: 0.9, now: 1, ..Default::default() }, &provenance).unwrap()
        };
        let gone = person(&mut conn, "Xylophone", &[secret]);
        let kept = person(&mut conn, "Tamsin", &[secret, shared]);
        // Kept by the other record, although its counterparty goes.
        let review = commitment(&mut conn, Some(gone), "review the budget", &[shared]);
        let report = commitment(&mut conn, Some(kept), "send the report to Xylophone", &[secret]);
        conn.execute(
            "INSERT INTO relations (subject_kind, subject_id, predicate, object_kind, object_id, valid_from, confidence, provenance_event_id, created_at)
             VALUES ('people', ?1, 'owns', 'commitments', ?2, 1, 0.8, ?3, 1)",
            params![kept, report, shared],
        )
        .unwrap();
        conn.execute("INSERT INTO briefs (date, payload, generated, built_at) VALUES ('1970-01-01', 'Xylophone', 0, 150), ('1969-12-31', 'x', 0, 50)", []).unwrap();
        conn.execute(
            "INSERT INTO ingest_receipts (idempotency_key_hash, actor, event_ids, created_at) VALUES ('h', 'agent:codex', ?1, 1)",
            [format!("[{secret},{shared}]")],
        )
        .unwrap();
        use crate::search_documents::{project_source_after_write, SourceRef};
        for source in [SourceRef::Person(gone), SourceRef::Person(kept), SourceRef::Commitment(review), SourceRef::Commitment(report)] {
            project_source_after_write(&conn, &source, 1);
        }
        let before = tables_with(&conn, "Xylophone");
        for table in ["event_log", "people", "commitments", "briefs", "search_documents"] {
            assert!(before.iter().any(|t| t == table), "{table} not in {before:?}");
        }

        let done = forget(&mut conn, &Selection { ids: vec![secret], ..Default::default() }, 500, &as_agent("cli")).unwrap();

        assert_eq!(
            done,
            Forgotten { records: vec![secret], people: 1, commitments: 1, summaries: 1, ..Default::default() }
        );
        assert_eq!(count(&conn, "SELECT count(*) FROM people WHERE display_name = 'Tamsin'"), 1);
        let survivor: (i64, Option<i64>) =
            conn.query_row("SELECT id, counterparty_id FROM commitments", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(survivor, (review, None));
        assert_eq!(count(&conn, "SELECT count(*) FROM relations"), 0, "its commitment is gone");
        assert_eq!(count(&conn, "SELECT count(*) FROM briefs"), 1);
        assert_eq!(count(&conn, "SELECT count(*) FROM export_tombstones"), 2);
        assert_eq!(conn.query_row("SELECT event_ids FROM ingest_receipts", [], |r| r.get::<_, String>(0)).unwrap(), format!("[{shared}]"));
        assert_eq!(count(&conn, "SELECT event_count FROM threads"), 1);
        assert_eq!(count(&conn, "SELECT count(*) FROM pragma_foreign_key_check"), 0);

        assert_eq!(tables_with(&conn, "Xylophone"), Vec::<String>::new());
    }

    #[test]
    fn a_reused_id_is_read_like_any_new_record() {
        let mut conn = crate::open_in_memory().unwrap();
        save(&conn, "codex", "Mail", 100, "kept");
        let last = save(&conn, "codex", "Mail", 200, "removed");
        conn.execute("INSERT INTO loop_update_scan (id, last_event_id) VALUES (1, ?1)", [last]).unwrap();
        forget(&mut conn, &Selection { ids: vec![last], ..Default::default() }, 500, &as_agent("cli")).unwrap();
        assert!(count(&conn, "SELECT last_event_id FROM loop_update_scan") < last);
        assert_eq!(save(&conn, "codex", "Mail", 300, "new"), last);
    }

    #[test]
    fn a_long_deletion_is_done_in_parts() {
        let mut conn = crate::open_in_memory().unwrap();
        for n in 0..=MAX_FORGET {
            save(&conn, "codex", "Mail", 100, &format!("record {n}"));
        }
        let all = Selection { writer: Some("agent:codex".into()), ..Default::default() };
        let first = forget(&mut conn, &all, 1, &as_agent("cli")).unwrap();
        assert_eq!((first.records.len(), first.remaining), (MAX_FORGET, 1));
        let second = forget(&mut conn, &all, 1, &as_agent("cli")).unwrap();
        assert_eq!((second.records.len(), second.remaining), (1, 0));
    }

    #[test]
    fn nothing_matching_changes_nothing() {
        let mut conn = crate::open_in_memory().unwrap();
        save(&conn, "codex", "Mail", 100, "kept");
        let done = forget(&mut conn, &Selection { ids: vec![77], ..Default::default() }, 1, &as_agent("cli")).unwrap();
        assert_eq!(done, Forgotten::default());
        assert_eq!(count(&conn, "SELECT count(*) FROM event_log"), 1);
        assert!(Selection::default().is_everything());
    }
}

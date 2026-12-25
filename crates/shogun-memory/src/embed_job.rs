//! Async embedding job — Warm-layer population (FR-MEM-22).
//!
//! Embedding runs off the write path: an event is durable in `event_log` immediately, and its
//! vector is computed later (tolerance 5 min, FR-MEM-22). Until then the event is found via FTS
//! only. This module owns the "which rows still need embedding" query and the batch step that
//! embeds them and stores the vectors; the runtime schedules the batches (and halves the
//! cadence in Low Power Mode, NFR-RES-04) — that scheduling is the adapter's concern, the batch
//! logic is here and testable.

use rusqlite::{params, Connection};

use crate::embed::{EmbedError, Embedder};

/// Errors from the embed job.
#[derive(Debug, thiserror::Error)]
pub enum EmbedJobError {
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("embed: {0}")]
    Embed(#[from] EmbedError),
}

/// Event ids (with their content) that need embedding in the active space, oldest first, capped
/// at `limit`: no Warm vector yet, or one written by another model (or before V102, with no model
/// recorded) — the re-embed half of a model switch. Events archived to Cold are left there.
///
/// A server asks this every minute with the store locked, so it reads `vector_models` alone: every
/// write and removal of a vector keeps that row in step, and a lookup in the vector table per
/// event took a second on 100,000 events.
pub fn pending(conn: &Connection, limit: usize) -> Result<Vec<(i64, String)>, rusqlite::Error> {
    let mut stmt = conn.prepare(
        "SELECT e.id, e.content
           FROM event_log e
           LEFT JOIN vector_models m ON m.vec_table = 'event_vec' AND m.row_id = e.id
          WHERE (m.model_id IS NULL
                 OR m.model_id IS NOT (SELECT model_id FROM embedding_space WHERE id = 1))
            AND NOT EXISTS (SELECT 1 FROM cold_embeddings c WHERE c.event_id = e.id)
          ORDER BY e.id ASC
          LIMIT ?1",
    )?;
    let rows = stmt
        .query_map(params![limit as i64], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Embed and store one batch of pending events (up to `batch`). Returns the number embedded.
/// Zero means nothing was pending. The vectors are written in a single transaction so a batch
/// is all-or-nothing.
///
/// This holds `conn` while the model runs. A server that also answers searches calls [`take`],
/// [`vectors`] and [`store`] itself, so that the connection is free in between.
pub fn embed_batch(
    conn: &mut Connection,
    embedder: &dyn Embedder,
    batch: usize,
) -> Result<usize, EmbedJobError> {
    let rows = take(conn, embedder, batch)?;
    let texts: Vec<&str> = rows.iter().map(|(_, content)| content.as_str()).collect();
    let vectors = vectors(embedder, &texts)?;
    Ok(store(conn, embedder, &rows, &vectors)?)
}

/// Up to `limit` pending events. The embedder's model becomes the store's active space first
/// ([`crate::embedding_space`]): from then on search reads only its rows, and rows another model
/// wrote are pending until re-embedded.
pub fn take(conn: &Connection, embedder: &dyn Embedder, limit: usize) -> Result<Vec<(i64, String)>, EmbedJobError> {
    crate::embedding_space::activate(conn, embedder.model_id(), embedder.dim(), now_ms())?;
    Ok(pending(conn, limit)?)
}

/// One vector per text. A missing vector or one of the wrong length is refused.
pub fn vectors(embedder: &dyn Embedder, texts: &[&str]) -> Result<Vec<Vec<f32>>, EmbedError> {
    if texts.is_empty() {
        return Ok(Vec::new());
    }
    let vectors = embedder.embed_passages(texts)?;
    if vectors.len() != texts.len() {
        return Err(EmbedError::Inference("passage count mismatch".to_owned()));
    }
    if let Some(bad) = vectors.iter().find(|v| v.len() != embedder.dim()) {
        return Err(EmbedError::Dim { expected: embedder.dim(), got: bad.len() });
    }
    Ok(vectors)
}

/// Store the vectors of `rows` in one transaction. An event that was deleted or rewritten while
/// the model ran gets none: a vector of forgotten text must not outlive it. Returns how many were
/// stored.
pub fn store(
    conn: &mut Connection,
    embedder: &dyn Embedder,
    rows: &[(i64, String)],
    vectors: &[Vec<f32>],
) -> Result<usize, rusqlite::Error> {
    let tx = conn.transaction()?;
    let mut stored = 0;
    for ((id, content), vector) in rows.iter().zip(vectors) {
        let unchanged: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM event_log WHERE id = ?1 AND content = ?2)
                AND NOT EXISTS(SELECT 1 FROM cold_embeddings WHERE event_id = ?1)",
            params![id, content],
            |row| row.get(0),
        )?;
        if unchanged {
            crate::vector::upsert_in(&tx, *id, embedder.model_id(), vector)?;
            stored += 1;
        }
    }
    tx.commit()?;
    Ok(stored)
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Drain all pending events in batches of `batch` until none remain. Returns the total embedded.
/// (The runtime normally calls [`embed_batch`] on a timer; this is for catch-up / tests.)
pub fn embed_all_pending(
    conn: &mut Connection,
    embedder: &dyn Embedder,
    batch: usize,
) -> Result<usize, EmbedJobError> {
    let mut total = 0;
    loop {
        let n = embed_batch(conn, embedder, batch)?;
        if n == 0 {
            break;
        }
        total += n;
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::embed::{MockEmbedder, E5_SMALL_DIM};
    use crate::event_log::{insert, NewEvent};

    fn add(conn: &Connection, content: &str, hash: &str) -> i64 {
        insert(
            conn,
            &NewEvent {
                ts: 1,
                source: "capture",
                kind: "text",
                app_bundle_id: None,
                window_title: None,
                content,
                content_hash: hash,
                dwell_ms: 0,
                display_id: None,
                window_bounds: None,
            },
        )
        .unwrap()
    }

    #[test]
    fn pending_lists_unembedded_events() {
        let mut conn = crate::open_in_memory().unwrap();
        add(&conn, "one", "h1");
        add(&conn, "two", "h2");
        assert_eq!(pending(&conn, 10).unwrap().len(), 2);

        let m = MockEmbedder::new(E5_SMALL_DIM);
        embed_batch(&mut conn, &m, 10).unwrap();
        assert!(pending(&conn, 10).unwrap().is_empty(), "all embedded → nothing pending");
    }

    #[test]
    fn a_rewritten_event_loses_the_vector_of_its_old_text() {
        let mut conn = crate::open_in_memory().unwrap();
        let id = add(&conn, "the old text", "h1");
        let m = MockEmbedder::new(E5_SMALL_DIM);
        assert_eq!(embed_batch(&mut conn, &m, 10).unwrap(), 1);
        crate::event_log::update_content_and_hash(&conn, id, "the new text", "h2").unwrap();
        assert_eq!(crate::vector::count(&conn).unwrap(), 0);
        assert_eq!(pending(&conn, 10).unwrap(), vec![(id, "the new text".to_string())]);
    }

    #[test]
    fn embed_batch_respects_batch_size() {
        let mut conn = crate::open_in_memory().unwrap();
        for i in 0..5 {
            add(&conn, &format!("event {i}"), &format!("h{i}"));
        }
        let m = MockEmbedder::new(E5_SMALL_DIM);
        assert_eq!(embed_batch(&mut conn, &m, 2).unwrap(), 2);
        assert_eq!(crate::vector::count(&conn).unwrap(), 2);
        assert_eq!(pending(&conn, 10).unwrap().len(), 3);
    }

    #[test]
    fn embed_all_drains_then_search_finds_via_vector() {
        let mut conn = crate::open_in_memory().unwrap();
        let id = add(&conn, "the budget review meeting notes", "h1");
        add(&conn, "unrelated chatter about weekend plans", "h2");
        let m = MockEmbedder::new(E5_SMALL_DIM);

        let embedded = embed_all_pending(&mut conn, &m, 8).unwrap();
        assert_eq!(embedded, 2);
        assert_eq!(crate::vector::count(&conn).unwrap(), 2);

        // The now-populated Warm store makes hybrid search return the semantic match.
        use crate::embed::Embedder;
        let q = m.embed_query("budget review").unwrap();
        let hits = crate::search::search_hybrid(&conn, "no_such_fts_term", Some(&q), 5).unwrap();
        assert!(hits.iter().any(|h| h.event_id == id));
    }

    /// E24: switching models re-embeds every row in place; the old model's rows are never mixed
    /// into the new space and nothing is lost.
    #[test]
    fn a_model_switch_re_embeds_instead_of_mixing() {
        use crate::embed::TestEmbedder;
        let mut conn = crate::open_in_memory().unwrap();
        for i in 0..3 {
            add(&conn, &format!("event number {i}"), &format!("s{i}"));
        }
        let first = MockEmbedder::new(E5_SMALL_DIM);
        assert_eq!(embed_all_pending(&mut conn, &first, 2).unwrap(), 3);
        assert_eq!(
            crate::embedding_space::counts(&conn, crate::embedding_space::EVENT_VEC).unwrap(),
            vec![(crate::embedding_space::UNSPECIFIED_MODEL.to_string(), 3)]
        );

        let second = TestEmbedder::new();
        assert!(pending(&conn, 10).unwrap().is_empty(), "nothing is pending before the switch");
        crate::embedding_space::activate(&conn, second.model_id(), second.dim(), 1).unwrap();
        assert_eq!(pending(&conn, 10).unwrap().len(), 3, "after the switch every row of the old model is pending");
        assert!(crate::vector::knn(&conn, &second.embed_query("event number").unwrap(), 5).unwrap().is_empty(), "the old rows are never searched in the new space");
        assert_eq!(embed_all_pending(&mut conn, &second, 2).unwrap(), 3, "every row is re-embedded");
        assert_eq!(
            crate::embedding_space::counts(&conn, crate::embedding_space::EVENT_VEC).unwrap(),
            vec![(second.model_id().to_string(), 3)]
        );
        assert_eq!(crate::vector::count(&conn).unwrap(), 3, "replaced in place, not duplicated");
        assert!(pending(&conn, 10).unwrap().is_empty());
    }

    /// E43: one space per store, and switching to the multilingual model **re-embeds** (it never
    /// refuses and never mixes). Until its job first runs, the new model's queries do not match
    /// the store's space (`Db::query_embedding` then keeps the vector lane out); from its first
    /// batch on, search reads only the rows it has re-embedded; at the end every row is in its
    /// space, replaced in place, and the cutoff search applies is the multilingual model's.
    #[test]
    fn switching_to_the_multilingual_model_re_embeds_and_never_mixes() {
        use crate::embed::{
            max_l2_distance_for, Embedder, TestEmbedder, MULTILINGUAL_E5_MAX_L2_DISTANCE, MULTILINGUAL_E5_SMALL,
            NOMIC_EMBED_TEXT_V15, STORED_DIM,
        };
        use crate::embedding_space::{active, counts, matches, EVENT_VEC};
        /// The test embedder's vectors under a real model's space id.
        struct As(&'static str);
        impl Embedder for As {
            fn dim(&self) -> usize {
                STORED_DIM
            }
            fn model_id(&self) -> &str {
                self.0
            }
            fn embed_passages(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>, EmbedError> {
                TestEmbedder::new().embed_passages(texts)
            }
            fn embed_query(&self, text: &str) -> Result<Vec<f32>, EmbedError> {
                TestEmbedder::new().embed_query(text)
            }
        }
        let (nomic, e5) = (As(NOMIC_EMBED_TEXT_V15.space_id), As(MULTILINGUAL_E5_SMALL.space_id));
        let mut conn = crate::open_in_memory().unwrap();
        add(&conn, "契約の費用は月額12万円", "ml0");
        add(&conn, "Die Reise nach Osaka ist gebucht", "ml1");
        add(&conn, "La factura llega el viernes", "ml2");
        assert_eq!(embed_all_pending(&mut conn, &nomic, 8).unwrap(), 3);
        assert_eq!(counts(&conn, EVENT_VEC).unwrap(), vec![(nomic.0.to_string(), 3)]);

        assert!(!matches(&conn, e5.model_id()).unwrap(), "the new model's query is not used before its job runs");
        assert_eq!(embed_batch(&mut conn, &e5, 1).unwrap(), 1, "the first batch switches the space");
        assert!(matches(&conn, e5.model_id()).unwrap());
        assert_eq!(
            counts(&conn, EVENT_VEC).unwrap(),
            vec![(e5.0.to_string(), 1), (nomic.0.to_string(), 2)],
            "mid-switch both models' rows exist"
        );
        let q = e5.embed_query("¿cuánto cuesta?").unwrap();
        assert_eq!(crate::vector::knn(&conn, &q, 10).unwrap().len(), 1, "but only the re-embedded row is ever searched");

        assert_eq!(embed_all_pending(&mut conn, &e5, 8).unwrap(), 2);
        assert_eq!(counts(&conn, EVENT_VEC).unwrap(), vec![(e5.0.to_string(), 3)]);
        assert_eq!(crate::vector::count(&conn).unwrap(), 3, "replaced in place");
        assert_eq!(crate::vector::knn(&conn, &q, 10).unwrap().len(), 3);
        let space = active(&conn).unwrap().unwrap();
        assert_eq!(max_l2_distance_for(&space.model_id), MULTILINGUAL_E5_MAX_L2_DISTANCE);
    }

    /// Vectors written before V102 carry no model: once an embedder runs they are re-embedded.
    #[test]
    fn unattributed_vectors_are_re_embedded() {
        let mut conn = crate::open_in_memory().unwrap();
        let id = add(&conn, "legacy vector", "legacy");
        let blob: Vec<u8> = vec![0.1f32; E5_SMALL_DIM].iter().flat_map(|f| f.to_le_bytes()).collect();
        conn.execute("INSERT INTO event_vec (rowid, embedding) VALUES (?1, ?2)", params![id, blob]).unwrap();
        let m = MockEmbedder::new(E5_SMALL_DIM);
        assert_eq!(embed_all_pending(&mut conn, &m, 8).unwrap(), 1);
        assert_eq!(
            crate::embedding_space::model_of(&conn, crate::embedding_space::EVENT_VEC, id).unwrap().as_deref(),
            Some(m.model_id())
        );
    }

    #[test]
    fn embedding_is_off_the_write_path() {
        // An event is durable and FTS-searchable immediately, before any embedding runs.
        let conn = crate::open_in_memory().unwrap();
        add(&conn, "instantly durable content", "h1");
        assert_eq!(crate::vector::count(&conn).unwrap(), 0, "no embedding yet");
        let hits = crate::search::search(&conn, "durable", 5).unwrap();
        assert_eq!(hits.len(), 1, "found via FTS while un-embedded (FR-MEM-22)");
    }
}

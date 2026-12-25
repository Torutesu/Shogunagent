//! How we execute.
//!
//! The sequence is fixed and every run does all of it: seed, generate, ingest, warm, measure,
//! summarise, write the artifact. Nothing here knows which backend it is driving, which is what
//! lets a later intervention be measured by exactly this code.

use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::time::Instant;

use spike_harness::MonoClock;

use crate::backend::{MemoryBackend, ShogunBackend};
use crate::config::BenchConfig;
use crate::metrics::{LatencySeries, LatencySummary, QualityAccumulator, WriteStats};
use crate::report::{
    BenchReport, Environment, RunMode, StorageReport, BENCHMARK_NAME, REPORT_VERSION,
};
use crate::resources::ResourceTracker;
use crate::rng::Rng;
use crate::workloads;

#[derive(Debug, thiserror::Error)]
pub enum RunError {
    #[error(transparent)]
    Config(#[from] crate::config::ConfigError),
    #[error("generated {workload:?} workload is invalid: {reason}")]
    InvalidGeneratedWorkload { workload: String, reason: String },
    #[error(
        "--db {0:?} already exists — refusing to touch it. The benchmark requires a new disposable \
         scratch directory that it can claim atomically; it creates memory-bench.sqlite and all \
         sidecars inside that directory. Pass a path that does not exist yet, or omit --db for an \
         in-memory run."
    )]
    DbPathExists(String),
    #[error(transparent)]
    Backend(#[from] crate::backend::BackendError),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("serialising report: {0}")]
    Json(#[from] serde_json::Error),
}

/// How often, in events, to take a resource reading during ingest. Frequent enough that peak RSS
/// is a real sampled peak rather than two endpoints, cheap enough not to distort the run.
const RESOURCE_SAMPLE_EVERY: usize = 500;

/// Run the benchmark end to end and return the report.
///
/// `write_report` is separate ([`persist`]) so a test can run a benchmark without touching the
/// filesystem.
pub fn run(config: &BenchConfig) -> Result<BenchReport, RunError> {
    config.validate()?;
    let workload =
        workloads::by_name(&config.workload).ok_or_else(|| RunError::InvalidGeneratedWorkload {
            workload: config.workload.clone(),
            reason: "validated workload could not be resolved".to_string(),
        })?;

    // 1. Seed and generate. The corpus exists in full before the backend is even opened, so
    //    generation cost can never leak into a write-latency measurement.
    let mut rng = Rng::new(config.seed);
    let mut generated = workload.generate(&mut rng, config.events, config.queries);

    // The generator is validated against what was *asked for*, before any slicing: a short corpus
    // here means the generator misbehaved, and that must stay a hard error.
    validate_generated_workload(config, &generated)?;

    // 1b. Slice after validation but before ingest. Before ingest because the whole point is to
    //     bound what enters the pipeline — a slice applied afterwards would measure nothing the
    //     product could act on. After validation because a slice is *supposed* to shrink the
    //     corpus, and running the generator check on its output would reject every sliced run as
    //     a generator fault (it did, until this ordering).
    //
    //     Answer-bearing facts are passed in so the report can state the recall ceiling the slice
    //     imposes; rows saved without answer retention is half a trade.
    let answer_facts: Vec<String> = generated
        .queries
        .iter()
        .flat_map(|q| q.expected.iter().cloned())
        .collect();
    let slice = crate::slicer::apply(&mut generated, &config.slice, &answer_facts);

    let clock = MonoClock::new();
    let mut resources = ResourceTracker::new();
    resources.sample(clock.elapsed_ns());

    // 2. Open a fresh store. The caller's path is claimed as a directory in one atomic operation;
    //    SQLite only sees a child path inside that directory. There is no check/open gap in which
    //    another process can place a personal DB where the benchmark is about to migrate and write.
    //    Fresh also means never cleared: a `DELETE FROM` leaves high-water and freelist pages that
    //    would make storage numbers meaningless.
    let in_memory = config.db_path.is_none();
    let mut backend = match &config.db_path {
        Some(p) => ShogunBackend::open(claim_scratch_db(p)?)?,
        None => ShogunBackend::in_memory()?,
    };
    // One field separates the arms of the A/B: 0.0 is the shipped ranking exactly.
    backend.recency_weight = config.recency_weight;
    backend.search_path = config.search_path;
    backend.embedder = config.embedder.clone();
    backend.vector_cutoff = config.vector_cutoff;
    // Past the newest event in the corpus (see `ShogunBackend::now_ms`).
    backend.now_ms = generated.events.iter().map(|e| e.ts).max().unwrap_or(0) + 1;
    let initial_size = backend.size()?;

    // 3. Ingest, timing each write individually.
    let mut write_latency = LatencySeries::new();
    let mut fact_of: HashMap<i64, String> = HashMap::with_capacity(generated.events.len());
    // Text length of the row behind each event id, so the context a query hands back can be
    // sized without reading the database again (`QualitySummary::evidence_tokens_per_query`).
    let mut chars_of: HashMap<i64, usize> = HashMap::with_capacity(generated.events.len());
    let mut writes = WriteStats {
        submitted: 0,
        deduplicated: 0,
        wrong_merges: 0,
        failed: 0,
        rows_after: 0,
        unique_facts: generated.unique_facts() as u64,
        duplicate_events: generated.duplicate_events() as u64,
    };

    // Central config validation rejects zero for CLI and direct library callers alike.
    let batch = config.write_batch;
    let mut open_batch = false;
    for (i, ev) in generated.events.iter().enumerate() {
        if i % batch == 0 {
            if open_batch {
                backend.commit_batch()?;
            }
            backend.begin_batch()?;
            open_batch = true;
        }
        let t = Instant::now();
        let outcome = backend.write(ev);
        let elapsed = t.elapsed();
        writes.submitted += 1;
        match outcome {
            Ok(o) => {
                write_latency.record_ns(elapsed.as_nanos() as u64);
                if o.deduplicated {
                    writes.deduplicated += 1;
                    // The workload knows which fact this event carries and the first writer of a
                    // row owns the mapping, so every reported merge is checkable: a merge onto a
                    // row holding a different fact destroyed information, and must be counted
                    // against the backend rather than into its collapse rate (issue #221).
                    if fact_of.get(&o.event_id) != Some(&ev.fact_id) {
                        writes.wrong_merges += 1;
                    }
                }
                // First writer of a row owns the mapping. A correct duplicate resolves to the same
                // row and carries the same fact, so re-inserting would be a no-op; a wrong merge
                // keeps the original owner, which is the fact the row's text actually carries.
                fact_of
                    .entry(o.event_id)
                    .or_insert_with(|| ev.fact_id.clone());
                chars_of
                    .entry(o.event_id)
                    .or_insert_with(|| ev.content.chars().count());
            }
            // A failed write's latency is not a write latency; counting it would let an error path
            // that fails instantly flatter the p95.
            Err(_) => writes.failed += 1,
        }
        if i % RESOURCE_SAMPLE_EVERY == 0 {
            resources.sample(clock.elapsed_ns());
        }
    }
    if open_batch {
        backend.commit_batch()?;
    }
    writes.rows_after = backend.count()?;
    resources.sample(clock.elapsed_ns());

    // 3b. The vector lane's index (E24): embedded after ingest, outside every timed section, as
    //     the product does it off the write path. A no-op on a lexical run.
    backend.embed_corpus()?;

    // 4. Warm up. These queries run against the finished corpus and their latencies are dropped —
    //    the first query after a bulk load pays for page-cache misses the next thousand do not.
    for i in 0..config.warmup {
        if let Some(q) = generated.queries.get(i % generated.queries.len().max(1)) {
            let _ = backend.search(&q.ask, config.k);
        }
    }

    // 5. Measure retrieval.
    let mut query_latency = LatencySeries::new();
    let mut quality = QualityAccumulator::new();
    for (i, q) in generated.queries.iter().enumerate() {
        let t = Instant::now();
        let result = backend.search(&q.ask, config.k);
        let elapsed = t.elapsed();
        match result {
            Ok(ids) => {
                query_latency.record_ns(elapsed.as_nanos() as u64);
                quality.record_evidence_chars(
                    ids.iter().filter_map(|id| chars_of.get(id)).sum::<usize>(),
                );
                quality.record(&ids, &fact_of, &q.expected, &q.superseded);
            }
            Err(_) => quality.record_failure(),
        }
        if i % RESOURCE_SAMPLE_EVERY == 0 {
            resources.sample(clock.elapsed_ns());
        }
    }

    // 6. Close out.
    resources.sample(clock.elapsed_ns());
    let final_size = backend.size()?;
    let query_summary = LatencySummary::of(&query_latency);
    let quality = quality.summary(config.k);
    let mode = RunMode {
        // Lexical unless the run carries an embedder (E24, `--embedder`): then every query is
        // embedded and the vector lane is fused in. The report names the model (`embedding`), and
        // lexical and hybrid numbers are never compared to each other.
        semantic: config.embedder.is_some(),
        in_memory,
    };
    let environment = Environment::detect();
    let validity = crate::report::MeasurementValidity::assess(
        &writes,
        &quality,
        &environment,
        &config.workload,
    );
    let slo = BenchReport::slo_for(query_summary, mode, environment.profile, validity.valid);

    Ok(BenchReport {
        benchmark: BENCHMARK_NAME,
        version: REPORT_VERSION,
        config: config.clone(),
        slice,
        // What the generator actually produced. A workload can plan fewer queries than were asked
        // for (`clean` plants at most one per event), and a report that only echoed the request
        // would overstate the run (issue #221).
        generated_events: generated.events.len(),
        generated_queries: generated.queries.len(),
        environment,
        mode,
        embedding: config.embedder.as_ref().map(|embedder| embedder.model_ref()),
        backend: backend.name(),
        validity,
        write_amplification: writes.write_amplification(),
        duplicate_collapse_rate: writes.duplicate_collapse_rate(),
        writes,
        write_latency: LatencySummary::of(&write_latency),
        query_latency: query_summary,
        quality,
        resources: resources.summary(),
        storage: StorageReport {
            initial_logical_bytes: initial_size.logical_bytes,
            final_logical_bytes: final_size.logical_bytes,
            final_file_bytes: final_size.file_bytes,
            bytes_per_row: (writes.rows_after > 0)
                .then_some(final_size.logical_bytes as f64 / writes.rows_after as f64),
        },
        slo,
        wall_seconds: clock.elapsed_ns() as f64 / 1e9,
    })
}

fn validate_generated_workload(
    config: &BenchConfig,
    generated: &crate::workload::GeneratedWorkload,
) -> Result<(), RunError> {
    if generated.events.len() != config.events {
        return Err(RunError::InvalidGeneratedWorkload {
            workload: config.workload.clone(),
            reason: format!(
                "requested {} events but generator produced {}",
                config.events,
                generated.events.len()
            ),
        });
    }
    if generated.queries.is_empty() {
        return Err(RunError::InvalidGeneratedWorkload {
            workload: config.workload.clone(),
            reason: "generator produced no queries".to_string(),
        });
    }
    if config.workload == "temporal" {
        let expected_queries = config
            .queries
            .min(crate::workloads::temporal_project_count());
        if generated.queries.len() != expected_queries
            || generated
                .queries
                .iter()
                .any(|query| query.superseded.is_empty())
        {
            return Err(RunError::InvalidGeneratedWorkload {
                workload: config.workload.clone(),
                reason: format!(
                    "expected {expected_queries} queries with superseded history, got {} total",
                    generated.queries.len()
                ),
            });
        }
    }

    // The same class of check for the workloads added after `temporal`: each one is defined by a
    // property of its query set, and a generator that quietly stopped producing that property
    // would still run and still report a number. These turn that into a failed run instead.
    let violation = match config.workload.as_str() {
        "abstention" => generated
            .queries
            .iter()
            .any(|q| !q.expected.is_empty() || !q.superseded.is_empty())
            .then_some("every abstention query must be unanswerable (no expected, no superseded)"),
        "multi-session" => generated
            .queries
            .iter()
            .any(|q| q.expected.len() < 2)
            .then_some("every multi-session query must need at least two facts combined"),
        "preference" => generated
            .queries
            .iter()
            .any(|q| q.expected.len() != 1 || q.superseded.is_empty())
            .then_some("every preference query needs one habitual answer and its exceptions"),
        "redundant" => {
            // The point of this corpus is that facts repeat. If they stopped repeating it would
            // silently become `clean` and the slicer numbers would describe the wrong thing.
            (generated.duplicate_events() == 0)
                .then_some("redundant corpus generated no repeated facts")
        }
        _ => None,
    };
    if let Some(reason) = violation {
        return Err(RunError::InvalidGeneratedWorkload {
            workload: config.workload.clone(),
            reason: reason.to_string(),
        });
    }
    Ok(())
}

/// Atomically claim the entire namespace SQLite will use.
///
/// A file-level `exists()` check followed by SQLite open is unsafe: another process can put a DB
/// at the path between those operations. Directory creation has create-new semantics, and keeping
/// DB/WAL/SHM beneath the owned directory avoids a second race across sidecar names.
fn claim_scratch_db(path: &str) -> Result<PathBuf, RunError> {
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    match builder.create(path) {
        Ok(()) => Ok(std::path::Path::new(path).join("memory-bench.sqlite")),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            Err(RunError::DbPathExists(path.to_string()))
        }
        Err(error) => Err(RunError::Io(error)),
    }
}

/// Write the report under `out_dir` and return the file path.
///
/// The filename carries every result-changing runtime knob and mode needed to distinguish nearby
/// runs. Existing artifacts are never opened for writing: a repeated run gets an atomic `-runN`
/// suffix instead.
pub fn persist(report: &BenchReport, out_dir: &str) -> Result<std::path::PathBuf, RunError> {
    report.config.validate()?;
    std::fs::create_dir_all(out_dir)?;
    let storage = if report.mode.in_memory {
        "memory"
    } else {
        "disk"
    };
    let retrieval = if report.mode.semantic {
        "hybrid"
    } else {
        "lexical"
    };
    let stem = format!(
        "{}-{}e-{}q-k{}-warm{}-batch{}-seed{}-{storage}-{retrieval}",
        report.config.workload,
        report.config.events,
        report.config.queries,
        report.config.k,
        report.config.warmup,
        report.config.write_batch,
        report.config.seed,
    );
    let json = report.to_json()?;

    for attempt in 0..10_000usize {
        let name = if attempt == 0 {
            format!("{stem}.json")
        } else {
            format!("{stem}-run{}.json", attempt + 1)
        };
        let path = std::path::Path::new(out_dir).join(name);
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut file) => {
                file.write_all(json.as_bytes())?;
                file.sync_all()?;
                return Ok(path);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(RunError::Io(error)),
        }
    }

    Err(RunError::Io(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        format!("report namespace exhausted for {stem:?} under {out_dir:?}"),
    )))
}

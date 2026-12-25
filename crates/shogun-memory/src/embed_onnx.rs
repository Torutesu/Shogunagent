//! The ONNX-backed embedder (on-device, no cloud embedding API), driven by a
//! [`crate::embed::ModelSpec`]: the server's default [`crate::embed::NOMIC_EMBED_TEXT_V15`]
//! (feature `embed-local`, E24) or the opt-in multilingual model
//! [`crate::embed::MULTILINGUAL_E5_SMALL`] (E43). Feature-gated behind `onnx` — see Cargo.toml.
//!
//! Nothing here downloads anything: the model files come from `shogun models fetch` (an explicit
//! operator step) and the ONNX Runtime library is resolved at run time (`load-dynamic`). Without
//! either, loading fails with an `Err` and search stays lexical.
//!
//! Four details are easy to get wrong and would silently degrade retrieval rather than fail:
//!
//! * **Task prefixes.** e5 is trained with `query:` / `passage:`, nomic with `search_query:` /
//!   `search_document:`; accuracy drops noticeably without them, in a way nothing surfaces as an
//!   error. They come from the spec.
//! * **Matryoshka truncation.** nomic v1.5 is layer-normalised before its 768-wide output is cut
//!   to the stored 384, then re-normalised; truncating without the layer norm skews the prefix.
//! * **Mean pooling over the attention mask.** Padding tokens must not be averaged in, or every
//!   short text drifts toward the padding vector.
//! * **L2 normalisation.** Cosine similarity — and the vector store's distance — assume unit
//!   vectors.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use ort::session::{builder::GraphOptimizationLevel, Session};
use ort::value::Value;
use tokenizers::Tokenizer;

use crate::embed::{EmbedError, Embedder, ModelSpec, Pooling, MULTILINGUAL_E5_SMALL};

// `ort` is built in `load-dynamic` mode: nothing is linked at build time and the runtime library is
// resolved by `dlopen` at first use. Two problems come with that, and both bite here rather than in
// ort:
//
// 1. A bare `dlopen("libonnxruntime.dylib")` searches /usr/local/lib and /usr/lib — **not**
//    /opt/homebrew/lib, which is where `brew install onnxruntime` puts it on Apple Silicon. So the
//    documented setup steps end in a failure to load a model that is perfectly fine.
// 2. When it cannot find the library, ort **panics** instead of returning an error. A caller that
//    carefully handles a load failure — like the desktop app, which is supposed to fall back to
//    lexical search — dies anyway. That breaks the rule that a missing model degrades rather than
//    interrupts.
//
// Resolving the path before ort is touched fixes the first, and refusing up front when there is
// nothing to resolve fixes the second by keeping the failure a `Result`.

#[cfg(target_os = "macos")]
const RUNTIME_LIB: &str = "libonnxruntime.dylib";
#[cfg(not(target_os = "macos"))]
const RUNTIME_LIB: &str = "libonnxruntime.so";

/// Directories searched when `ORT_DYLIB_PATH` is unset, in order.
const RUNTIME_DIRS: &[&str] = &[
    "/opt/homebrew/lib", // Homebrew on Apple Silicon — the one a bare dlopen misses
    "/usr/local/lib",    // Homebrew on Intel, and manual installs
    "/opt/local/lib",    // MacPorts
    "/usr/lib",
    "/usr/lib64",
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    "/usr/lib/x86_64-linux-gnu", // Debian and Ubuntu packages
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    "/usr/lib/aarch64-linux-gnu",
];

#[cfg(target_os = "macos")]
const GET_RUNTIME: &str = "`shogun models runtime`, or `brew install onnxruntime`";
#[cfg(not(target_os = "macos"))]
const GET_RUNTIME: &str = "`shogun models runtime`";

/// Microsoft's own build of the ONNX Runtime for one platform, pinned like a model file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RuntimePin {
    /// The release archive's name without `.tgz`, which is also its top folder.
    pub archive: &'static str,
    pub archive_sha256: &'static str,
    /// The library in the archive's `lib/`.
    pub library: &'static str,
    pub library_sha256: &'static str,
}

/// The version `ort` is built for (its minor version must match).
pub const RUNTIME_VERSION: &str = "1.22.0";

/// The runtime for this platform, where Microsoft publishes one that a release of ours runs on.
pub const RUNTIME: Option<RuntimePin> = if cfg!(all(target_os = "linux", target_env = "gnu", target_arch = "x86_64")) {
    Some(RuntimePin {
        archive: "onnxruntime-linux-x64-1.22.0",
        archive_sha256: "8344d55f93d5bc5021ce342db50f62079daf39aaafb5d311a451846228be49b3",
        library: "libonnxruntime.so.1.22.0",
        library_sha256: "3da6146e14e7b8aaec625dde11d6114c7457c87a5f93d744897da8781e35c673",
    })
} else if cfg!(all(target_os = "linux", target_env = "gnu", target_arch = "aarch64")) {
    Some(RuntimePin {
        archive: "onnxruntime-linux-aarch64-1.22.0",
        archive_sha256: "bb76395092d150b52c7092dc6b8f2fe4d80f0f3bf0416d2f269193e347e24702",
        library: "libonnxruntime.so.1.22.0",
        library_sha256: "0afd69a0ae38c5099fd0e8604dda398ac43dee67cd9c6394b5142b19e82528de",
    })
} else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
    Some(RuntimePin {
        archive: "onnxruntime-osx-arm64-1.22.0",
        archive_sha256: "cab6dcbd77e7ec775390e7b73a8939d45fec3379b017c7cb74f5b204c1a1cc07",
        library: "libonnxruntime.1.22.0.dylib",
        library_sha256: "2b885992d3d6fa4130d39ec84a80d7504ff52750027c547bb22c86165f19406a",
    })
} else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
    Some(RuntimePin {
        archive: "onnxruntime-osx-x86_64-1.22.0",
        archive_sha256: "e4ec94a7696de74fb1b12846569aa94e499958af6ffa186022cfde16c9d617f0",
        library: "libonnxruntime.1.22.0.dylib",
        library_sha256: "283e595e61cf65df7a6b1d59a1616cbd35c8b6399dd90d799d99b71a3ff83160",
    })
} else {
    None
};

/// Decide which runtime library to load. Pure: `exists` is injected so the decision is testable
/// without a filesystem or an installed runtime.
///
/// An explicit `ORT_DYLIB_PATH` always wins — but it is still checked, because a stale value would
/// otherwise reach ort and panic, which is exactly the failure mode this function exists to remove.
/// Only developer-machine locations are searched: nothing ships a runtime inside the app any more
/// (#237), so there is no bundle to look in.
fn resolve_runtime(
    explicit: Option<PathBuf>,
    exists: impl Fn(&Path) -> bool,
) -> Result<PathBuf, String> {
    if let Some(p) = explicit {
        return if exists(&p) {
            Ok(p)
        } else {
            Err(format!("ORT_DYLIB_PATH points at a missing file: {}", p.display()))
        };
    }
    RUNTIME_DIRS
        .iter()
        .map(|d| Path::new(d).join(RUNTIME_LIB))
        .find(|p| exists(p))
        .ok_or_else(|| {
            format!(
                "{RUNTIME_LIB} not found (looked in {}) — install the ONNX Runtime \
                 ({GET_RUNTIME}) or set ORT_DYLIB_PATH",
                RUNTIME_DIRS.join(", ")
            )
        })
}

/// Load the runtime library; `Err` says what is wrong with it or how to get one.
pub fn ensure_runtime() -> Result<(), String> {
    // Empty is how a remembered path is cleared (`ORT_DYLIB_PATH= shogun start`).
    let explicit = std::env::var_os("ORT_DYLIB_PATH").filter(|path| !path.is_empty()).map(PathBuf::from);
    let already_set = explicit.is_some();
    let path = resolve_runtime(explicit, |p| p.exists())?;
    if !already_set {
        // Set once, at load time, on the thread that is about to build the session — before any
        // background embedding job exists to read it.
        std::env::set_var("ORT_DYLIB_PATH", &path);
    }
    // ort panics on a library it cannot open and on one older than it was built for, such as a
    // distribution's: that must not take the server with it, nor print a stack trace. The hook is
    // swapped for the moment of the load, which a process does once, before it serves.
    let report = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let loaded = std::panic::catch_unwind(|| { ort::api(); });
    std::panic::set_hook(report);
    loaded.map_err(|_| {
        format!(
            "the ONNX Runtime at {} cannot be used here: it must be 1.22 or later and built for this machine. Get one \
             with {GET_RUNTIME}. If ORT_DYLIB_PATH names this one, clear it: `ORT_DYLIB_PATH= shogun start`",
            path.display()
        )
    })
}

/// A loaded ONNX embedding model.
///
/// The session is behind a `Mutex` because `Embedder` takes `&self` (so it can be shared as
/// `Arc<dyn Embedder>`) while ORT's `run` needs `&mut`. Embedding happens on the background job,
/// never on the capture write path, so the lock is not on anything latency-critical.
pub struct OnnxEmbedder {
    session: Mutex<Session>,
    tokenizer: Tokenizer,
    spec: &'static ModelSpec,
}

impl OnnxEmbedder {
    /// Load ShogunAI's developer model (multilingual-e5-small) from disk. Kept for the developer
    /// opt-in and `tests/retrieval_eval.rs`; the server loads its spec with [`Self::load_dir`].
    pub fn load(model: impl AsRef<Path>, tokenizer: impl AsRef<Path>) -> Result<Self, EmbedError> {
        Self::load_spec(&MULTILINGUAL_E5_SMALL, model, tokenizer)
    }

    /// Load `spec`'s files from the directory `shogun models fetch` wrote them to.
    pub fn load_dir(spec: &'static ModelSpec, dir: impl AsRef<Path>) -> Result<Self, EmbedError> {
        let dir = dir.as_ref();
        let model = dir.join(spec.onnx_file().unwrap_or("model.onnx"));
        let tokenizer = dir.join("tokenizer.json");
        if !model.is_file() || !tokenizer.is_file() {
            return Err(EmbedError::NotLoaded);
        }
        Self::load_spec(spec, model, tokenizer)
    }

    /// The spec this embedder runs.
    pub fn spec(&self) -> &'static ModelSpec {
        self.spec
    }

    /// Load a model and its tokenizer from disk.
    ///
    /// `model` is the `.onnx` file, `tokenizer` the matching `tokenizer.json` — they must be from
    /// the same model, since a mismatched vocabulary produces confident nonsense rather than an
    /// error.
    pub fn load_spec(
        spec: &'static ModelSpec,
        model: impl AsRef<Path>,
        tokenizer: impl AsRef<Path>,
    ) -> Result<Self, EmbedError> {
        ensure_runtime().map_err(EmbedError::Inference)?;
        let mut tokenizer = Tokenizer::from_file(tokenizer.as_ref())
            .map_err(|e| EmbedError::Inference(format!("tokenizer: {e}")))?;
        // Truncate inside the tokenizer so the closing special token survives a long input.
        tokenizer
            .with_truncation(Some(tokenizers::TruncationParams {
                max_length: spec.max_tokens,
                ..Default::default()
            }))
            .map_err(|e| EmbedError::Inference(format!("tokenizer truncation: {e}")))?;
        let model = model.as_ref().to_path_buf();
        // Belt and braces around the one thing that can still abort the process: ort panics on
        // several load failures (a wrong-architecture library, a corrupt graph) rather than
        // returning them. Nothing here is reused after a panic — the error is returned and the
        // caller stays on lexical search — so unwinding out of ort is safe to absorb.
        let session = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            Session::builder()
                .and_then(|b| b.with_optimization_level(GraphOptimizationLevel::Level3))
                // One thread: this runs on a background job and must not fight the capture daemon
                // or the UI for cores (the idle-CPU SLO is 5%).
                .and_then(|b| b.with_intra_threads(1))
                .and_then(|b| b.commit_from_file(&model))
        }))
        .map_err(|_| EmbedError::Inference("onnx runtime aborted while loading the model".into()))?
        .map_err(|e| EmbedError::Inference(format!("session: {e}")))?;
        Ok(Self { session: Mutex::new(session), tokenizer, spec })
    }

    /// Embed a batch of already-prefixed texts.
    fn embed_prepared(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, EmbedError> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let encodings = self
            .tokenizer
            .encode_batch(texts.iter().map(String::as_str).collect::<Vec<_>>(), true)
            .map_err(|e| EmbedError::Inference(format!("encode: {e}")))?;
        let batch = encodings.len();
        let seq = encodings.iter().map(|e| e.get_ids().len()).max().unwrap_or(0);
        if seq == 0 {
            return Err(EmbedError::Inference("empty tokenization".into()));
        }

        // Pad to a rectangular batch, keeping the mask so padding can be excluded from the mean.
        let mut ids = vec![0i64; batch * seq];
        let mut mask = vec![0i64; batch * seq];
        let types = vec![0i64; batch * seq];
        for (r, enc) in encodings.iter().enumerate() {
            for (c, (&id, &m)) in
                enc.get_ids().iter().zip(enc.get_attention_mask().iter()).enumerate()
            {
                ids[r * seq + c] = id as i64;
                mask[r * seq + c] = m as i64;
            }
        }

        let shape = [batch, seq];
        let id_t = Value::from_array((shape, ids)).map_err(inference)?;
        let mask_t = Value::from_array((shape, mask.clone())).map_err(inference)?;
        let type_t = Value::from_array((shape, types)).map_err(inference)?;

        let mut session = self
            .session
            .lock()
            .map_err(|_| EmbedError::Inference("embedder lock poisoned".into()))?;
        // Some e5 exports take token_type_ids and some don't. Ask the model which it wants rather
        // than running it and catching the failure: a failed run is indistinguishable from a real
        // inference error, and would turn a shape mismatch into a silent fallback.
        let wants_types = session.inputs.iter().any(|i| i.name == "token_type_ids");
        let outputs = if wants_types {
            session.run(ort::inputs![
                "input_ids" => id_t,
                "attention_mask" => mask_t,
                "token_type_ids" => type_t,
            ])
        } else {
            session.run(ort::inputs![
                "input_ids" => id_t,
                "attention_mask" => mask_t,
            ])
        }
        .map_err(inference)?;

        let (out_shape, data) = outputs[0].try_extract_tensor::<f32>().map_err(inference)?;
        // last_hidden_state: [batch, seq, hidden]
        if out_shape.len() != 3 {
            return Err(EmbedError::Inference(format!("unexpected output rank {}", out_shape.len())));
        }
        let hidden = out_shape[2] as usize;
        if hidden != self.spec.native_dim {
            return Err(EmbedError::Dim { expected: self.spec.native_dim, got: hidden });
        }

        let mut out = Vec::with_capacity(batch);
        for r in 0..batch {
            let mut sum = vec![0f32; hidden];
            let mut kept = 0f32;
            for c in 0..seq {
                if mask[r * seq + c] == 0 {
                    continue; // padding must not pull the mean toward the pad vector
                }
                kept += 1.0;
                let base = (r * seq + c) * hidden;
                for (h, s) in sum.iter_mut().enumerate() {
                    *s += data[base + h];
                }
            }
            match self.spec.pooling {
                Pooling::Mean if kept > 0.0 => {
                    for s in sum.iter_mut() {
                        *s /= kept;
                    }
                }
                Pooling::Mean => {}
            }
            out.push(finish(sum, self.spec));
        }
        Ok(out)
    }
}

/// Pooled vector → stored vector: the Matryoshka steps the spec asks for, then unit length.
fn finish(mut pooled: Vec<f32>, spec: &ModelSpec) -> Vec<f32> {
    if spec.layer_norm_before_truncate {
        layer_norm(&mut pooled);
    }
    pooled.truncate(spec.stored_dim);
    l2_normalize(&mut pooled);
    pooled
}

/// Layer normalisation without learned scale or shift (`F.layer_norm(x, (d,))`, eps 1e-5).
fn layer_norm(v: &mut [f32]) {
    if v.is_empty() {
        return;
    }
    let n = v.len() as f32;
    let mean = v.iter().sum::<f32>() / n;
    let var = v.iter().map(|x| (x - mean) * (x - mean)).sum::<f32>() / n;
    let denom = (var + 1e-5).sqrt();
    for x in v.iter_mut() {
        *x = (*x - mean) / denom;
    }
}

fn inference<E: std::fmt::Display>(e: E) -> EmbedError {
    EmbedError::Inference(e.to_string())
}

/// Scale to unit length. Cosine similarity and the vector store both assume it; a zero vector is
/// left alone rather than dividing by zero.
fn l2_normalize(v: &mut [f32]) {
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > f32::EPSILON {
        for x in v.iter_mut() {
            *x /= norm;
        }
    }
}

impl Embedder for OnnxEmbedder {
    fn dim(&self) -> usize {
        self.spec.stored_dim
    }

    fn model_id(&self) -> &str {
        self.spec.space_id
    }

    fn embed_passages(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>, EmbedError> {
        let prepared: Vec<String> =
            texts.iter().map(|t| format!("{}{t}", self.spec.passage_prefix)).collect();
        self.embed_prepared(&prepared)
    }

    fn embed_query(&self, text: &str) -> Result<Vec<f32>, EmbedError> {
        let prepared = vec![format!("{}{text}", self.spec.query_prefix)];
        self.embed_prepared(&prepared)?
            .into_iter()
            .next()
            .ok_or_else(|| EmbedError::Inference("no vector returned".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalisation_makes_a_unit_vector() {
        let mut v = vec![3.0, 4.0];
        l2_normalize(&mut v);
        assert!((v[0] - 0.6).abs() < 1e-6 && (v[1] - 0.8).abs() < 1e-6);
        let len = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        assert!((len - 1.0).abs() < 1e-6);
    }

    /// nomic's Matryoshka recipe: layer-norm the full vector, keep the prefix, re-normalise.
    #[test]
    fn matryoshka_finish_layer_norms_truncates_and_normalises() {
        let spec = &crate::embed::NOMIC_EMBED_TEXT_V15;
        let pooled: Vec<f32> = (0..spec.native_dim).map(|i| (i % 7) as f32 + 0.5).collect();
        let out = finish(pooled.clone(), spec);
        assert_eq!(out.len(), spec.stored_dim);
        let len = out.iter().map(|x| x * x).sum::<f32>().sqrt();
        assert!((len - 1.0).abs() < 1e-5);
        // Without the layer norm the prefix differs: the step is not a no-op.
        let mut plain = pooled;
        plain.truncate(spec.stored_dim);
        l2_normalize(&mut plain);
        assert!(out.iter().zip(&plain).any(|(a, b)| (a - b).abs() > 1e-3));
        // e5 keeps its native 384 untouched apart from normalisation.
        let e5 = finish(vec![3.0, 4.0], &MULTILINGUAL_E5_SMALL);
        assert!((e5[0] - 0.6).abs() < 1e-6 && (e5[1] - 0.8).abs() < 1e-6);
    }

    #[test]
    fn a_missing_model_directory_is_not_loaded() {
        let err = OnnxEmbedder::load_dir(&crate::embed::NOMIC_EMBED_TEXT_V15, "/nonexistent/models");
        assert!(matches!(err, Err(EmbedError::NotLoaded)));
    }

    /// End-to-end against the real default model (nomic-embed-text-v1.5) and runtime. Ignored: CI
    /// has neither. `shogun models fetch` writes the directory.
    ///   ORT_DYLIB_PATH=…/libonnxruntime.so SHOGUN_EMBED_MODEL_DIR=…/nomic-embed-text-v1.5 \
    ///     cargo test -p shogun-memory --features embed-local -- --ignored nomic --nocapture
    #[test]
    #[ignore = "needs the fetched model and an ONNX Runtime; set SHOGUN_EMBED_MODEL_DIR"]
    fn the_real_nomic_model_ranks_the_answer_above_unrelated_text() {
        let Ok(dir) = std::env::var("SHOGUN_EMBED_MODEL_DIR") else {
            return;
        };
        let e = OnnxEmbedder::load_dir(&crate::embed::NOMIC_EMBED_TEXT_V15, dir).expect("load");
        assert_eq!(e.dim(), crate::embed::STORED_DIM);
        assert_eq!(e.model_id(), "nomic-embed-text-v1.5@384");
        let q = e.embed_query("what did we decide about the vendor pricing?").unwrap();
        let passages = [
            "The vendor renewal was settled at 12k for the year.",
            "Lunch options near the office on Thursday.",
            "The office wifi has been dropping since the upgrade.",
        ];
        let vecs = e.embed_passages(&passages).unwrap();
        let scores: Vec<f32> = vecs.iter().map(|p| crate::embed::cosine_similarity(&q, p)).collect();
        // log-hygiene-ok: fixed eval fixture scores, no captured text
        eprintln!("nomic scores: {scores:?}");
        assert!(scores[0] > scores[1] && scores[0] > scores[2], "{scores:?}");
        let len = q.iter().map(|x| x * x).sum::<f32>().sqrt();
        assert!((len - 1.0).abs() < 1e-3);
        // Same input, same vector: the space is deterministic.
        assert_eq!(e.embed_query("vendor pricing").unwrap(), e.embed_query("vendor pricing").unwrap());
    }

    #[test]
    fn a_zero_vector_is_left_alone_rather_than_dividing_by_zero() {
        let mut v = vec![0.0, 0.0, 0.0];
        l2_normalize(&mut v);
        assert!(v.iter().all(|x| *x == 0.0), "must not produce NaN");
    }

    /// Loading is what fails on a real machine when the model is missing or mismatched, so it must
    /// report rather than panic.
    #[test]
    fn a_missing_model_is_an_error_not_a_panic() {
        let err = OnnxEmbedder::load("/nonexistent/model.onnx", "/nonexistent/tokenizer.json");
        assert!(err.is_err());
    }

    /// Homebrew on Apple Silicon installs to /opt/homebrew/lib, which a bare `dlopen` never
    /// searches. Missing it is what turns "follow the setup doc" into "model present but failed to
    /// load", so the search order is worth pinning.
    #[test]
    fn the_runtime_is_found_where_homebrew_actually_puts_it() {
        let at = |dir: &'static str| {
            let want = Path::new(dir).join(RUNTIME_LIB);
            resolve_runtime(None, move |p| p == want)
        };
        for dir in RUNTIME_DIRS {
            assert_eq!(at(dir).as_deref(), Ok(Path::new(dir).join(RUNTIME_LIB).as_path()), "{dir}");
        }
        assert!(
            RUNTIME_DIRS.contains(&"/opt/homebrew/lib"),
            "the Apple Silicon Homebrew prefix is the whole reason this search exists"
        );
    }

    /// Nothing installed must be a `Result`, not a panic from inside ort — the app is supposed to
    /// carry on with lexical search.
    #[test]
    fn no_runtime_anywhere_is_a_reported_error() {
        let err = resolve_runtime(None, |_| false).unwrap_err();
        assert!(err.contains(RUNTIME_LIB) && err.contains("ORT_DYLIB_PATH"), "{err}");
    }

    /// An explicit path wins, but a stale one is caught here rather than reaching ort.
    #[test]
    fn an_explicit_path_wins_but_is_still_checked() {
        let chosen = PathBuf::from("/somewhere/else/libonnxruntime.dylib");
        assert_eq!(resolve_runtime(Some(chosen.clone()), |_| true), Ok(chosen.clone()));
        assert!(resolve_runtime(Some(chosen), |_| false).is_err());
    }

    /// Nothing inside an `.app` is ever consulted: releases bundle no runtime (#237), so every
    /// candidate here is a developer-machine path and a bundle layout must not creep back in.
    #[test]
    fn only_developer_machine_locations_are_searched() {
        assert!(
            RUNTIME_DIRS.iter().all(|d| d.starts_with('/') && !d.contains(".app")),
            "no app-bundle path may appear in the search order: {RUNTIME_DIRS:?}"
        );
    }

    /// End-to-end against the real model. Ignored: CI has no model, and this must never depend on
    /// one being present.
    ///   SHOGUN_EMBED_MODEL=…/model.onnx SHOGUN_EMBED_TOKENIZER=…/tokenizer.json \
    ///     cargo test -p shogun-memory --features onnx -- --ignored --nocapture
    #[test]
    #[ignore = "needs the bundled model; set SHOGUN_EMBED_MODEL / SHOGUN_EMBED_TOKENIZER"]
    fn the_real_model_places_related_text_closer_than_unrelated() {
        let (Ok(model), Ok(tok)) =
            (std::env::var("SHOGUN_EMBED_MODEL"), std::env::var("SHOGUN_EMBED_TOKENIZER"))
        else {
            return;
        };
        let e = OnnxEmbedder::load(model, tok).expect("load");
        assert_eq!(e.dim(), crate::embed::E5_SMALL_DIM);

        // What this layer is actually responsible for is **recall**: getting the answering passage
        // into the handful of lines that reach the model, ahead of unrelated noise. It is not
        // responsible for rank-1 precision, and asserting that would be asserting something the
        // model demonstrably cannot do:
        //
        //     "what did we decide about the vendor pricing?"
        //       "The vendor renewal was settled at 12k for the year."          0.796  ← answers it
        //       "We should ask the vendor for updated pricing next quarter."   0.830  ← wins
        //
        // A small bi-encoder scores *topical* closeness, and the distractor repeats two of the
        // query's own words while the answer repeats one. Picking which candidate answers the
        // question is a reranker's job, or the reading model's. See
        // docs/context-layer-audit-and-plan.md §9.
        //
        // So: each case carries the answer, on-topic distractors the model may well prefer, and
        // clearly unrelated lines it must not. The assertion is against the unrelated ones; the
        // answer's rank among the on-topic ones is printed, because that number is the size of the
        // gap a reranker would close, and it should not get worse.
        struct Case {
            query: &'static str,
            /// The passage that answers `query`.
            answer: &'static str,
            /// Same subject, does not answer it. The model is allowed to prefer these.
            on_topic: &'static [&'static str],
            /// Different subject. Ranking any of these above the answer is a real failure.
            unrelated: &'static [&'static str],
        }

        let cases = [
            Case {
                query: "what did we decide about the vendor pricing?",
                answer: "The vendor renewal was settled at 12k for the year.",
                on_topic: &[
                    "We should ask the vendor for updated pricing next quarter.",
                    "The vendor sent over their new product catalogue.",
                ],
                unrelated: &[
                    "Lunch options near the office on Thursday.",
                    "The office wifi has been dropping since the upgrade.",
                ],
            },
            Case {
                query: "who is reviewing the migration PR?",
                answer: "Priya picked up the review on the migration PR.",
                on_topic: &[
                    "The migration PR is still waiting on CI to go green.",
                    "We opened a PR for the migration this morning.",
                ],
                unrelated: &[
                    "The kitchen coffee machine is being replaced next week.",
                    "Remember to submit expenses before the end of the month.",
                ],
            },
            Case {
                query: "when is the security audit happening?",
                answer: "The security audit is booked for the week of the 14th.",
                on_topic: &[
                    "The security audit will need two engineers on call.",
                    "Last year's security audit turned up three findings.",
                ],
                unrelated: &[
                    "The new hire starts on the design team in March.",
                    "Someone left a bike in the stairwell again.",
                ],
            },
            // Japanese is supported, though English accuracy is the priority — a regression that
            // broke multilingual handling entirely should still be visible here.
            Case {
                query: "請求書の支払いはいつ?",
                answer: "請求書は今月末に支払う予定です。",
                on_topic: &["請求書のフォーマットを変更しました。", "請求書がまだ届いていません。"],
                unrelated: &["会議室の予約は来週から新しいシステムになります。", "駐輪場が満車で停められませんでした。"],
            },
        ];

        for case in &cases {
            let mut passages = vec![case.answer];
            passages.extend_from_slice(case.on_topic);
            passages.extend_from_slice(case.unrelated);

            let q = e.embed_query(case.query).unwrap();
            let vecs = e.embed_passages(&passages).unwrap();
            let scores: Vec<f32> =
                vecs.iter().map(|p| crate::embed::cosine_similarity(&q, p)).collect();

            let answer = scores[0];
            let best_unrelated =
                scores[1 + case.on_topic.len()..].iter().copied().fold(f32::MIN, f32::max);
            // 1 = the model already picks the answer; higher = how far a reranker has to lift it.
            let rank = 1 + scores[1..=case.on_topic.len()].iter().filter(|s| **s > answer).count();

            // log-hygiene-ok: `case.query` is a hard-coded eval fixture, not captured text
            eprintln!(
                "{}\n  answer={answer:.4} rank-among-on-topic={rank} \
                 best-unrelated={best_unrelated:.4} noise-margin={:+.4}",
                case.query,
                answer - best_unrelated
            );
            assert!(
                answer > best_unrelated,
                "the answering passage must outrank unrelated text for {:?}: \
                 answer={answer} unrelated={best_unrelated}",
                case.query
            );
            // Unit length, as the vector store assumes.
            let len = q.iter().map(|x| x * x).sum::<f32>().sqrt();
            assert!((len - 1.0).abs() < 1e-3, "query vector must be normalised: {len}");
        }
    }
}

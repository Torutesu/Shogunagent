# Local embedding models (E24, E43)

The server's vector lane runs a local embedding model through ONNX Runtime. Nothing about it
leaves the machine: there is no cloud embedding API anywhere in the tree, and no body is ever sent
to embed it. A build without the `embed-local` feature, or a server whose model is not installed,
searches lexically (FTS5 trigram + the V81 gram index) and says so in one stderr line at start.

**Nothing downloads at build or run time.** `shogun models fetch` (a CLI built with
`--features embed-local`, as the release builds are) is the only command anywhere that downloads a model. It is an explicit
operator step: it pulls the files of a pinned `ModelSpec` from the model's repository at a pinned
commit, through the traced egress in `shogun-core`, checks each SHA-256, and moves them into place. It then does the same for the ONNX Runtime.
A process started with `embed-local` only *looks* for the files.

The ShogunAI developer notes this replaces are kept at
`docs/shogunai-origin/embedding-model-setup.md` for reference.

## The models

| name (`SHOGUN_EMBED_MODEL`) | space id | licence | languages | dims | pooling | prefixes (query / passage) | cutoff (L2) | pinned |
|---|---|---|---|---|---|---|---:|---|
| `nomic-embed-text-v1.5` (default) | `nomic-embed-text-v1.5@384` | Apache-2.0 | English-first | 768 → 384 Matryoshka prefix (layer norm, truncate, L2) | mean | `search_query: ` / `search_document: ` | 0.70 | yes |
| `multilingual-e5-small` (E43) | `multilingual-e5-small@384` | MIT | ~100, incl. ja, zh, es, de, fr, en | 384 native | mean, L2 | `query: ` / `passage: ` | 0.63 | yes |

Both store 384-wide vectors in the existing `float[384]` tables (`event_vec`, V2;
`search_document_vec`, V23), so neither needs a migration. The full reasoning for each sits on its
`ModelSpec` in `crates/shogun-memory/src/embed.rs`.

### Why `multilingual-e5-small` for multilingual memory

E43 needed a model that retrieves across languages and runs under the existing ONNX path (an
encoder, mean pooling over the attention mask, a `tokenizer.json`), with a permissive licence:

- **multilingual-e5-small** (chosen): MIT; 118M parameters (XLM-RoBERTa, 12 layers); the fp32
  export in the model's own repository (`onnx/model.onnx`) is about 470 MB and is the export
  ShogunAI already ran through this embedder on device (2026-07-25: hybrid recall@5 1.00 against
  lexical 0.93 on `crates/shogun-memory/tests/retrieval_eval.rs`); 384 native dims; mean pooling;
  `query: ` / `passage: ` prefixes, without which it degrades silently; 512 tokens.
- **Qwen3-Embedding-0.6B** (the plan's other candidate, §9): Apache-2.0 and stronger on
  multilingual MTEB, but a decoder that needs last-token pooling and an instruction template on the
  query, published as ONNX only through community conversions with extra inputs (`position_ids`,
  past key values), and about 1.2 GB at fp16. It needs a new pooling path and a heavier runtime
  budget; it stays a candidate for a later spec, never mixed into an existing space.
- **multilingual-e5-base**: MIT, better than small, but 768 dims that are not a Matryoshka space:
  a 384 prefix is not a valid embedding, and a 768 table would need a migration.
- **nomic-embed-text-v1.5** stays the default: pinned, English-first, Matryoshka.

The default is nomic, which is strict enough to add almost nothing to word search. To find reworded
questions, Japanese, or an answer in another language, fetch `multilingual-e5-small`. It also returns
the nearest row more often when nothing was recorded, so it stays a choice
(`docs/benchmarks/README.md`, "Measured with the real models").

## Fetch, verify, list

```bash
cargo build --release -p shogun-cli --features embed-local
shogun models list                     # * marks the default; state per model
shogun models fetch                    # the default model
shogun models fetch --model nomic-embed-text-v1.5
shogun models verify --model nomic-embed-text-v1.5
shogun models runtime                  # the ONNX Runtime alone
shogun models path                     # SHOGUN_MODELS_DIR, else $XDG_DATA_HOME/shogun/models
```

Layout: `<models dir>/<model name>/{model.onnx, tokenizer.json}`.

The ONNX Runtime library (1.22, `ort` is built with `load-dynamic`) is Microsoft's own 1.22.0 build
from its GitHub release (7 to 28 MB), for Linux with glibc and for macOS 13.3 or later, on x86-64 and
arm64. The archive and the library in it are pinned by SHA-256 in
`crates/shogun-memory/src/embed_onnx.rs`; the library goes to `<models dir>/onnxruntime-1.22.0/` and
is loaded once to check it. `ORT_DYLIB_PATH` wins and stops the download; a fetched library comes
before any in the usual system directories. Without one that loads, search stays lexical.

Behind a proxy that re-signs traffic (`invalid peer certificate: UnknownIssuer`), name its authority
as for curl: `SSL_CERT_FILE=/path/to/ca.pem shogun models fetch`. The files are still checked against
the pinned hashes.

`models list` states per model: `installed` / `not installed` (pinned), `unpinned` /
`hand-placed` (placeholder pins), `manual` (no files listed).

## Pins

Both models are pinned to a commit and a SHA-256 per file in `crates/shogun-memory/src/embed.rs`
(`multilingual-e5-small` since 2026-12-25). To move a pin, download the files at the new commit,
record `sha256sum` of each, and rebuild. A model whose pins are placeholders (`UNPINNED`) is refused
by `fetch` and `verify` before any request; its files still load when placed by hand.

## Which model runs, and when vectors appear

`SHOGUN_EMBED_MODEL` wins. Without it the default runs if it is installed, else the pinned model that
is. Restart a running server after fetching. A server with one store on disk (`shogun start`) embeds
what is stored in the background, oldest first: a new row within seconds (up to a minute on a store
that is slow to look through), or after the backlog when there is one (word search finds it at once). A hosted root with several stores leaves that to the
tick (`--dream-tick`). The store is not locked while the model runs, but a search waits for the few
rows the model is reading. `shogun start` remembers `ORT_DYLIB_PATH`, `SHOGUN_EMBED_MODEL` and
`SHOGUN_MODELS_DIR` in the store folder for a server that an agent starts; set one to an empty value
to forget it.

## Switching models: one space per store, re-embedded, never mixed

Every stored vector records the model that wrote it (`vector_models`, V102) and a store has one
active space (`embedding_space`). Switching a server from one model to another **re-embeds**; it
never refuses and never mixes:

1. Until the new model's embed job first runs, the store's space is still the old model's. The new
   model's query does not match it, so `Db::query_embedding` returns nothing and the vector lane
   sits out (lexical search only). Old vectors are never compared with a new query.
2. The job's first batch makes the new model the active space (`embedding_space::activate`). From
   then on every vector query reads only the new model's rows (`ACTIVE_EVENT_ROWS` and the
   document and Cold counterparts), so mid-switch the vector lane sees the re-embedded subset.
3. Rows of the old model read as pending and are re-embedded in place, oldest first; nothing is
   deleted. At the end every row is in the new space.
4. The vector lane's relevance cutoff is read from the active space's `ModelSpec` on every search
   (`embed::max_l2_distance_for`), so the new model's cutoff applies from the moment it is active.

Tests: `embed_job::switching_to_the_multilingual_model_re_embeds_and_never_mixes`,
`embed_job::a_model_switch_re_embeds_instead_of_mixing`,
`search::federated_tests::the_multilingual_models_cutoff_applies_when_its_space_is_active`,
`vector::knn_never_mixes_models`.

## The cutoff and its calibration

`ModelSpec::max_l2_distance` is the largest L2 distance between a query vector and a stored unit
vector that still counts as a semantic match (`d = sqrt(2 − 2·cos)`). Both are set conservatively,
favouring abstention, and were measured with the real models on 2026-12-25. e5's 0.63 (cosine ≥ 0.80) is the strictest: e5's low training
temperature packs even unrelated text into cosine 0.7–1.0, so the 1.0 it carried before E43
(cosine ≥ 0.5) let nearly every row through.

The measurements, and how to repeat them, are in `docs/benchmarks/README.md`, "Multilingual
retrieval (E43)" (e5) and "The per-model relevance cutoff" (nomic).

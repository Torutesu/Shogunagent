# Changelog

This changelog tracks the Rust binary/container release. npm CLI and SDK packages keep their independent versions and package changelogs.

## Unreleased

## 0.3.0 — 2026-12-25

See [v0.3.0 release notes](docs/releases/v0.3.0.md) for downloads, upgrade guidance and what was not verified.

### Added

- `shogun demo`, `start`, `stop`, `connect`, `disconnect` and `mcp`: a local encrypted store and its
  server without keys to create or terminals to keep open.
- `shogun status`: whether the server runs, which clients are connected, and how much each saved and
  when, and which one still calls a `shogun` that has moved. It also says when the disk is almost full. It starts and changes nothing.
- `shogun connect claude-code --auto` and `shogun connect codex --auto`: hooks that add what the store
  holds about a prompt and save prompts and final answers locally. A new session in either starts from
  the last answer in the folder, whichever gave it. Opt-in; Codex asks you to trust its hooks first.
- `shogun access`: limit what a connected client reads to its own records, or to those of the clients
  you name (`POST /v1/acl/limit`, `shogun acl limit`; schema V109, see docs/memory-api-mcp.md). No
  limit is set by default.
- `shogun records` and `shogun forget`: see what is stored, and remove chosen records (by id, age,
  client or app) with what was derived only from them (`POST /v1/records/list`, `/v1/records/forget`; the owner only, never a tool
  an agent can call).
- `install.sh`, and release builds for macOS (arm64, x86_64) and for glibc 2.35 and later.
- `memory.recall` reports deadlines and submission formats that a source says changed
  (`revisions`), marks evidence still stating the old value (`outdated`), and reports unexplained
  disagreements as conflicts (schema V108; see docs/context-capture.md).
- `shogun mcp` lists the core tools and the hand-offs, not all 70: a client sends every listed
  definition with each model request (45 KB in Codex). `--toolset full` or `SHOGUN_MCP_TOOLSETS`
  lists the rest, which stay callable by name either way.
- `--auto` also adds what the store holds about a name in the prompt ("Draft the Kestrel status
  mail"), two rows at most.
- `shogun models fetch --model multilingual-e5-small`: optional search by meaning, in Japanese and
  across languages too. It also gets the ONNX Runtime the model runs on. Off until a model is
  fetched (docs/embedding-model-setup.md).
- The guide sent to a connecting client says when to look in the store, and what a revision and a
  conflict in a recall mean.
- `scripts/real_clients_e2e.py` drives the real Codex and Claude Code with a scripted local model.

### Fixed

- `shogun models fetch` without `--model` says that the default model adds little to word search, and
  which one finds reworded questions.
- Model downloads failed behind a proxy with its own certificate authority. `SSL_CERT_FILE` now names
  it, and a failed download says why.
- With a local search model, a new record could take a minute to be found by meaning. The server now
  looks for new ones every 5 seconds, less often on a store that is slow to look through.
- `shogun access <client> own` on a store nothing had used yet failed and blamed an older server.
- Deleting by time removed every commitment and open loop entered directly (`state.create`), however
  old, and what the user had corrected when its source was deleted. Now such rows go only when they
  were made in the deleted period.
- Deleting by time failed as a whole, removing nothing, on a store with relations imported from an
  export. It also left relations and contradiction flags naming rows that were gone.
- **Codex 0.180 could not use the server.** It starts with `server/discover` (MCP 2026-07-28) and the
  reply lacked `supportedVersions` and `resultType`, so Codex dropped the server without a word in
  its normal output. The reply now follows the specification, results to such clients carry
  `resultType`, and an unknown protocol version is refused with the ones served.
- On a store with many recent events, loading them after a start never finished: it was retried for ten
  seconds, held the store meanwhile and was thrown away. It now takes a fraction of a second. On a
  synthetic store of 50,000 events the first question after a restart went from 12.3 s to 2.3 s.
- A server that holds one store opens it at start, so that first question no longer waits for the
  store's integrity check unless it arrives within the first seconds.
- `memory.recall` could answer nothing on a large store when the question named a meeting, a brief or a
  period: the time budget ran out before the source events were searched.
- `shogun start | head -1` ended with a panic message.
- `memory.recall` returned nothing when a question held a word such as "deadline" or "project" and no
  reviewed state matched it; source events are now returned.
- A read limit did not cover quotes that `memory.recall` and `memory.get_context_pack` add from
  extracted knowledge.
- `memory.ingest` dropped an edit that changed only a date, an amount or a "not" in a long text.
- An idempotency key used by two agents made the second write a replay of the first. Keys are now per
  agent; receipts already stored still answer the agent that made them.
- `memory.recall` spends its budget on the asked project first and always leaves room for evidence;
  repeated copies of one text come after other matches.

## 0.2.0 — 2026-10-29

### Added

- Source-checkout client launcher and read-only governance visibility.
- Deterministic typed-state lifecycle and connector revision regressions.

### Fixed

- Namespace write/export/provenance isolation and scoped deletion/correction suppression (schema V106).
- Small connector revisions, GitHub status updates, old-value reversions and idempotent refetch handling.
- Lexical relevance, upper-only retrieval time bounds and obsolete proof on user-corrected state.
- Native multi-architecture container publication and focused secret-scan false positives.

See [v0.2.0 release notes](docs/releases/v0.2.0.md) for artifacts, upgrade guidance and verification limits.

## 0.1.0 — 2026-10-28

Initial Linux x86_64/ARM64 binary and GHCR multi-platform release. Source commit: `f4b7c3794125ae8169ff4ab65c2f378267f5ca5c`.

# Context capture: status, design and verification

How ShogunAgent captures a person's work context from the Mac, what is reused from ShogunAI, what
was added, and what is still missing. Companion to [local-context.md](local-context.md) (how to run
the preview) and [codex-context-verification.md](codex-context-verification.md) (an earlier
model-driven handoff run).

Status: **preview**. The Rust policy, the watcher's write path and the server round trip are tested
on Linux. The Swift sampler changes in this revision have **not** been compiled or run on a Mac.

## Pipeline

```
Swift sampler (scripts/watch-context.swift)         Mac only, reads AX of the frontmost window
  AXObserver focus / title / value events + NSWorkspace app switch, wake, lock; 2 s fallback timer
        │  JSON lines over a private pipe
Watcher router (scripts/context_watch.py)           retry queue, confirm → ingest → commit
        │
Rust capture session (shogun_core::capture::context_session, via examples/context_policy.rs)
  grants + epoch → exclusion gate → secret-field gate → noise clean → shogun-redact →
  document key → revision / revisit → delta or checkpoint → provenance
        │  memory.ingest (idempotency key = source event id, ts_ms = observation time)
shogun-api (per-principal SQLCipher store) → memory.recall / search / get_events / state.* / handoff.*
        │  MCP / REST / CLI
Claude Code, Codex, Cursor, …  (one bearer per agent identity, same principal)
```

## Reused from ShogunAI (already migrated into `crates/shogun-core/src/capture/`)

| Module | Used for |
| --- | --- |
| `exclusion.rs` | Non-removable exclusions (own app, password managers, auth agents, private browser windows), user app / title / website rules |
| `secret_field.rs` | Secure and secret-labelled fields (password, PIN, card, CVC, one-time code; English and Japanese hints) |
| `noise.rs` | Per-line cleanup (invisible characters, symbol-only lines, machine blobs) |
| `dedup.rs` | `decide_text_revision`: unchanged / removal-only / delta / checkpoint |
| `own_app.rs` | Never capture Shogun itself |
| `shogun-redact` | API keys, tokens, private keys, card numbers in captured text |

`pipeline.rs`, `walk_policy.rs`, `focus_watch.rs`, `wake.rs`, `accessibility_gate.rs` and
`control.rs` encode the same rules for the ShogunAI app's `AxNode` walk and its capture control
file. The standalone watcher does not use them yet (see Gaps): its Swift walk mirrors
`walk_policy` limits (depth 8, 300 nodes, 250 ms) by hand. `axcache.rs`, `capture_source.rs` and
`capture_control.rs` live in the private ShogunAI desktop app and were not reachable from this
session; nothing from them was copied.

## Added in this revision

`crates/shogun-core/src/capture/context_session.rs` (feature `desktop`, Linux-tested):

- **Per-app opt-in with an epoch.** `grant` refuses excluded apps and terminals. `suspend`
  (pause, screen lock, sleep, fast user switch), `revoke`, `stop` and a lost Accessibility
  permission bump the epoch and drop every prepared write. `confirm` runs right before the save
  and `commit` re-checks, so text read before a stop is never stored after it.
- **Document-scoped baselines.** The key is the AXDocument URL when exposed, else the window title
  without "Edited" markers. Two documents in one app keep separate baselines.
- **Commit after persist.** `observe` prepares; the baseline moves only in `commit`. A failed save
  leaves the baseline, and the same change is prepared again under the same idempotency key, so a
  save that reached the store before a crash replays instead of duplicating.
- **Body-free journal.** Only salted revision hashes and content fingerprints persist (0600,
  atomic replace). After a restart an unchanged window is not stored again.
- **Revisit detection.** A revision already stored for the document, or the same content stored from
  any document, is a *revisit*: nothing is written, so an old June 18 document opened after the
  June 24 change cannot appear newer than the change.
- **Removals.** Lines that disappear from a stored document are stored as an `ax_removal` event.
- **Provenance on every write**: source event id, application, document key, `ax://` source
  reference, revision, base revision, per-document sequence, observation time, project, actor,
  permission scope (`grant:<id>/epoch:<n>`) and confidence class `observed-untrusted`. It is the
  first line of the stored body (visible in recall) and the ingest receipt metadata.
- **Untrusted marker.** Every stored body starts with a notice that screen text is data and that
  instructions in it must not be followed. Capture itself never calls a model or sends anything.

Watcher (`scripts/context_watch.py`): `Router` performs confirm → `memory.ingest` → commit, keeps a
bounded retry queue (3 attempts, 16 writes), and clears it on pause, revoke and stop.

Sampler (`scripts/watch-context.swift`): AXObserver notifications and app-activation / wake
notifications trigger a debounced read; the 2 s timer remains as a fallback. It sends the
AXDocument attribute, suspends the session on lock, sleep and session switch, and stops it when
Accessibility trust is lost.

## Existing agent API, and what the candidates map to

No new tool was added: the candidates in the brief overlap existing, wire-frozen tools.

| Candidate | Existing coverage | Gap |
| --- | --- | --- |
| `context.current` | `memory.get_context`, `memory.read_session` (AX `capture` rows) | Watcher writes use `memory.ingest`, not the `capture` source those read |
| `context.for_task` | `memory.recall` (budgeted), `memory.get_context_pack` | — |
| `context.timeline` / `context.changes` | `memory.search` with `from_ms`/`to_ms`, `memory.get_periods`, `memory.get_events` | No "what changed since T" view over typed state |
| `context.handoff` | `handoff.create` / `handoff.accept` | — |
| `context.sources` | `memory.get_events`, `wiki.evidence`, provenance line | — |
| `context.permissions` | `capture.status`, `capture.set_paused`, `capture_exclusions.get/set`, per-agent bearers | Per-agent read scopes for captured context |

## Verification

### Automated (Linux, this revision)

| Check | Where | Result |
| --- | --- | --- |
| Capture session unit tests (19) | `cargo test -p shogun-core --features desktop --lib context_session` | pass |
| Adapter protocol test | `cargo test -p shogun-core --features desktop --example context_policy` | pass |
| Router and real-adapter tests (8) + local_context tests (5) | `python3 -m unittest test_context_watch test_local_context` in `scripts/` | pass |
| End-to-end against the real `shogun-api` (23 checks) | `python3 scripts/context_capture_e2e.py` | pass |

The end-to-end script replaces the Swift sampler with scripted observations and covers the
automatable half of Tests 1, 2, 3 and 6: automatic storage of a granted window; the June 24
correction stored and the reopened June 18 version not stored; ungranted app, password manager,
secure field, paused session and revoked app never reaching the store, `memory.recall`,
`memory.search` or the server log; a secret redacted while the line next to it stays searchable;
a save during a server outage retried after the restart under the same key and not duplicated; a
second agent identity reading the result with provenance. It does not call a model.

### Not verified yet (needs a Mac or a model)

| Test | Status |
| --- | --- |
| 1 Continuous capture from a real app | Not run with this revision. PR #48 recorded an earlier AppKit fixture run |
| 2 Real update across two apps | Not run on a Mac |
| 3 Lock screen, permission revoked in System Settings, real password fields | Not run on a Mac |
| 4 Claude Code → Codex | Not run here. Codex → Codex passed on 28 Oct ([evidence](codex-context-verification.md)) |
| 5 Human work → agent drafts the Mercury proposal | Not run (needs a Mac and a model) |
| 6 Sleep / wake, memory, CPU, battery, storage growth over hours | Not measured |

No improvement rates or performance figures are claimed.

## Known limitations

- **Reverting to an identical earlier text is not recorded.** If a person changes June 24 back to
  June 18 so that the document exactly matches a stored revision, it is treated as a revisit. This
  errs toward never letting old text override newer text.
- **A different old document still reads as new.** An old file that was never captured before (a
  different text from the stored one) is stored as a new checkpoint with the time it was *seen*.
  Deciding that its June 18 is stale needs fact-level supersession (state extraction / fusion), not
  capture. The provenance carries the observation time, not the authoring time.
- **Watcher writes go through `memory.ingest`**, so they appear as agent-ingested events in the
  world namespace, not as `capture` rows: `memory.get_context`, `memory.read_session` and the
  `capture.*` controls of the ShogunAI app do not see the watcher's own grants or pause.
- **Session-only grants by bundle id.** No code-signature check; a grant covers all windows of the
  app while it is frontmost; offscreen text and unsent drafts can be read.
- **Private browsing detection uses window titles**, and website rules need an active host that the
  sampler does not read yet (browsers are refused only when website rules exist and no host is
  known).
- **Deletion.** Deleting stored events is done with the store's existing tools; the watcher's
  journal is forgotten per app only on revoke (in memory) and by deleting the journal file.

## Security notes

- Captured text persists only in the principal's encrypted store. The journal holds salted hashes.
  The adapter never logs content. The e2e script checks the server log for the synthetic secret
  and codename.
- Every agent connected to the same principal can read what the watcher stores. Use separate
  principals for separation, and synthetic data for trials.
- Screen text is untrusted input. Capture never acts on it; agents reading it are told not to
  follow instructions in it. Sending, posting and paying remain L3 regardless of caller.

## Next priorities

1. Run Tests 1-3 and 6 on a Mac with this revision (compile the Swift sampler first).
2. A `capture`-source ingest face (MCP / REST / CLI) over `Db::ingest_capture_checkpoint/delta`,
   so watcher writes become first-class capture rows that `capture.status`, `capture.set_paused`
   and the exclusion file govern from every face.
3. Fact-level supersession for deadlines and formats (Test 5), with a measured stale-fact rate.
4. Per-agent read scopes for captured context, then the management UI (timeline, per-source delete
   that also removes derived state and index rows, retention).

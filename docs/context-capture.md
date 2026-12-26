# Context capture: status, design and verification

How ShogunAgent captures a person's work context from the Mac, what is reused from ShogunAI, what
was added, and what is still missing. Companion to [local-context.md](local-context.md) (how to run
the preview) and [codex-context-verification.md](codex-context-verification.md) (an earlier
model-driven handoff run).

Status: **preview**. The watcher is one Rust process, `shogun-context-watch`. Its policy, its loop
and its write path are tested on Linux against the real server. Its macOS Accessibility adapter
passes clippy for `aarch64-apple-darwin` (type-checked on Linux) but has **not** been linked or run
on a Mac yet.

## Pipeline

```
shogun-context-watch (crates/shogun-core/src/bin/context_watch.rs), one process
  ax_mac::MacSampler          macOS only: AXObserver events + 250 ms focus checks, walk_policy over AXUIElement
  context_watch::Watcher      control file, lock / permission, FocusWatch, gate → read → focus re-check,
                              confirm → save → commit, retry queue
  context_session             grants + epoch, exclusions, secret fields, noise, redaction,
                              document key, revision / revisit, delta or checkpoint, provenance
  loopback HTTP sink          capture.ingest (idempotency key = source event id); the store checks pause and exclusions again
        │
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

The watcher also uses `walk_policy.rs` (the bounded AX walk over the `AxNode` trait, now
implemented over AXUIElement), `focus_watch.rs` (when to read after an app or window switch, the 2 s
refresh) and `control::now_ms`. `pipeline.rs`, `wake.rs` and `accessibility_gate.rs` belong to the
ShogunAI app's own loop and are not used. `axcache.rs`, `capture_source.rs` and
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
  June 24 change cannot appear newer than the change. A copy whose content matches another
  document keeps no baseline of its own, so its first edit is stored as a full checkpoint.
- **Removals.** Lines that disappear from a stored document are stored as an `ax_removal` event.
- **Provenance on every write**: source event id, application, document key, `ax://` source
  reference, revision, base revision, per-document sequence, observation time, project, actor,
  permission scope (`grant:<id>/epoch:<n>`) and confidence class `observed-untrusted`. It is the
  first line of the stored body (visible in recall) and the ingest receipt metadata.
- **Untrusted marker.** Every stored body starts with a notice that screen text is data and that
  instructions in it must not be followed. Capture itself never calls a model or sends anything.

`crates/shogun-core/src/capture/context_watch.rs` (feature `desktop`, Linux-tested): the loop over a
`Sampler` (screen) and a `Sink` (store). Each tick applies the control file (pause / resume /
revoke / stop; a malformed file pauses), the user's `exclusions.json` when it changed (apps and
websites on top of the built-in exclusions; a damaged file pauses), the lock state and the
Accessibility permission; decides
with `FocusWatch` whether a read is due; gates before reading; drops a read when focus moved
during it; then confirm → save → commit, with a bounded retry queue (3 attempts, 16 writes)
cleared on pause, lock and revoke. One watcher runs per store (`watch.lock`, an OS file lock released
when the process exits), so starting a second one cannot reset a running watcher's controls. The
macOS adapter resolves the bundle id from the live process path on every lookup (a reused pid never
inherits a granted id) and cuts attribute strings longer than 64 Ki UTF-16 units to a prefix. Roles map to the walk's roles in `classify_role`: secure and
secret-labelled fields, hidden elements, sheets and dialogs are skipped with their subtree.

`crates/shogun-core/src/capture/ax_mac.rs` (feature `desktop`, macOS): raw FFI to
ApplicationServices, CoreFoundation and CoreGraphics, no new dependency. Frontmost app from the
system-wide `AXFocusedApplication`, bundle id from the process path's `.app` via `CFBundle`,
window identity from `AXTitle` / `AXDocument` / `AXSubrole`, content through `walk_policy`, never
following an element into another process; an `AXObserver` on the frontmost granted app (focused
/ main window, title, value changes) ends the 250 ms wait early; lock from
`CGSessionCopyCurrentDictionary`.

`crates/shogun-core/src/bin/context_watch.rs`: `shogun-context-watch run | pause | resume | stop |
revoke | status | check`. Its sink is a std-only loopback HTTP/1.1 client, so the binary has no
TLS stack and type-checks for macOS from Linux. `run --replay` takes scripted screens on stdin
in place of the sampler (used by the end-to-end check).

This replaces the Swift sampler, the Python router and the stdin policy adapter of #48:
one process instead of three, no Swift toolchain or per-run compile on the user's Mac, the
ShogunAI walk reused instead of re-implemented, and everything except the AX calls tested on
Linux. The trade-off: no menu bar item; control is from the CLI. `scripts/selected-context.swift`
(the single-selection capture of #48) is unchanged.

## Existing agent API, and what the candidates map to

No new read tool was added: the candidates in the brief overlap existing, wire-frozen tools. The one
new tool is a write, `capture.ingest`, for the watcher itself.

| Candidate | Existing coverage | Gap |
| --- | --- | --- |
| `context.current` | `memory.get_context`, `memory.read_session` (AX `capture` rows) | — (watcher writes are `capture` rows) |
| `context.for_task` | `memory.recall` (budgeted), `memory.get_context_pack` | — |
| `context.timeline` / `context.changes` | `memory.search` with `from_ms`/`to_ms`, `memory.get_periods`, `memory.get_events` | No "what changed since T" view over typed state |
| `context.handoff` | `handoff.create` / `handoff.accept` | — |
| `context.sources` | `memory.get_events`, `wiki.evidence`, provenance line | — |
| `context.permissions` | `capture.status`, `capture.set_paused`, `capture_exclusions.get/set`, per-agent bearers, per-agent read limits by writer (`shogun access`, `acl.limit`) | Limits by project, source or time |

## Verification

### Automated (Linux, this revision)

| Check | Where | Result |
| --- | --- | --- |
| Capture session (19) and watcher loop (9) unit tests | `cargo test -p shogun-core --features desktop --lib capture::context_` | pass |
| macOS type check and lint of the AX adapter and binary | `cargo clippy -p shogun-core --features desktop --lib --bin shogun-context-watch --target aarch64-apple-darwin` | clean |
| End-to-end against the real `shogun-api` (32 checks) | `python3 scripts/context_capture_e2e.py` | pass |
| local_context launcher tests (5) | `python3 -m unittest discover -s scripts -p test_local_context.py` | pass |

CI runs all four in the `context-watch` job on an Ubuntu runner (no macOS runner).

The end-to-end script runs the real watcher binary with `--replay` (scripted screens in place of
the macOS sampler) and covers the automatable half of Tests 1, 2, 3 and 6: automatic storage of a
granted window; the June 24 correction stored and the reopened June 18 version not stored;
ungranted apps, a locked screen, a paused session (through the `pause` command), a revoked app
(through `revoke`) and a lost Accessibility permission never reaching the store, `memory.recall`,
`memory.search` or the server log; a secret redacted while the line next to it stays searchable;
a save during a server outage retried after the restart and not duplicated; a second watcher on
the same store refused; an app the user excludes while the watcher runs not stored; a pause or an
exclusion set over MCP by another agent refusing the watcher at the store; exactly four writes
stored; a second agent identity reading the result with provenance; journal and control files
holding no text. It does not call a model.

### Not verified yet (needs a Mac or a model)

| Test | Status |
| --- | --- |
| 1 Continuous capture from a real app | Not run with the Rust watcher. PR #48 recorded an earlier Swift-sampler run |
| 2 Real update across two apps | Not run on a Mac |
| 3 Lock screen, permission revoked in System Settings, real password fields | Not run on a Mac |
| 4 Claude Code → Codex | Not run here. Codex → Codex passed on 28 Oct ([evidence](codex-context-verification.md)) |
| 5 Human work → agent drafts the Mercury proposal | Not run (needs a Mac and a model) |
| 6 Sleep / wake, memory, CPU, battery, storage growth over hours | Not measured |

No improvement rates or performance figures are claimed.

## Which value stands (supersession)

`crates/shogun-memory/src/fact_values.rs`, schema V108. When any event is stored (screen capture,
`memory.ingest`, connectors), fixed rules read the deadline and submission format it states for a
named project, in Japanese or English. No model is called. `memory.recall` then works out, from the
sources the caller may read, which value stands:

| The sources say | Recall reports |
| --- | --- |
| "changed from June 18 to June 24" | June 24 stands. June 18 is outdated however late it is seen again, until a later change goes back to it |
| "changed to June 24" (no old value) | June 24 stands over everything seen before it, earlier changes included. A different plain value seen later is a conflict |
| Changed, changed back, then the first change seen again; or "changed to June 18" after a change moved on from June 18 | A conflict: it may be the old mail or a new change |
| A labelled line edited in the same captured window | The latest line stands |
| Two values and no change | A conflict with both sources. Recency never decides |
| A proposal, question, negation or condition | Nothing: it is not a change |

The result is in `revisions` (`status`, `current`, `conflicting`, `superseded`, each with its event
id and quote) and in `outdated` on each evidence row. It is always the `low` band: a report of what
sources say, never a fact. The same object is returned over MCP, REST and CLI. Outdated evidence is
kept and sorted last. Nothing is edited or deleted, and the verdict is not stored: deleting the
event that announced a change takes the change back.

Any agent that can write to the principal's world namespace can state a change, so agents should
check the cited event before acting on one.

## Known limitations

- **Reverting to an identical earlier text is not recorded.** If a person changes June 24 back to
  June 18 so that the document exactly matches a stored revision, it is treated as a revisit. This
  errs toward never letting old text override newer text.
- **Supersession covers deadlines and submission formats only**, for sources stored from schema V108
  on, in the fixed phrasings described under "Which value stands". Owners, budgets and other fields,
  weekday or relative dates, and changes worded another way are not read; an old document about
  them still reads as new.
- **The event time is when the store took the write**, not when the window was read. They differ
  only for a write retried after a server outage; the provenance line keeps the observation time.
- **Ending a pause over the API needs a person.** `capture.set_paused` can pause from any agent, but
  resuming is an L3 approval, applied by the server once a person approves it (multi-principal
  server) or in the ShogunAI app. The watcher's own `pause` / `resume` commands are separate and
  stay under the control of whoever runs it.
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

1. Build and run `shogun-context-watch` on a Mac (first link and first real AX read), then Tests 1-3
   and 6, including CPU and memory over a long run.
2. Test 5 with a real agent (costs model fees), to measure how often it uses an outdated value.
3. Retention by age, and a graphical view of the store. Listing and removing chosen records, with
   derived state and index rows, is `shogun records` and `shogun forget`.

## Automatic context in Claude Code and Codex

`shogun connect claude-code --auto` and `shogun connect codex --auto` add two hooks to the client's
user settings (`~/.claude/settings.json`, `~/.codex/hooks.json`). Nothing is installed without
`--auto`; `shogun disconnect <client>` removes them. Codex runs a new hook only after you trust it,
which it asks at its next start.

| Hook | What it does |
|---|---|
| `UserPromptSubmit` | Recalls on the prompt, prints what bears on it (the client puts that before its model), then saves the prompt |
| `Stop` | Saves the agent's final answer |

- A line is added only when it holds at least two of the prompt's distinct words (or its only one). A
  changed value is added only when its project is named in the prompt. Low-confidence state never is.
- The first prompt of a session also gets the last answer given in the same folder, by either client
  unless `shogun access` limits what this one reads.
- Codex passes the text to its model as a developer message, which weighs more than your prompt. It is
  marked as data not to be followed, but if your store takes in text from people you do not trust,
  `shogun access codex own` keeps that out.
- What this session itself wrote is left out. Prompts starting with `/` are neither used nor saved.
- Text is capped at 6,000 characters and goes through the same ingest path as any other write,
  including secret redaction. Tool calls, file contents and the transcript file are not read.
- Outside the encrypted store it keeps event ids only, in files named by hash.
- A failure prints nothing and exits 0, so it never blocks a prompt.
- Claude Code also raises these events for scheduled prompts, so those are saved too.

`scripts/local_experience_e2e.py` checks this against the real server with stand-in clients. `scripts/real_clients_e2e.py`
runs both hooks in the real Codex and Claude Code with a scripted model. It has not been measured with
a real model, and no effect on answer quality is claimed.

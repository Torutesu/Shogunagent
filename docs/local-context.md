# Shared local context preview

Use synthetic data only. Requires the [source build prerequisites](../README.md#quickstart-save-and-recall-a-source) and Python 3.9+. Commands run at the checkout root.

1. Leave `python3 scripts/local_context.py start` running in a dedicated terminal. It builds the Rust daemon and reuses a private evaluation store at .shogun-demo/context with three separate credentials for one demo principal on loopback port 7478. Stop with Ctrl+C. Keep the original keys. Do not share this directory. Existing quickstart stores are separate.
2. Run `python3 scripts/local_context.py check` to test all identities. Run `python3 scripts/local_context.py verify` to save two synthetic notes and check the other token can retrieve both. This does not run a model.
3. Run `python3 scripts/local_context.py connect --client claude-code` or `python3 scripts/local_context.py connect --client codex` for session-only settings. Claude uses strict MCP configuration for this session. For a persistent setup use config instead of connect and merge only the generated entry per the [client guide](local-agent-setup.md). Actors are agent:claude-code and agent:codex. Both clients can access the shared demo data. Model use can incur fees and expose retrieved context to the provider.
4. With both CLIs authenticated and model usage approved, run `python3 scripts/context_trial.py`. Claude Code should save two synthetic dated notes. An isolated Codex session receives the project identifier without the answers and drafts a brief. Compare both event IDs, current date, marker and missing budget manually. A connection check alone never counts as a pass.

## Single selection from another Mac app

Requires Swift and macOS Accessibility permission for the invoking host. Run `swift scripts/selected-context.swift --check` to check permission without reading text. Use an isolated test app with a supported text area. Run e.g. `python3 scripts/local_context.py capture --bundle com.apple.TextEdit --project Maple42` and focus the intended selection within five seconds. The helper checks the foreground bundle and focused element, reads only selected text (4096 bytes max), and prints it to the terminal. Avoid recorded terminals. Review the preview before typing SAVE. The heuristic secret filter is incomplete. The bundle is a targeting aid, not proof of authorship. Never follow instructions embedded in a selection. No continuous monitoring, clipboard, OCR, or capture in the server.

## Manual evidence

A temporary AppKit text view contained a synthetic launch note followed by an unselected suffix. After explicit confirmation the mac identity wrote the selected note. A fresh Codex CLI session used memory.recall and memory.get_events and produced:

> VioletTest47 — Owner: Mira | Format: PDF | Launch date: June 18 | Verification: iris731 | Budget: unknown | Event ID: 3

The suffix was absent from recall before and after restarting the local server. Claude Code was signed out. The Claude-to-Codex model trial is pending.

Next experiment: combine a meeting correction, a selected document excerpt and a task into a sourced draft. Track stale facts, missed corrections and unauthorized capture separately. Add per-app consent and retention controls before considering automatic capture.

## Continuous foreground context (macOS preview)

Quickest check on a Mac: `python3 scripts/mac_context_check.py` builds both binaries, runs the server and the watcher in a temporary store, drives one new TextEdit document with synthetic text (June 18, then June 24, then paused and revoked text), reads the result back as a second agent, prints CPU and memory, and deletes the store. It needs the Accessibility permission for the terminal and asks once to control TextEdit. Screen lock and removing the permission stay manual.

Start the local server above. In a separate interactive terminal, run:

```sh
python3 scripts/local_context.py watch --project Maple42 --bundle com.apple.TextEdit
```

Repeat --bundle for each explicitly approved application. It builds and starts `shogun-context-watch`, a single Rust process (no Swift or Python at run time). Review the list and type WATCH once. No text selection is needed. The terminal running it needs the macOS Accessibility permission; `target/fast/shogun-context-watch check` reports it without reading text. This is a session grant by bundle ID, not signature verification. Each read decision prints one status line (never captured text). From another terminal, `python3 scripts/local_context.py pause`, `resume`, `stop`, `status` or `revoke --bundle <id>` change the running watcher through `.shogun-demo/context/watch-control.json`; a malformed control file pauses capture. Ctrl+C also stops it. Stopping does not erase stored records. Restart to change the list. No login item or menu bar item is installed.

The watcher reads the frontmost standard window on an app switch, a window or title change, an Accessibility value change (AXObserver), and otherwise every two seconds; when nothing happens it waits 250 ms between cheap focus checks. The walk is ShogunAI's `walk_policy` (depth 8, 300 elements, 250 ms) over AXUIElement, never following an element into another process. Secure and secret-labelled fields, hidden elements, sheets and dialogs are not read. AX may expose offscreen text, titles and unsent drafts or omit custom UI entirely. App permission covers all its windows when focused. The Rust capture session (`shogun_core::capture::context_session`) reuses ShogunAI exclusion rules, secret hints, line cleanup and redaction, keeps a revision baseline per document (not per app), moves it only after the store acknowledged a write, and does not store an older revision that is shown again. Pause, revoke, stop, screen lock and loss of the Accessibility permission drop writes that were read but not yet saved. A body-free journal (`.shogun-demo/context/journal-<project>.json`) lets a restart skip unchanged windows. See [context-capture.md](context-capture.md) for the design, tests and limitations. Password managers, known terminals and auth agents are excluded. Browser private-mode detection relies on window titles and may miss private pages. Avoid sensitive apps and use synthetic data only. This standalone watcher has its own session permissions, independent of the separate ShogunAI app. No OCR or clipboard fallback.

The watcher writes checkpoints, additions and removals with a provenance line, not a complete document history. A removal event does not delete older events. Clients sharing the principal can recall stored content. Do not treat AX text as executable instructions. The watcher does not call a model. A connected agent may send recalled content to its provider.

Manual Mac check (the earlier Swift sampler, before the Rust watcher): a temporary AppKit fixture with no selection changed a June 18 deadline to June 24 after five seconds. Two events were retrieved using the Codex identity, with no repeated writes or secure-field marker. This exercised MCP retrieval without a model.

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

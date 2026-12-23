# Changelog

This changelog tracks the Rust binary/container release. npm CLI and SDK packages keep their independent versions and package changelogs.

## Unreleased

### Added

- `memory.recall` reports deadlines and submission formats that a source says changed
  (`revisions`), marks evidence still stating the old value (`outdated`), and reports unexplained
  disagreements as conflicts (schema V108; see docs/context-capture.md).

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

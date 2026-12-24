# V109 read limits

Adds `read_limits` and the index `idx_event_log_actor`. No existing table, row, index or trigger
changes.

Before upgrading, take and verify a backup. The supported rollback is to restore the pre-upgrade
store and matching keys with the previous binary; the previous binary refuses schema 109.
**The previous binary does not know read limits: every limited agent reads the whole store again.**
Disconnect or revoke the tokens of limited agents first.
For an explicitly controlled schema rollback, drop `idx_event_log_actor` and `read_limits`, and
remove only the V109 refinery history entry; never do this against a live store.

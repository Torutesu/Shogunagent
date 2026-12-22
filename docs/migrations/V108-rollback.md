# V108 stated deadline and format values

Adds `fact_values`, its two indexes and the `fact_values_reset` trigger. No existing table, row,
index or trigger changes. Every row is derived from an event and is deleted with it.

Before upgrading, take and verify a backup. The supported rollback is to restore the pre-upgrade
store and matching keys with the previous binary; the previous binary refuses schema 108.
For an explicitly controlled schema rollback, drop the `fact_values_reset` trigger, then
`fact_values`, and remove only the V108 refinery history entry. This loses the stated-value index,
not the events it was read from; never do this against a live store.

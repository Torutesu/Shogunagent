-- Rollback: docs/migrations/V108-rollback.md
-- V108: what sources say about a project's deadline and submission format, one row per stated
-- value. `old_value` is set when the source says the value changed ("from June 18 to June 24").
-- `quote` is the span of the event that says so. Nothing here is a verdict: which value is
-- current is worked out at read time from the rows that exist, so deleting an event (ON DELETE
-- CASCADE) or rewriting its text (the trigger) takes back whatever it had superseded.
--
-- Additive only: one table, its indexes and one trigger. Rows are written for events stored from
-- this version on; older events are not read again.

CREATE TABLE fact_values (
    id            INTEGER PRIMARY KEY,
    event_id      INTEGER NOT NULL REFERENCES event_log (id) ON DELETE CASCADE,
    subject       TEXT    NOT NULL,
    subject_key   TEXT    NOT NULL,
    attribute     TEXT    NOT NULL CHECK (attribute IN ('deadline', 'format')),
    form          TEXT    NOT NULL CHECK (form IN ('change', 'label', 'statement')),
    value         TEXT    NOT NULL,
    value_key     TEXT    NOT NULL,
    old_value     TEXT,
    old_value_key TEXT,
    quote         TEXT    NOT NULL,
    created_at    INTEGER NOT NULL,
    CHECK ((old_value IS NULL) = (old_value_key IS NULL)),
    CHECK (old_value IS NULL OR form = 'change')
) STRICT;

CREATE INDEX idx_fact_values_subject ON fact_values (subject_key, attribute);
CREATE INDEX idx_fact_values_event ON fact_values (event_id);

CREATE TRIGGER fact_values_reset AFTER UPDATE OF content ON event_log
WHEN old.content IS NOT new.content
BEGIN
    DELETE FROM fact_values WHERE event_id = new.id;
END;

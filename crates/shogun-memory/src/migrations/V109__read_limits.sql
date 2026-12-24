-- Rollback: docs/migrations/V109-rollback.md
-- V109: whose events an agent may read.
--
-- An agent with no row here reads the whole `world`, as before. An agent with rows reads only
-- events whose `actor` (V92) is one of its `writer`s, and nothing derived from events. Set by a
-- human or an operator of the principal, never by an agent. Ids only, no content.
CREATE TABLE read_limits (
    agent  TEXT    NOT NULL CHECK (agent LIKE 'agent:%'),
    writer TEXT    NOT NULL CHECK (writer LIKE '%:%'),
    set_by TEXT    NOT NULL,
    set_at INTEGER NOT NULL,
    PRIMARY KEY (agent, writer)
) STRICT;

-- "Did one of these writers write event N", asked for every search candidate of a limited agent.
CREATE INDEX idx_event_log_actor ON event_log (actor);

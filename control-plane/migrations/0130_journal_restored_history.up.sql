-- 0130: restart-scope journal entries a restored database has no record of (#1865).
--
-- One new table, no data change. A row with accepted_at NULL is an entry the last
-- quarantine listed for review; an accepted row is history an administrator took
-- on after a restore. Neither is an attempt. Semantics: schema.md
-- host_journal_restored_history.
CREATE TABLE host_journal_restored_history (
    host_id UUID NOT NULL REFERENCES hosts(id) ON DELETE CASCADE,
    attempt_id UUID NOT NULL,
    group_key TEXT NOT NULL,
    approved_digest TEXT NOT NULL,
    approved_revision BIGINT NOT NULL CHECK (approved_revision >= 0),
    grant_boot TEXT NOT NULL,
    grant_connection TEXT NOT NULL,
    phase TEXT NOT NULL,
    journal_sequence BIGINT NOT NULL CHECK (journal_sequence >= 0),
    reported_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    accepted_at TIMESTAMPTZ NULL,
    accepted_by UUID NULL REFERENCES users(id) ON DELETE SET NULL,
    PRIMARY KEY (host_id, attempt_id),
    CHECK (accepted_at IS NULL OR phase IN ('applied','recovered','released'))
);

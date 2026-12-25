-- 0130: restart-scope journal entries a restored database has no record of (#1865).
--
-- One new table, no data change. A row is an entry a quarantine listed for review,
-- or one an administrator accepted as history after a restore. Neither is an
-- attempt. accepted_at is never cleared and such a row is never deleted: the agent
-- must report that attempt in every later inventory. review says where the row's
-- current reading stands. Semantics: schema.md host_journal_restored_history.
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
    review TEXT NOT NULL DEFAULT 'listed' CHECK (review IN ('listed','accepted','unlisted')),
    PRIMARY KEY (host_id, attempt_id),
    CHECK (review = 'listed' OR accepted_at IS NOT NULL),
    CHECK (review <> 'accepted' OR phase IN ('applied','recovered','released'))
);

-- Drops what was sent: a take-over built fresh keeps the parked session's names again (#1911).
BEGIN;

ALTER TABLE sessions
    DROP COLUMN IF EXISTS compat_mapping_revision_sent,
    DROP COLUMN IF EXISTS compat_tool_names_sent;

COMMIT;

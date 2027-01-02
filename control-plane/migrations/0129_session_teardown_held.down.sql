BEGIN;

DROP INDEX IF EXISTS sessions_teardown_held_idx;
ALTER TABLE sessions DROP COLUMN IF EXISTS teardown_held;

COMMIT;

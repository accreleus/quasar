-- 0126 down — the keys are lost: a repeat of an earlier launch then launches again.
BEGIN;
DROP INDEX IF EXISTS sessions_user_idempotency_key_uniq;
ALTER TABLE sessions
    DROP COLUMN IF EXISTS idempotency_request_hash,
    DROP COLUMN IF EXISTS idempotency_key;
COMMIT;

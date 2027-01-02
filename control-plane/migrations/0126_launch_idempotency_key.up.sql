-- 0126 — launch idempotency key (amendment 120, #1866): one user's key names at
-- most one session, in any state. Additive: no data change.
BEGIN;
ALTER TABLE sessions
    ADD COLUMN idempotency_key TEXT,
    ADD COLUMN idempotency_request_hash BYTEA;
CREATE UNIQUE INDEX sessions_user_idempotency_key_uniq
    ON sessions (user_id, idempotency_key) WHERE idempotency_key IS NOT NULL;
COMMIT;

-- #1880 (schema.md, amendment 124): a session the control plane ended, at the teardown
-- bound or in a reconnect reap, before its host said so. Read by placement and the home guard.
BEGIN;

ALTER TABLE sessions ADD COLUMN teardown_held boolean NOT NULL DEFAULT false;

CREATE INDEX sessions_teardown_held_idx ON sessions (host_id) WHERE teardown_held;

COMMIT;

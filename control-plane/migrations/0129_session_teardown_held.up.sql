-- #1880 (schema.md, amendment 124): a session the control plane ended at the teardown
-- bound while its host still listed it. Read by placement and by the home guard.
BEGIN;

ALTER TABLE sessions ADD COLUMN teardown_held boolean NOT NULL DEFAULT false;

CREATE INDEX sessions_teardown_held_idx ON sessions (host_id) WHERE teardown_held;

COMMIT;

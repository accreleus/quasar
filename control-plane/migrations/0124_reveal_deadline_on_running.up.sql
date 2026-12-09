-- Move reveal_deadline_at off INSERT onto the transition to running (play
-- sessions only). Migration 0123 is already applied on live stacks, so drop
-- its column default here and clear any pre-running or parked deadlines.
BEGIN;

ALTER TABLE sessions
    ALTER COLUMN reveal_deadline_at DROP DEFAULT;

UPDATE sessions
SET reveal_deadline_at = NULL
WHERE kind = 'parked' OR state IN ('pending', 'assigned', 'starting');

COMMIT;

BEGIN;

DROP TRIGGER IF EXISTS sessions_revision ON sessions;
DROP FUNCTION IF EXISTS sessions_bump_revision();
ALTER TABLE sessions
    DROP COLUMN IF EXISTS end_reason,
    DROP COLUMN IF EXISTS agent_lifecycle,
    DROP COLUMN IF EXISTS generation,
    DROP COLUMN IF EXISTS swap_id,
    DROP COLUMN IF EXISTS last_swap,
    DROP COLUMN IF EXISTS revision,
    DROP COLUMN IF EXISTS reveal_deadline_at,
    DROP COLUMN IF EXISTS reveal_reason;

COMMIT;

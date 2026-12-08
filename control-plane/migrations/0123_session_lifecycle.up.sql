-- Server-owned session lifecycle (accreleus/quasar#1760). Storage is split by writer:
-- agent_lifecycle is written only from the agent's session_lifecycle snapshot; every other
-- column here only by the control plane. No jsonb has two writers.
BEGIN;

ALTER TABLE sessions
    ADD COLUMN end_reason         text CHECK (end_reason IN ('user_stopped', 'admin_stopped',
        'entitlement_revoked', 'host_draining', 'host_lost', 'start_timed_out', 'session_lost',
        'launch_failed', 'signaling_failed', 'stream_unsustainable', 'game_exited', 'app_exited',
        'idle_timeout', 'client_disconnected', 'agent_restarted', 'other')),
    ADD COLUMN agent_lifecycle    jsonb,
    ADD COLUMN generation         integer NOT NULL DEFAULT 1 CHECK (generation >= 1),
    ADD COLUMN swap_id            uuid,
    ADD COLUMN last_swap          jsonb,
    ADD COLUMN revision           bigint  NOT NULL DEFAULT 1,
    -- Twin of revealDeadline in internal/session/lifecycle.go (180 s).
    ADD COLUMN reveal_deadline_at timestamptz DEFAULT now() + interval '180 seconds',
    -- The latched reveal of the current generation; NULL until something opens it.
    ADD COLUMN reveal_reason      text;

-- Latch open only a played running row with presentation evidence; one still
-- `app booting` keeps the deadline the column default just gave it. Parked rows
-- have no reveal and no deadline.
UPDATE sessions SET reveal_reason = 'legacy'
    WHERE state = 'running' AND kind = 'play' AND state_detail IS DISTINCT FROM 'app booting';
UPDATE sessions SET reveal_deadline_at = NULL WHERE kind = 'parked';

CREATE FUNCTION sessions_bump_revision() RETURNS trigger AS $$
BEGIN
    NEW.revision := OLD.revision + 1;
    RETURN NEW;
END
$$ LANGUAGE plpgsql;

-- Every row write bumps it, including `SET revision = revision` (the bump for a change
-- that has no column of its own).
CREATE TRIGGER sessions_revision BEFORE UPDATE ON sessions
    FOR EACH ROW EXECUTE FUNCTION sessions_bump_revision();

COMMIT;

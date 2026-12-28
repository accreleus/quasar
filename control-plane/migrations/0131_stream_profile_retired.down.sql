-- Retired rungs come back as live, unlisted ones.
BEGIN;

ALTER TABLE stream_profiles DROP COLUMN IF EXISTS retired_at;

COMMIT;

-- Amendment 144 (#1936): deleting an encode rung retires it. The row is kept so
-- sessions.stream_profile_id never loses its target and an id never comes back as
-- a different rung. Additive: one nullable column, no data change.
BEGIN;

ALTER TABLE stream_profiles ADD COLUMN retired_at TIMESTAMPTZ;

COMMIT;

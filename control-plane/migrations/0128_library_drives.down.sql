-- Refuses while a runtime may still hold a drive (schema.md "0128 - library drives"): an older
-- control plane has no record of those binds. A cleanup hold whose session cannot be read counts
-- as drive-bearing, so this can refuse on an instance where no drive is held.
-- Recovery after a refusal: golang-migrate leaves schema_migrations dirty at the target, 127,
-- with 0128's tables still there. End the sessions, let the cleanup holds resolve, run
-- `migrate ... force 128`, then the down again.
-- Drops every declaration, assignment, folder record and reserved root; nothing on a host changes.
BEGIN;

-- Before the checks: a launch or a hold that commits while they run must be seen by them.
-- guarded by TestMigration0128DownSeesALaunchInFlight
LOCK TABLE sessions, managed_home_claims IN ACCESS EXCLUSIVE MODE;

DO $$
BEGIN
	IF EXISTS (SELECT 1 FROM sessions
	           WHERE library_drives IS NOT NULL AND library_drives <> '[]'::jsonb
	             AND state NOT IN ('stopped', 'failed')) THEN
		RAISE EXCEPTION '0128 down: a session that carries a library drive is still live; end it first';
	END IF;
	IF EXISTS (SELECT 1 FROM managed_home_claims c
	           LEFT JOIN sessions s ON s.id = c.pending_home_session_id
	           WHERE c.pending_home_session_id IS NOT NULL
	             AND (s.id IS NULL OR (s.library_drives IS NOT NULL AND s.library_drives <> '[]'::jsonb))) THEN
		RAISE EXCEPTION '0128 down: a managed-home cleanup hold is unresolved and its session may have carried a library drive; wait for the hold to resolve';
	END IF;
END $$;

ALTER TABLE sessions
    DROP COLUMN IF EXISTS mount_sources,
    DROP COLUMN IF EXISTS library_drives;
DROP TABLE IF EXISTS library_drive_folders;
DROP TABLE IF EXISTS library_drive_assignments;
DROP TABLE IF EXISTS library_drives;

COMMIT;

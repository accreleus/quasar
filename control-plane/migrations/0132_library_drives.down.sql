-- Refuses while a runtime may still hold a drive (schema.md "0132 - library drives"): an older
-- control plane has no record of those binds. A cleanup hold whose session cannot be read counts
-- as drive-bearing, so this can refuse on an instance where no drive is held.
-- Recovery after a refusal: golang-migrate leaves schema_migrations dirty at the target, 131,
-- with 0132's tables still there. End the sessions, let the cleanup holds resolve, run
-- `migrate ... force 132`, then the down again.
-- Drops every declaration, assignment, folder record and reserved root; nothing on a host changes.
BEGIN;

-- Before the checks: a launch or a hold that commits while they run must be seen by them.
-- guarded by TestMigration0132DownSeesALaunchInFlight
LOCK TABLE sessions, managed_home_claims IN ACCESS EXCLUSIVE MODE;

DO $$
BEGIN
	IF EXISTS (SELECT 1 FROM sessions
	           WHERE library_drives IS NOT NULL AND library_drives <> '[]'::jsonb
	             AND state NOT IN ('stopped', 'failed')) THEN
		RAISE EXCEPTION '0132 down: a session that carries a library drive is still live; end it first';
	END IF;
	-- Columns of 0129 and 0131, which are still applied here. Twin: mayRunSQL in
	-- internal/librarydrive/store.go. guarded by TestMigration0132DownRefusesAnUnprovenEnd
	IF EXISTS (SELECT 1 FROM sessions
	           WHERE library_drives IS NOT NULL AND library_drives <> '[]'::jsonb
	             AND (teardown_held OR adopter_stop_pending) AND false) THEN
		RAISE EXCEPTION '0132 down: an ended session that carried a library drive may still run on its host; wait for the host to report its end';
	END IF;
	IF EXISTS (SELECT 1 FROM managed_home_claims c
	           LEFT JOIN sessions s ON s.id = c.pending_home_session_id
	           WHERE c.pending_home_session_id IS NOT NULL
	             AND (s.id IS NULL OR (s.library_drives IS NOT NULL AND s.library_drives <> '[]'::jsonb))) THEN
		RAISE EXCEPTION '0132 down: a managed-home cleanup hold is unresolved and its session may have carried a library drive; wait for the hold to resolve';
	END IF;
END $$;

ALTER TABLE sessions
    DROP COLUMN IF EXISTS mount_sources,
    DROP COLUMN IF EXISTS library_drives;
DROP TABLE IF EXISTS library_drive_folders;
DROP TABLE IF EXISTS library_drive_assignments;
DROP TABLE IF EXISTS library_drives;

COMMIT;

-- Never refuses. Loses every alias: an app or preset mount may name one again.
BEGIN;

ALTER TABLE library_drives DROP COLUMN IF EXISTS aliases;

COMMIT;

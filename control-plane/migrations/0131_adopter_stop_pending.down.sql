-- Drops the marker. A stop in flight at that moment loses its protection: the adopted runtime's
-- proof can then release the home before the failed adopter has stopped.
BEGIN;

ALTER TABLE sessions DROP COLUMN IF EXISTS adopter_stop_pending;

COMMIT;

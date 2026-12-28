-- Drops the marker. An adopter that still owes its proof loses its protection: the adopted
-- runtime's proof can then release the home before that adopter has stopped.
BEGIN;

ALTER TABLE sessions DROP COLUMN IF EXISTS adopter_stop_pending;

COMMIT;

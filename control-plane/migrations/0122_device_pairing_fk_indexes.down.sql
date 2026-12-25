BEGIN;

DROP INDEX device_pairings_issued_device_idx;
DROP INDEX device_pairings_started_by_token_idx;
DROP INDEX device_pairings_user_idx;

COMMIT;

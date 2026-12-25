BEGIN;

CREATE INDEX device_pairings_user_idx ON device_pairings (user_id);
CREATE INDEX device_pairings_started_by_token_idx ON device_pairings (started_by_token_id);
CREATE INDEX device_pairings_issued_device_idx ON device_pairings (issued_device_id)
    WHERE issued_device_id IS NOT NULL;

COMMIT;

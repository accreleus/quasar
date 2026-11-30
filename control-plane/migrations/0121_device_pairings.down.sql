-- A pairing in flight is lost; tokens it minted keep via_device_sign_in (0120 down revokes them).
BEGIN;

DROP TABLE IF EXISTS device_pairings;

COMMIT;

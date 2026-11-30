-- Revoke first: once the column is gone nothing keeps a device-sign-in token off the admin routes.
BEGIN;

UPDATE auth_tokens SET revoked_at = now() WHERE via_device_sign_in AND revoked_at IS NULL;
ALTER TABLE auth_tokens DROP COLUMN IF EXISTS via_device_sign_in;
DROP TABLE IF EXISTS device_sign_ins;

COMMIT;

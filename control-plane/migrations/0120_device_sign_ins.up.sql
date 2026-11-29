-- 0120 — device sign-in by QR code (amendment 102, #1720). schema.md §device_sign_ins.
BEGIN;

CREATE TABLE device_sign_ins (
    id                    UUID        PRIMARY KEY DEFAULT gen_random_uuid(),
    device_code_hash      TEXT        NOT NULL UNIQUE,
    user_code             TEXT        NOT NULL UNIQUE
                                      CHECK (user_code ~ '^[BCDFGHJKLMNPQRSTVWXZ]{8}$'),
    state                 TEXT        NOT NULL DEFAULT 'pending'
                                      CHECK (state IN ('pending','approved','denied','expired','issued')),
    device_key            TEXT        NOT NULL,
    stated_device_name    TEXT        NOT NULL
                                      CHECK (char_length(stated_device_name) BETWEEN 1 AND 64),
    stated_platform       TEXT        NOT NULL
                                      CHECK (stated_platform ~ '^[a-z0-9._-]{1,32}$'),
    stated_client_version TEXT        NULL
                                      CHECK (stated_client_version IS NULL
                                             OR stated_client_version ~ '^[0-9]{1,9}\.[0-9]{1,9}\.[0-9]{1,9}$'),
    requested_ip          INET        NOT NULL,
    requested_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at            TIMESTAMPTZ NOT NULL,
    interval_secs         INT         NOT NULL DEFAULT 5 CHECK (interval_secs BETWEEN 5 AND 60),
    last_polled_at        TIMESTAMPTZ NULL,
    user_id               UUID        NULL REFERENCES users(id) ON DELETE CASCADE,
    decided_at            TIMESTAMPTZ NULL,
    issued_at             TIMESTAMPTZ NULL,
    CHECK (state NOT IN ('approved','denied','issued') OR user_id IS NOT NULL)
);

CREATE INDEX device_sign_ins_state_expires_idx ON device_sign_ins (state, expires_at);
CREATE INDEX device_sign_ins_approved_user_idx ON device_sign_ins (user_id) WHERE state = 'approved';

ALTER TABLE auth_tokens ADD COLUMN via_device_sign_in BOOLEAN NOT NULL DEFAULT false;

COMMIT;

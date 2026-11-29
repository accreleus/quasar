-- 0121 — reverse QR sign-in (amendment 103, #1727). schema.md §device_pairings.
BEGIN;

CREATE TABLE device_pairings (
    id                    UUID        PRIMARY KEY DEFAULT gen_random_uuid(),
    user_id               UUID        NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    started_by_token_id   UUID        NOT NULL REFERENCES auth_tokens(id) ON DELETE CASCADE,
    state                 TEXT        NOT NULL DEFAULT 'pending'
                                      CHECK (state IN ('pending','redeemed','approved','denied','expired','issued')),
    qr_secret_hash        TEXT        NOT NULL UNIQUE,
    qr_issued_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    qr_expires_at         TIMESTAMPTZ NOT NULL,
    device_code_hash      TEXT        NULL UNIQUE,
    device_key            TEXT        NULL,
    stated_device_name    TEXT        NULL
                                      CHECK (stated_device_name IS NULL OR char_length(stated_device_name) BETWEEN 1 AND 64),
    stated_platform       TEXT        NULL
                                      CHECK (stated_platform IS NULL OR stated_platform ~ '^[a-z0-9._-]{1,32}$'),
    stated_client_version TEXT        NULL
                                      CHECK (stated_client_version IS NULL
                                             OR stated_client_version ~ '^[0-9]{1,9}\.[0-9]{1,9}\.[0-9]{1,9}$'),
    requested_ip          INET        NULL,
    match_code            TEXT        NULL CHECK (match_code IS NULL OR match_code ~ '^[0-9]{4}$'),
    match_attempts        INT         NOT NULL DEFAULT 0 CHECK (match_attempts BETWEEN 0 AND 3),
    redeemed_at           TIMESTAMPTZ NULL,
    decided_at            TIMESTAMPTZ NULL,
    issued_at             TIMESTAMPTZ NULL,
    issued_device_id      UUID        NULL REFERENCES user_devices(id) ON DELETE SET NULL,
    interval_secs         INT         NOT NULL DEFAULT 5 CHECK (interval_secs BETWEEN 5 AND 60),
    last_polled_at        TIMESTAMPTZ NULL,
    denied_reason         TEXT        NULL
                                      CHECK (denied_reason IN ('owner','contested','match_failed','account_disabled')),
    contested_at          TIMESTAMPTZ NULL,
    contest               JSONB       NULL CHECK (octet_length(contest::text) <= 1024),
    created_at            TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at            TIMESTAMPTZ NOT NULL,
    CHECK ((state = 'denied') = (denied_reason IS NOT NULL)),
    CHECK (contested_at IS NULL OR redeemed_at IS NOT NULL),
    CHECK ((contested_at IS NULL) = (contest IS NULL)),
    CHECK (state NOT IN ('redeemed','approved','issued') OR (
        device_code_hash IS NOT NULL AND device_key IS NOT NULL AND stated_device_name IS NOT NULL
        AND stated_platform IS NOT NULL AND requested_ip IS NOT NULL AND match_code IS NOT NULL
        AND redeemed_at IS NOT NULL))
);

CREATE INDEX device_pairings_live_user_idx ON device_pairings (user_id)
    WHERE state IN ('pending','redeemed','approved');
CREATE INDEX device_pairings_expires_idx ON device_pairings (expires_at);

COMMIT;

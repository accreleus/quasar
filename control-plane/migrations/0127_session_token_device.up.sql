-- #1867 (amendment 121): the device the bearer token that minted a session token was bound to,
-- so a session read can say whether the attached client is the caller's device. Additive and
-- nullable; every existing row reads NULL.
ALTER TABLE session_tokens
    ADD COLUMN device_id UUID REFERENCES user_devices(id) ON DELETE SET NULL;

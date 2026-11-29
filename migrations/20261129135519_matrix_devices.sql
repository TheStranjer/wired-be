-- `matrix_devices`: one row per signed-in Matrix client (WBE-947).
--
-- Encryption keys, to-device messages and receipts attach to a device, and
-- every access token used on the Matrix API belongs to exactly one device.
-- Shape follows Synapse's `devices` table, with the access token being
-- WiredBE's own OAuth token instead of a Synapse one.
CREATE TABLE matrix_devices (
    user_id uuid NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    -- The client-visible device id (ten upper-case letters and digits when
    -- the server makes it).
    device_id text NOT NULL,
    display_name text,
    -- The access token this device signs in with. Revoking the token leaves
    -- the device (SET NULL); one token serves at most one device.
    oauth_token_id uuid UNIQUE REFERENCES oauth_tokens (id) ON DELETE SET NULL,
    -- When, from where and with what the device was last seen; NULL until
    -- the first request.
    last_seen_ts timestamptz,
    last_seen_ip text,
    last_seen_user_agent text,
    inserted_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (user_id, device_id)
);

-- `matrix_pushers`: where a Matrix account wants its notifications sent (WBE-979).
--
-- A pusher is registered by a client through `POST /pushers/set`; a job reads
-- this table and sends to the push gateway in `data.url` (`kind = 'http'`).
-- An `email` pusher is stored but nothing sends to it.
CREATE TABLE matrix_pushers (
    user_id uuid NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    -- Reverse-DNS application id, at most 64 characters.
    app_id text NOT NULL,
    -- The routing address of the notification (a push token, or the email
    -- address for `email`), at most 512 bytes.
    pushkey text NOT NULL,
    kind text NOT NULL CHECK (kind IN ('http', 'email')),
    app_display_name text NOT NULL,
    device_display_name text NOT NULL,
    profile_tag text,
    lang text NOT NULL,
    data jsonb NOT NULL,
    -- The device that registered the pusher; deleting the device deletes it.
    device_id text NOT NULL,
    inserted_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (user_id, app_id, pushkey),
    FOREIGN KEY (user_id, device_id)
        REFERENCES matrix_devices (user_id, device_id) ON DELETE CASCADE
);

-- Removing other accounts' pushers with one (app_id, pushkey) looks them up
-- without the user.
CREATE INDEX matrix_pushers_app_id_pushkey_idx ON matrix_pushers (app_id, pushkey);

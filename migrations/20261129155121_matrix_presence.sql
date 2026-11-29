-- Matrix presence of local users (WBE-964).
--
-- One row per user who has set or synced presence. `stream_id` is the
-- position of the presence stream: every change that other users should see
-- takes a new value from its sequence, and `/sync` asks for the rows past the
-- position its token holds. Shape follows Synapse's `presence_stream`; user
-- ids are text, as in `matrix_memberships`.

CREATE TABLE matrix_presence (
    user_id           text PRIMARY KEY,
    -- online, unavailable or offline.
    state             text NOT NULL DEFAULT 'offline'
        CHECK (state IN ('online', 'unavailable', 'offline')),
    status_msg        text,
    -- When the user last did something that counts as being active.
    last_active_ts    timestamptz NOT NULL,
    -- When the user last made a request that keeps them present (a sync or
    -- an explicit set); NULL if never.
    last_user_sync_ts timestamptz,
    currently_active  boolean NOT NULL DEFAULT false,
    stream_id         bigserial NOT NULL
);

CREATE UNIQUE INDEX matrix_presence_stream_id ON matrix_presence (stream_id);

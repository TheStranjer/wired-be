-- `matrix_account_data`: per-user and per-room account data, and room tags (WBE-1002).
--
-- Clients store arbitrary JSON under an event type, globally or in one room;
-- a room's tags are its `m.tag` entry. Shape follows Synapse's
-- `account_data` and `room_account_data` tables, merged into one: a global
-- entry has an empty `room_id`. `stream_id` is the `account_data` position
-- of `/sync` stream tokens, and is bumped on every write.
CREATE TABLE matrix_account_data (
    -- The full Matrix user ID (`@alice:example.org`).
    user_id text NOT NULL,
    -- The room ID, or the empty string for global account data.
    room_id text NOT NULL DEFAULT '',
    -- The account data event type.
    type text NOT NULL,
    content jsonb NOT NULL,
    stream_id bigserial NOT NULL,
    PRIMARY KEY (user_id, room_id, type)
);

-- Changes of one user since a position.
CREATE INDEX matrix_account_data_user_stream_idx ON matrix_account_data (user_id, stream_id);
-- The highest position of the whole stream.
CREATE INDEX matrix_account_data_stream_idx ON matrix_account_data (stream_id);

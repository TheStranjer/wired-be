-- Device-list change stream (WBE-977).
--
-- A user whose devices or device keys change is recorded here, so a client
-- that encrypts to them learns to re-query their keys: `/sync` reports the
-- users in `device_lists.changed` and `/keys/changes` returns them between two
-- sync tokens. `stream_id` is the `device_lists` position of a stream token.
-- `user_id` is the full Matrix user ID, as in `matrix_memberships`. Shape
-- follows Synapse's `device_lists_stream`.
CREATE TABLE matrix_device_list_stream (
    stream_id   bigserial   PRIMARY KEY,
    user_id     text        NOT NULL,
    inserted_at timestamptz NOT NULL DEFAULT now()
);

CREATE INDEX matrix_device_list_stream_user_idx
    ON matrix_device_list_stream (user_id, stream_id);

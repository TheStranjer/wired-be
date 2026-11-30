-- Cached device lists of users on other servers (WBE-1038).
--
-- For a remote user who shares a room with a local user, the devices and
-- cross-signing keys their server last told us about, so `/keys/query` can
-- answer without a federation request. `matrix_remote_device_stream` says how
-- fresh the copy is: `stream_id` is the id of the last `m.device_list_update`
-- (or `/user/devices` snapshot) applied, NULL when the copy came from a
-- `/user/keys/query` answer that carries none; `stale` is set when an update
-- was missed, and the copy is then not served. Users are full Matrix user IDs.
-- Shape follows Synapse's `device_lists_remote_cache`,
-- `user_signature_stream` and `device_lists_remote_extremeties`.
CREATE TABLE matrix_remote_devices (
    user_id      text  NOT NULL,
    device_id    text  NOT NULL,
    -- The device's `device_keys` object, as its server sent it.
    keys         jsonb NOT NULL,
    display_name text,
    PRIMARY KEY (user_id, device_id)
);

-- The master and self-signing keys of the user; the user-signing key is
-- private to its owner and never leaves their server.
CREATE TABLE matrix_remote_cross_signing (
    user_id  text  NOT NULL,
    key_type text  NOT NULL CHECK (key_type IN ('master', 'self_signing')),
    key_json jsonb NOT NULL,
    PRIMARY KEY (user_id, key_type)
);

CREATE TABLE matrix_remote_device_stream (
    user_id   text    PRIMARY KEY,
    stream_id bigint,
    stale     boolean NOT NULL DEFAULT false
);

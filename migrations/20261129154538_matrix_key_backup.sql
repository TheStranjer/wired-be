-- Server-side key backup (WBE-968): `matrix_backup_versions` and
-- `matrix_backup_keys`.
--
-- Clients back up their encrypted room keys so a new device can read old
-- messages. The server stores opaque blobs and never decrypts. Shape follows
-- Synapse's `e2e_room_keys_versions` and `e2e_room_keys`.
CREATE TABLE matrix_backup_versions (
    user_id uuid NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    -- The client-visible version; one sequence for all accounts, sent as a string.
    version bigserial NOT NULL,
    algorithm text NOT NULL,
    auth_data jsonb NOT NULL,
    -- Changes whenever the backup's keys change, so a client can tell cheaply.
    etag bigint NOT NULL DEFAULT 0,
    -- A deleted version stays so its number is never handed out again.
    deleted boolean NOT NULL DEFAULT false,
    PRIMARY KEY (user_id, version)
);

-- One session key of one room in one backup version.
CREATE TABLE matrix_backup_keys (
    user_id uuid NOT NULL,
    version bigint NOT NULL,
    room_id text NOT NULL,
    session_id text NOT NULL,
    first_message_index bigint NOT NULL,
    forwarded_count bigint NOT NULL,
    is_verified boolean NOT NULL,
    -- The encrypted session data, opaque to the server.
    session_data jsonb NOT NULL,
    PRIMARY KEY (user_id, version, room_id, session_id),
    FOREIGN KEY (user_id, version)
        REFERENCES matrix_backup_versions (user_id, version) ON DELETE CASCADE
);

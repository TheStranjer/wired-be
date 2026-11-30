-- `matrix_media`: one row per file in the Matrix content repository (WBE-965).
--
-- A file is addressed as `mxc://<server_name>/<media_id>`. The bytes live in
-- the uploader backend (`AppState.uploader`) under `storage_key`; this row
-- holds what the repository must answer without reading them.
CREATE TABLE matrix_media (
    server_name text NOT NULL,
    media_id text NOT NULL,
    -- The uploader's Matrix user id, e.g. `@alice:example.org`.
    uploader text NOT NULL,
    content_type text NOT NULL,
    -- The name the uploader gave the file, if any.
    filename text,
    size bigint NOT NULL CHECK (size >= 0),
    -- Where the uploader backend put the bytes.
    storage_key text NOT NULL,
    inserted_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (server_name, media_id)
);

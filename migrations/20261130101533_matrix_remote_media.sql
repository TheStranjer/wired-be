-- `matrix_remote_media`: other servers' media cached for local clients (WBE-1043).
--
-- A client's download of `mxc://<server_name>/<media_id>` for another server's
-- file fetches it over federation once; the bytes then live in the uploader
-- backend under `storage_key`. `fetched_at` is when the copy was made.
CREATE TABLE matrix_remote_media (
    server_name text NOT NULL,
    media_id text NOT NULL,
    content_type text NOT NULL,
    -- The name the remote server gave the file, if any.
    filename text,
    size bigint NOT NULL CHECK (size >= 0),
    -- Where the uploader backend put the bytes.
    storage_key text NOT NULL,
    fetched_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (server_name, media_id)
);

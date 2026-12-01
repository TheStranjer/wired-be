-- `matrix_media_pending`: media ids reserved by `POST /_matrix/media/v1/create`
-- (WBE-1086) and not yet uploaded.
--
-- The row is deleted in the same transaction that records the upload in
-- `matrix_media`; a reservation nobody uploads to is ignored once
-- `expires_at` has passed and deleted by the next reservation.
CREATE TABLE matrix_media_pending (
    server_name text NOT NULL,
    media_id text NOT NULL,
    -- The reserving user's Matrix id, e.g. `@alice:example.org`.
    uploader text NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    expires_at timestamptz NOT NULL,
    PRIMARY KEY (server_name, media_id)
);

CREATE INDEX matrix_media_pending_uploader_idx ON matrix_media_pending (uploader);
CREATE INDEX matrix_media_pending_expires_idx ON matrix_media_pending (expires_at);

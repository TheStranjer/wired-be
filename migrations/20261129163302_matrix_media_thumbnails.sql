-- `matrix_media_thumbnails`: the thumbnails made of a local Matrix image (WBE-975).
--
-- Each row is one stored thumbnail of `mxc://<server_name>/<media_id>`. The
-- bytes live in the uploader backend under `storage_key`. `width` and `height`
-- are the thumbnail's own pixel size; `method` is `crop` or `scale`, how it was
-- made. A thumbnail is never an upscale, so two sizes asked of a small image
-- can come out the same; the primary key keeps one of them.
CREATE TABLE matrix_media_thumbnails (
    server_name text NOT NULL,
    media_id text NOT NULL,
    width integer NOT NULL CHECK (width > 0),
    height integer NOT NULL CHECK (height > 0),
    method text NOT NULL CHECK (method IN ('crop', 'scale')),
    content_type text NOT NULL,
    -- Where the uploader backend put the bytes.
    storage_key text NOT NULL,
    size bigint NOT NULL CHECK (size >= 0),
    PRIMARY KEY (server_name, media_id, width, height, method),
    FOREIGN KEY (server_name, media_id)
        REFERENCES matrix_media (server_name, media_id) ON DELETE CASCADE
);

-- `matrix_url_preview`: the answers of `GET /_matrix/client/v1/media/preview_url`
-- (WBE-1087), kept for an hour so a page and its image are not fetched again
-- for every client that sees the same link.
--
-- A row is one preview of one URL for one hour-long `ts_bucket` of the
-- request's `ts` (milliseconds since the epoch divided by an hour). It is
-- fresh for an hour after `fetched_at`; an older row is ignored and replaced
-- by the next fetch, and the writer deletes rows a day old.
CREATE TABLE matrix_url_preview (
    url text NOT NULL,
    ts_bucket bigint NOT NULL,
    -- The JSON body answered to the client, `og:image` already an `mxc://` URI.
    preview jsonb NOT NULL,
    fetched_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (url, ts_bucket)
);

CREATE INDEX matrix_url_preview_fetched_idx ON matrix_url_preview (fetched_at);

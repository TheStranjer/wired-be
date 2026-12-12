-- Decay-free engagement of recent public original posts (the Connected
-- feed and trends apply the time decay at read). One row per status,
-- recomputed by models::post_rank::refresh whenever a count moves.
CREATE TABLE post_rank_base (
    status_id uuid PRIMARY KEY REFERENCES statuses(id) ON DELETE CASCADE,
    author_id uuid NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    posted_at timestamptz NOT NULL,
    local boolean NOT NULL,
    domain text,
    likes integer NOT NULL DEFAULT 0,
    reactions integer NOT NULL DEFAULT 0,
    boosts integer NOT NULL DEFAULT 0,
    talk integer NOT NULL DEFAULT 0,
    base double precision GENERATED ALWAYS AS
        (likes + reactions + 2 * boosts + 2 * talk) STORED,
    peer_boost double precision NOT NULL DEFAULT 0,
    peer_domain text,
    updated_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX post_rank_base_posted_at_idx ON post_rank_base (posted_at);
CREATE INDEX post_rank_base_author_id_idx ON post_rank_base (author_id);

-- What a remote post's home server reports (likes/shares/replies
-- totalItems); NULL when it reports nothing. Local counters keep meaning
-- "what this instance has seen".
ALTER TABLE statuses
    ADD COLUMN remote_favourites_count integer,
    ADD COLUMN remote_reblogs_count integer,
    ADD COLUMN remote_replies_count integer,
    ADD COLUMN remote_counts_fetched_at timestamptz;

-- Per-day affinity points of a local viewer for an author and for a
-- hashtag (the Connected feed sums the last 90 days; a prune drops older
-- days). Aggregates only: no row names a status.
CREATE TABLE viewer_author_affinity (
    viewer_id uuid NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    author_id uuid NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    day date NOT NULL,
    points double precision NOT NULL DEFAULT 0,
    PRIMARY KEY (viewer_id, author_id, day)
);
CREATE INDEX viewer_author_affinity_day_idx ON viewer_author_affinity (day);

CREATE TABLE viewer_tag_affinity (
    viewer_id uuid NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    hashtag_id uuid NOT NULL REFERENCES hashtags(id) ON DELETE CASCADE,
    day date NOT NULL,
    points double precision NOT NULL DEFAULT 0,
    PRIMARY KEY (viewer_id, hashtag_id, day)
);
CREATE INDEX viewer_tag_affinity_day_idx ON viewer_tag_affinity (day);

-- Follows that started from Connected: the follower had a post by the
-- followee in a recent Connected ranking when they followed.
CREATE TABLE connected_discoveries (
    follower_id uuid NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    followee_id uuid NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    followed_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (follower_id, followee_id)
);

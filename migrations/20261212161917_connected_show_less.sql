-- Posts a viewer asked to see less of in the Connected feed.
CREATE TABLE connected_show_less (
    viewer_id uuid NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    status_id uuid NOT NULL REFERENCES statuses(id) ON DELETE CASCADE,
    created_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (viewer_id, status_id)
);
CREATE INDEX connected_show_less_created_at_idx ON connected_show_less (created_at);

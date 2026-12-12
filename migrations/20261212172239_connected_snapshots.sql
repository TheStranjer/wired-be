-- A viewer's ranked Connected feed, kept 15 minutes for paging.
CREATE TABLE connected_snapshots (
    token uuid PRIMARY KEY,
    user_id uuid NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    status_ids uuid[] NOT NULL,
    reasons jsonb NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX connected_snapshots_created_at_idx ON connected_snapshots (created_at);

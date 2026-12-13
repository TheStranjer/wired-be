-- What the Connected timeline showed readers who opted in to learning,
-- with the features each post was ranked on. Kept 30 days; deleted when
-- the reader leaves the learning tier.
CREATE TABLE connected_served (
    user_id uuid NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    status_id uuid NOT NULL REFERENCES statuses (id) ON DELETE CASCADE,
    served_at timestamptz NOT NULL DEFAULT now(),
    schema_version smallint NOT NULL,
    features double precision[] NOT NULL,
    score double precision NOT NULL,
    exploration boolean NOT NULL,
    -- Filled by impression reports.
    dwell_ms integer,
    opened_thread boolean NOT NULL DEFAULT false,
    opened_media boolean NOT NULL DEFAULT false,
    opened_profile boolean NOT NULL DEFAULT false,
    opened_link boolean NOT NULL DEFAULT false,
    PRIMARY KEY (user_id, status_id)
);

CREATE INDEX connected_served_served_at ON connected_served (served_at);
-- Keeps deleting a status from scanning the whole log for its rows.
CREATE INDEX connected_served_status_id ON connected_served (status_id);

-- `matrix_uia_sessions`: user-interactive authentication sessions (WBE-970).
--
-- An endpoint that needs proof from the client (registration, later the
-- password check of a device deletion) answers 401 with a `session`, and the
-- client retries with `auth: {type, session, ...}` until every stage of one
-- flow is complete. A row is one such conversation: `completed_stages` holds
-- the stage types the client has passed, `params` the per-stage parameters the
-- server sent with the 401, and `expires_at` is when the session stops being
-- accepted (30 minutes after it was created).
CREATE TABLE matrix_uia_sessions (
    session_id text PRIMARY KEY,
    completed_stages text[] NOT NULL DEFAULT '{}',
    params jsonb NOT NULL DEFAULT '{}'::jsonb,
    expires_at timestamptz NOT NULL
);

CREATE INDEX matrix_uia_sessions_expires_at_idx ON matrix_uia_sessions (expires_at);

-- Matrix content reports (WBE-1020): a local Matrix user telling the
-- moderators about a Matrix event, room or user. The target may be remote and
-- has no `users` row, while `reports.target_id` is a NOT NULL reference to
-- `users` that the whole moderation surface (entities, the Flag federation,
-- notifications) reads as an account, so a sibling table holds these reports
-- instead of nullable columns on `reports`. The admin report listing includes
-- them beside the fedi reports.
CREATE TABLE matrix_reports (
    -- UUIDv7 made in Rust (decision 4); no database-side default.
    id uuid PRIMARY KEY,
    -- The reporting account. Deleting it deletes the reports it filed.
    reporter_id uuid NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    -- What is reported: one event, one room or one user.
    kind text NOT NULL
        CONSTRAINT matrix_reports_kind_check
        CHECK (kind IN ('event', 'room', 'user')),
    -- The reported room's ID (an event report names its room too). No
    -- foreign key: the room may be remote and is not a row of ours.
    matrix_room_id text,
    -- The reported event's ID (event reports only).
    matrix_event_id text,
    -- The reported user's Matrix ID (user reports only); may be remote.
    matrix_user_id text,
    -- What the reporter wrote; empty when they said nothing.
    reason text NOT NULL DEFAULT '',
    -- The legacy `score` of an event report (-100 offensive .. 0 inoffensive),
    -- when the client sent one.
    score bigint,
    -- The reported event's PDU as stored when the report was filed, so the
    -- moderators see what was reported even if it is later redacted or lost.
    event_snapshot jsonb,
    -- Moderation lifecycle, the same three states as `reports.state`.
    state text NOT NULL DEFAULT 'open'
        CONSTRAINT matrix_reports_state_check
        CHECK (state IN ('open', 'closed', 'resolved')),
    inserted_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    -- Each kind names exactly its own target columns.
    CONSTRAINT matrix_reports_target_check CHECK (
        (kind = 'event' AND matrix_room_id IS NOT NULL
            AND matrix_event_id IS NOT NULL AND matrix_user_id IS NULL)
        OR (kind = 'room' AND matrix_room_id IS NOT NULL
            AND matrix_event_id IS NULL AND matrix_user_id IS NULL)
        OR (kind = 'user' AND matrix_user_id IS NOT NULL
            AND matrix_room_id IS NULL AND matrix_event_id IS NULL)
    )
);

-- The reports one account filed.
CREATE INDEX matrix_reports_reporter_id_idx ON matrix_reports (reporter_id);
-- The moderation queue, read per state and newest first.
CREATE INDEX matrix_reports_state_idx ON matrix_reports (state, id DESC);

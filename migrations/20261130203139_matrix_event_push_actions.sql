-- `matrix_event_push_actions`: which events notify which local users (WBE-1014).
--
-- A background job evaluates every accepted live event against the push rules
-- of the room's local members and writes one row per member the event
-- notifies or highlights. `/sync` counts the rows after a user's latest read
-- receipt (`unread_notifications`), and `GET /notifications` lists them.
-- `stream_ordering` is the event's `matrix_events.stream_ordering`, so a row
-- compares directly with a receipt's event. `thread_id` is the root of the
-- thread the event is in, or `main`. `actions` is the action list of the rule
-- that matched, as the spec's `/notifications` returns it. A daily job deletes
-- rows older than 30 days. No foreign keys, as with the other Matrix tables.
CREATE TABLE matrix_event_push_actions (
    event_id        text NOT NULL,
    user_id         text NOT NULL,
    room_id         text NOT NULL,
    stream_ordering bigint NOT NULL,
    notify          boolean NOT NULL,
    highlight       boolean NOT NULL,
    thread_id       text NOT NULL DEFAULT 'main',
    actions         jsonb NOT NULL,
    inserted_at     timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (event_id, user_id)
);

CREATE INDEX matrix_event_push_actions_user_room
    ON matrix_event_push_actions (user_id, room_id, stream_ordering);
CREATE INDEX matrix_event_push_actions_user_stream
    ON matrix_event_push_actions (user_id, stream_ordering);
CREATE INDEX matrix_event_push_actions_inserted_at
    ON matrix_event_push_actions (inserted_at);

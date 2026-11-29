-- Matrix room events and the event graph (WBE-936).
--
-- A room is a DAG of events (PDUs): each event names its `prev_events` (graph
-- parents) and `auth_events` (the events that authorise it), and the current
-- leaves are the room's forward extremities. Shape and indexes follow
-- Synapse's `events`, `event_edges`, `event_auth` and
-- `event_forward_extremities` tables. No foreign keys: an event may name
-- parents and auth events this server has not stored yet (backfill gaps,
-- outliers), and a room's events are fetched by `room_id` text alone.

CREATE TABLE matrix_rooms (
    room_id       text PRIMARY KEY,
    room_version  text NOT NULL,
    creator       text NOT NULL,
    is_public     boolean NOT NULL DEFAULT false,
    -- True while only part of the room's state is known (a faster join).
    partial_state boolean NOT NULL DEFAULT false,
    inserted_at   timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE matrix_events (
    event_id             text PRIMARY KEY,
    room_id              text NOT NULL,
    "type"               text NOT NULL,
    -- NULL for a non-state event; the empty string is a valid state key.
    state_key            text,
    sender               text NOT NULL,
    origin_server_ts     bigint NOT NULL,
    depth                bigint NOT NULL,
    -- The order this server persisted the events in.
    stream_ordering      bigserial NOT NULL UNIQUE,
    topological_ordering bigint NOT NULL,
    -- The whole PDU, as received or built.
    json                 jsonb NOT NULL,
    -- True when the event is held without its place in the graph known.
    outlier              boolean NOT NULL DEFAULT false,
    -- Why the event failed the auth rules; NULL when it did not.
    rejected_reason      text,
    -- True when it passed auth against its own prev state but not the
    -- room's current state.
    soft_failed          boolean NOT NULL DEFAULT false,
    -- The event ID of the redaction that applies to this event, if any.
    redacted_by          text,
    inserted_at          timestamptz NOT NULL DEFAULT now()
);

CREATE INDEX matrix_events_room_stream
    ON matrix_events (room_id, stream_ordering);
CREATE INDEX matrix_events_room_topological
    ON matrix_events (room_id, topological_ordering, stream_ordering);
CREATE INDEX matrix_events_room_type_state_key
    ON matrix_events (room_id, "type", state_key);

CREATE TABLE matrix_event_edges (
    event_id      text NOT NULL,
    prev_event_id text NOT NULL,
    PRIMARY KEY (event_id, prev_event_id)
);

CREATE INDEX matrix_event_edges_prev_event_id
    ON matrix_event_edges (prev_event_id);

CREATE TABLE matrix_event_auth (
    event_id text NOT NULL,
    auth_id  text NOT NULL,
    PRIMARY KEY (event_id, auth_id)
);

CREATE TABLE matrix_forward_extremities (
    room_id  text NOT NULL,
    event_id text NOT NULL,
    PRIMARY KEY (room_id, event_id)
);

-- Matrix room state as state groups (WBE-942).
--
-- The state of a room at an event is a map `(event type, state key) -> event
-- id`. Storing it whole per event is too big, so a state group is a delta on
-- `prev_group`, with a full snapshot (`prev_group` NULL) every so often; the
-- model caps a chain at 50 deltas. Shape follows Synapse's `state_groups`,
-- `state_groups_state`, `state_group_edges` and `event_to_state_groups`.

CREATE TABLE matrix_state_groups (
    id         bigserial PRIMARY KEY,
    room_id    text NOT NULL,
    -- NULL for a full snapshot; otherwise the group this one is a delta on.
    prev_group bigint REFERENCES matrix_state_groups (id),
    -- Deltas since the last snapshot: 0 for a snapshot.
    depth      integer NOT NULL DEFAULT 0 CHECK (depth >= 0)
);

CREATE INDEX matrix_state_groups_room_idx ON matrix_state_groups (room_id);
CREATE INDEX matrix_state_groups_prev_idx ON matrix_state_groups (prev_group);

-- A snapshot holds the whole room state; a delta holds only the entries that
-- were added or changed relative to `prev_group`.
CREATE TABLE matrix_state_group_entries (
    state_group bigint NOT NULL REFERENCES matrix_state_groups (id) ON DELETE CASCADE,
    "type"      text NOT NULL,
    state_key   text NOT NULL,
    event_id    text NOT NULL,
    PRIMARY KEY (state_group, "type", state_key)
);

-- The state before and after each event: equal for a non-state event.
CREATE TABLE matrix_event_state (
    event_id     text PRIMARY KEY,
    state_before bigint NOT NULL REFERENCES matrix_state_groups (id),
    state_after  bigint NOT NULL REFERENCES matrix_state_groups (id)
);

CREATE INDEX matrix_event_state_before_idx ON matrix_event_state (state_before);
CREATE INDEX matrix_event_state_after_idx ON matrix_event_state (state_after);

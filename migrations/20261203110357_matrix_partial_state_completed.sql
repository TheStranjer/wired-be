-- When a room's partial state was completed (WBE-1119).
--
-- The members a resync adds are older events than the join, so `/sync` sees
-- no change after a client's position. The resync records here a position of
-- the rooms stream of its own, taken from the sequence of
-- `matrix_events.stream_ordering`, and `/sync` sends the room whole to a
-- client whose position is before it.

CREATE TABLE matrix_partial_state_completed (
    room_id         text PRIMARY KEY,
    stream_ordering bigint NOT NULL
);

-- The rooms stream's position is the larger of this table's and the events'.
CREATE INDEX matrix_partial_state_completed_stream
    ON matrix_partial_state_completed (stream_ordering);

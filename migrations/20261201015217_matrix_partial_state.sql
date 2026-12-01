-- Faster joins with partial state (WBE-1034).
--
-- A room joined with `omit_members=true` has `matrix_rooms.partial_state`
-- set until a job on `matrix_background` has fetched the members it left
-- out. While it is set, the servers the resident server named in
-- `servers_in_room` are kept here: they are asked for the missing state and
-- they receive what we send to the room.

CREATE TABLE matrix_partial_state_servers (
    room_id text NOT NULL,
    server  text NOT NULL,
    PRIMARY KEY (room_id, server)
);

-- Events other servers pushed while a room's state was partial and that the
-- room's auth rules refused for want of the missing members. The resync
-- hands them to the receiving pipeline again once the state is complete.
CREATE TABLE matrix_partial_state_pending (
    id          bigserial PRIMARY KEY,
    room_id     text NOT NULL,
    origin      text NOT NULL,
    pdu         jsonb NOT NULL,
    inserted_at timestamptz NOT NULL DEFAULT now()
);

CREATE INDEX matrix_partial_state_pending_room
    ON matrix_partial_state_pending (room_id, id);

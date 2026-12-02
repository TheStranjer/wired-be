-- Knocks of local users on rooms on other servers (WBE-1083).
--
-- A server that is not in a room has no events of it, so a knock is kept as
-- the stub the resident server answered `send_knock` with: the knock event,
-- the server that took it (which gets the rescinding `make_leave`/`send_leave`)
-- and the `knock_room_state` (stripped state events, enough for a client to
-- show the knock in `rooms.knock`). The row is dropped when the knock is
-- rescinded. Users are full Matrix user IDs. Sibling of
-- `matrix_invite_room_state`.
CREATE TABLE matrix_knock_room_state (
    room_id          text  NOT NULL,
    user_id          text  NOT NULL,
    -- The `m.room.member` knock event.
    event_id         text  NOT NULL,
    -- The resident server that accepted the knock.
    server           text  NOT NULL,
    -- The stripped state events that came with the answer.
    knock_room_state jsonb NOT NULL DEFAULT '[]'::jsonb,
    inserted_at      timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (room_id, user_id)
);

CREATE INDEX matrix_knock_room_state_user
    ON matrix_knock_room_state (user_id);

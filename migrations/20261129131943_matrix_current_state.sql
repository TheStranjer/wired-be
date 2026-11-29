-- Matrix current room state and memberships (WBE-943).
--
-- "Who is in this room?" and "which rooms is this user in?" are asked by almost
-- every request, so the current state is kept denormalised instead of being
-- resolved from state groups each time. `matrix_current_state` follows
-- Synapse's `current_state_events`; `matrix_memberships` follows its
-- `local_current_membership` and `room_memberships`, merged into one table.
-- No foreign keys, as with `matrix_events`; `user_id` is text because remote
-- members have no `users` row.

CREATE TABLE matrix_current_state (
    room_id   text NOT NULL,
    "type"    text NOT NULL,
    state_key text NOT NULL,
    event_id  text NOT NULL,
    PRIMARY KEY (room_id, "type", state_key)
);

CREATE TABLE matrix_memberships (
    room_id         text NOT NULL,
    user_id         text NOT NULL,
    -- join, invite, leave, ban or knock: the `membership` of the member event.
    membership      text NOT NULL,
    -- The `m.room.member` event this row was read from.
    event_id        text NOT NULL,
    stream_ordering bigint NOT NULL,
    sender          text NOT NULL,
    display_name    text,
    avatar_url      text,
    PRIMARY KEY (room_id, user_id)
);

CREATE INDEX matrix_memberships_user_membership
    ON matrix_memberships (user_id, membership);
CREATE INDEX matrix_memberships_room_membership
    ON matrix_memberships (room_id, membership);

-- Invites of local users to rooms on other servers (WBE-1032).
--
-- A server that is not in a room has no events of it, so an invite is kept as
-- the stub the inviting server sent: who invited, the invite event and the
-- `invite_room_state` (a few stripped state events, enough for a client to
-- show the invite). The row is dropped when the invite is rejected or
-- accepted. Users are full Matrix user IDs. Shape follows Synapse's
-- `local_invites`.
CREATE TABLE matrix_invite_room_state (
    room_id           text  NOT NULL,
    user_id           text  NOT NULL,
    -- The user that sent the invite; the inviting server is their server.
    sender            text  NOT NULL,
    -- The `m.room.member` invite event.
    event_id          text  NOT NULL,
    -- The stripped state events that came with the invite.
    invite_room_state jsonb NOT NULL DEFAULT '[]'::jsonb,
    inserted_at       timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (room_id, user_id)
);

CREATE INDEX matrix_invite_room_state_user
    ON matrix_invite_room_state (user_id);

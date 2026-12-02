-- `matrix_server_notice_rooms`: each local user's server-notices room (WBE-1106).
--
-- A server notice is sent into one private room per user, made by the
-- server-notices account and reused for every later notice, even after the
-- user left it (the user is invited again). A user cannot reject the invite
-- of their notices room, so the leave endpoint asks this table. Deleting the
-- user deletes the row; the room itself stays in `matrix_rooms`.
CREATE TABLE matrix_server_notice_rooms (
    user_id uuid PRIMARY KEY REFERENCES users (id) ON DELETE CASCADE,
    room_id text NOT NULL UNIQUE
);

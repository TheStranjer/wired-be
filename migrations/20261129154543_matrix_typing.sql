-- Matrix typing notifications (WBE-963).
--
-- Typing state is short-lived and never a room event: who is typing in which
-- room, until when. Postgres is the store the app processes share, and the
-- table is UNLOGGED because losing it in a crash only means everyone stops
-- typing.
--
-- `stream_id` is the typing stream position (`StreamToken.typing`): every
-- change of a room's typers takes a new one from the sequence, so `/sync`
-- finds the rooms that changed since a position. A user who stops typing, or
-- whose timeout the sweep finds run out, keeps their row as a tombstone
-- (`typing = false`, `expires_at` = when) so that change is still found; the
-- sweep deletes tombstones once no client could still be waiting for them.
-- Readers treat a row as typing only while `typing` holds and `expires_at`
-- is in the future.

CREATE UNLOGGED TABLE matrix_typing (
    room_id    text        NOT NULL,
    user_id    text        NOT NULL,
    expires_at timestamptz NOT NULL,
    stream_id  bigserial   NOT NULL,
    typing     boolean     NOT NULL DEFAULT true,
    PRIMARY KEY (room_id, user_id)
);

CREATE INDEX matrix_typing_stream_id ON matrix_typing (stream_id);
CREATE INDEX matrix_typing_expires_at ON matrix_typing (expires_at);

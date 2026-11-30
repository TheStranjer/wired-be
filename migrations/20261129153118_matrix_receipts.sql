-- Matrix read receipts and the fully-read marker (WBE-1003).
--
-- One row per `(room, user, receipt type, thread)`: the newest event the user
-- has read there. `receipt_type` is `m.read`, `m.read.private` or, until room
-- account data has its own table, `m.fully_read`. `thread_id` is the empty
-- string for an unthreaded receipt, so it can sit in the primary key.
-- `stream_id` is the receipts stream position (`StreamToken.receipts`): every
-- write takes a fresh value from its sequence, so a client syncing from an
-- older position sees the row again. No foreign keys, as with the other
-- Matrix tables; `user_id` is text because remote users have no `users` row.

CREATE TABLE matrix_receipts (
    room_id      text NOT NULL,
    user_id      text NOT NULL,
    receipt_type text NOT NULL,
    thread_id    text NOT NULL DEFAULT '',
    event_id     text NOT NULL,
    -- When the receipt was sent, in milliseconds since the epoch.
    ts           bigint NOT NULL,
    stream_id    bigserial NOT NULL,
    PRIMARY KEY (room_id, user_id, receipt_type, thread_id)
);

CREATE UNIQUE INDEX matrix_receipts_stream_id
    ON matrix_receipts (stream_id);
CREATE INDEX matrix_receipts_room_stream
    ON matrix_receipts (room_id, stream_id);

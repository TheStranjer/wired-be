-- Deleted push rules stay as tombstones (WBE-1012).
--
-- A user's rules changed after a client's position when one of their rows
-- carries a larger `stream_id`. Deleting a row would lose that position, so a
-- delete marks the row `deleted` and stamps it with a fresh `stream_id`
-- instead. Readers skip deleted rows; writing the rule again revives it.
ALTER TABLE matrix_push_rules ADD COLUMN deleted boolean NOT NULL DEFAULT false;

-- `matrix_event_txns.inserted_at`: when a transaction was recorded (WBE-998).
--
-- A job on `matrix_background` deletes the transactions recorded more than 24
-- hours ago, so the table does not grow with every message sent. Rows that
-- exist already count as recorded at the time of this migration.
ALTER TABLE matrix_event_txns
    ADD COLUMN inserted_at timestamptz NOT NULL DEFAULT now();

CREATE INDEX matrix_event_txns_inserted_at ON matrix_event_txns (inserted_at);

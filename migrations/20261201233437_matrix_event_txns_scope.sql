-- `matrix_event_txns.scope`: the endpoint a transaction was sent to (WBE-1100).
--
-- A transaction ID is scoped to the device and the endpoint path (the room and
-- the event type for `/send`, the room and target for `/redact`), so the same
-- ID used in another room is a new transaction. Rows that exist already have
-- the empty scope; they are forgotten within a day anyway.
ALTER TABLE matrix_event_txns
    ADD COLUMN scope text NOT NULL DEFAULT '';

ALTER TABLE matrix_event_txns DROP CONSTRAINT matrix_event_txns_pkey;

ALTER TABLE matrix_event_txns
    ADD PRIMARY KEY (user_id, device_id, scope, txn_id);

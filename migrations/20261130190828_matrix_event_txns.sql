-- `matrix_event_txns`: the client transaction an event was sent in (WBE-1001).
--
-- `PUT /rooms/{roomId}/send/{eventType}/{txnId}` records, for the event it
-- creates, the sending device and the client's transaction id. A repeated
-- transaction finds its event here, and `/sync` shows `unsigned.transaction_id`
-- on the event for the device that sent it, never for another one. No foreign
-- keys: the event may be stored in the same transaction, and a device that is
-- deleted keeps the history of what it sent.
CREATE TABLE matrix_event_txns (
    user_id  text NOT NULL,
    device_id text NOT NULL,
    txn_id   text NOT NULL,
    event_id text NOT NULL,
    PRIMARY KEY (user_id, device_id, txn_id)
);

CREATE UNIQUE INDEX matrix_event_txns_event_id
    ON matrix_event_txns (event_id);

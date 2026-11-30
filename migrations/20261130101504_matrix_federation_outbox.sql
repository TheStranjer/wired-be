-- Outbound federation queue (WBE-1024).
--
-- One row per PDU or EDU waiting to be sent to a destination server. A PDU's
-- `payload` is the JSON string of its event ID (the event itself is read from
-- `matrix_events` when the transaction is built); an EDU's `payload` is the EDU
-- JSON (`edu_type` and `content`). Rows are deleted once a transaction that
-- carried them was accepted, or when an EDU has grown stale.
CREATE TABLE matrix_federation_outbox (
    id          bigserial   PRIMARY KEY,
    destination text        NOT NULL,
    kind        text        NOT NULL CHECK (kind IN ('pdu', 'edu')),
    payload     jsonb       NOT NULL,
    inserted_at timestamptz NOT NULL DEFAULT now()
);

CREATE INDEX matrix_federation_outbox_destination_id
    ON matrix_federation_outbox (destination, id);

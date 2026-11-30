-- `matrix_federation_txns`: inbound federation transactions already handled (WBE-1022).
--
-- A server that does not see our answer to `PUT /_matrix/federation/v1/send/{txnId}`
-- sends the same transaction again. A row keeps the response of the first
-- delivery of `(origin, txn_id)`, so the repeat gets it back without its PDUs
-- and EDUs being processed twice. Rows older than 24 hours are swept.
CREATE TABLE matrix_federation_txns (
    origin text NOT NULL,
    txn_id text NOT NULL,
    response jsonb NOT NULL,
    inserted_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (origin, txn_id)
);

CREATE INDEX matrix_federation_txns_inserted_at_idx ON matrix_federation_txns (inserted_at);

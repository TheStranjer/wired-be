-- `matrix_register_nonces`: nonces of the shared-secret admin registration (WBE-981).
--
-- `GET /_synapse/admin/v1/register` hands out a nonce; `POST` has to sign it
-- with the shared secret and uses it up. A nonce is single use and lives 60
-- seconds, so the table holds a handful of rows at a time and nothing in it is
-- worth surviving a crash: it is UNLOGGED. `expires_at` is when the nonce
-- stops being accepted.
CREATE UNLOGGED TABLE matrix_register_nonces (
    nonce text PRIMARY KEY,
    expires_at timestamptz NOT NULL
);

CREATE INDEX matrix_register_nonces_expires_at_idx ON matrix_register_nonces (expires_at);

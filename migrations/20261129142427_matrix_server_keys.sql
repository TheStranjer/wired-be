-- Signing keys of other Matrix servers, cached for the notary endpoints (WBE-946).
--
-- One row per `(server_name, key_id)`; `key_id` is the full `ed25519:<id>`.
-- `public_key` is the unpadded standard base64 of the key, `valid_until_ts`
-- milliseconds since the Unix epoch, as the origin gave it. `key_json` is the
-- whole signed `/_matrix/key/v2/server` response as received, so the notary
-- can answer with the origin's own signatures. `fetched_at` is when it was
-- fetched.
CREATE TABLE matrix_server_keys (
    server_name     text        NOT NULL,
    key_id          text        NOT NULL,
    public_key      text        NOT NULL,
    valid_until_ts  bigint      NOT NULL,
    fetched_at      timestamptz NOT NULL DEFAULT now(),
    key_json        jsonb       NOT NULL,
    PRIMARY KEY (server_name, key_id)
);

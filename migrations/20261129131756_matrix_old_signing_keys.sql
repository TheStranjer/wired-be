-- Matrix server signing keys this homeserver no longer signs with (WBE-937).
--
-- The current key lives in `instance_secrets`. When a configured key
-- replaces a stored one, the stored key's public half moves here, so it can
-- still be advertised under `old_verify_keys` and old signatures keep
-- verifying. `key_id` is the full `ed25519:<id>`, `public_key` the unpadded
-- standard base64 of the 32-byte public key, `expired_ts` milliseconds since
-- the Unix epoch.
CREATE TABLE matrix_old_signing_keys (
    key_id      text   PRIMARY KEY,
    public_key  text   NOT NULL,
    expired_ts  bigint NOT NULL
);

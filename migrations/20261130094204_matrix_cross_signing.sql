-- Cross-signing keys and signatures (WBE-984).
--
-- A user's master, self-signing and user-signing public keys, and the
-- signatures the cross-signing keys and devices made over other keys. The
-- server stores and serves public material only. Users are full Matrix user
-- IDs, as in `matrix_device_list_stream`. Shape follows Synapse's
-- `e2e_cross_signing_keys` and `e2e_cross_signing_signatures`.
CREATE SEQUENCE matrix_cross_signing_stream_seq;

-- One row per user and key type (`master`, `self_signing`, `user_signing`);
-- `stream_id` moves each time the key is replaced.
CREATE TABLE matrix_cross_signing_keys (
    user_id   text   NOT NULL,
    key_type  text   NOT NULL CHECK (key_type IN ('master', 'self_signing', 'user_signing')),
    key_json  jsonb  NOT NULL,
    stream_id bigint NOT NULL DEFAULT nextval('matrix_cross_signing_stream_seq'),
    PRIMARY KEY (user_id, key_type)
);

-- A signature by `signer_key_id` (`ed25519:ID`) of `signer_user` over a key of
-- `target_user`: a device id, or the bare id of a cross-signing key.
CREATE TABLE matrix_e2e_signatures (
    signer_user   text NOT NULL,
    signer_key_id text NOT NULL,
    target_user   text NOT NULL,
    target_key_id text NOT NULL,
    signature     text NOT NULL,
    PRIMARY KEY (signer_user, signer_key_id, target_user, target_key_id)
);

CREATE INDEX matrix_e2e_signatures_target_idx
    ON matrix_e2e_signatures (target_user, target_key_id);

-- A user whose cross-signing keys may be replaced without user-interactive
-- auth until `expires_at`; another endpoint writes it.
CREATE TABLE matrix_cross_signing_reset_approvals (
    user_id    text        PRIMARY KEY,
    expires_at timestamptz NOT NULL
);

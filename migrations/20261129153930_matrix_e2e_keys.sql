-- End-to-end encryption keys a Matrix device publishes (WBE-966).
--
-- The server stores and hands out public keys and never sees plaintext. Every
-- table hangs off `matrix_devices`, so deleting a device (or its account)
-- deletes its keys. Shapes follow Synapse's `e2e_device_keys_json`,
-- `e2e_one_time_keys_json` and `e2e_fallback_keys_json`.

-- The signed identity keys of a device, uploaded once and replaced when the
-- device uploads different ones.
CREATE TABLE matrix_device_keys (
    user_id     uuid        NOT NULL,
    device_id   text        NOT NULL,
    key_json    jsonb       NOT NULL,
    inserted_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (user_id, device_id),
    FOREIGN KEY (user_id, device_id)
        REFERENCES matrix_devices (user_id, device_id) ON DELETE CASCADE
);

-- The pool of one-time keys other devices claim one at a time; a claimed key
-- is deleted, so the rows are exactly the unclaimed keys. `key_id` is the part
-- of `algorithm:key_id` after the first colon.
CREATE TABLE matrix_one_time_keys (
    user_id   uuid  NOT NULL,
    device_id text  NOT NULL,
    algorithm text  NOT NULL,
    key_id    text  NOT NULL,
    key_json  jsonb NOT NULL,
    PRIMARY KEY (user_id, device_id, algorithm, key_id),
    FOREIGN KEY (user_id, device_id)
        REFERENCES matrix_devices (user_id, device_id) ON DELETE CASCADE
);

-- The key handed out when the one-time pool of an algorithm is empty: at most
-- one per device and algorithm. `used` is set once it has been claimed.
CREATE TABLE matrix_fallback_keys (
    user_id   uuid    NOT NULL,
    device_id text    NOT NULL,
    algorithm text    NOT NULL,
    key_id    text    NOT NULL,
    key_json  jsonb   NOT NULL,
    used      boolean NOT NULL DEFAULT false,
    PRIMARY KEY (user_id, device_id, algorithm),
    FOREIGN KEY (user_id, device_id)
        REFERENCES matrix_devices (user_id, device_id) ON DELETE CASCADE
);

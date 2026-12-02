-- The application service a Matrix account was created for (WBE-1109): the
-- `id` of its registration file, NULL for every other account. Such an account
-- is an internal `Application` user with a Matrix identity only.
ALTER TABLE matrix_accounts ADD COLUMN appservice_id text;

-- An application service may send to-device messages without a device, so its
-- transaction ids cannot live in `matrix_to_device_txns`, whose rows belong to
-- a device.
CREATE TABLE matrix_deviceless_to_device_txns (
    user_id uuid NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    txn_id text NOT NULL,
    inserted_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (user_id, txn_id)
);

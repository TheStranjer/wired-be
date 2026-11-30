-- To-device messages (WBE-967).
--
-- A to-device message is sent straight to one device, outside any room; end-to-end
-- encryption moves room keys, key requests and verification through them.
-- `/sync` delivers a device's inbox in `to_device.events` and the rows are
-- deleted once the device syncs past them. Shape follows Synapse's
-- `device_inbox` and `device_federation_inbox` tables.

-- One row per message per recipient device.
CREATE TABLE matrix_device_inbox (
    -- The position in the to-device stream (`StreamToken.to_device`).
    stream_id bigserial PRIMARY KEY,
    user_id uuid NOT NULL,
    device_id text NOT NULL,
    -- The event as `/sync` delivers it: `{sender, type, content}`.
    message_json jsonb NOT NULL,
    inserted_at timestamptz NOT NULL DEFAULT now(),
    -- A deleted device takes its inbox with it.
    FOREIGN KEY (user_id, device_id) REFERENCES matrix_devices (user_id, device_id)
        ON DELETE CASCADE
);

CREATE INDEX matrix_device_inbox_device_idx
    ON matrix_device_inbox (user_id, device_id, stream_id);

-- The transaction ids a device has already sent, so a retried
-- `PUT /sendToDevice/{eventType}/{txnId}` delivers nothing twice.
CREATE TABLE matrix_to_device_txns (
    user_id uuid NOT NULL,
    device_id text NOT NULL,
    txn_id text NOT NULL,
    inserted_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (user_id, device_id, txn_id),
    FOREIGN KEY (user_id, device_id) REFERENCES matrix_devices (user_id, device_id)
        ON DELETE CASCADE
);

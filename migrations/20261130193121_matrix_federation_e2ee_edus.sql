-- End-to-end encryption EDUs over federation (WBE-1041).
--
-- A device-list change of a local user is sent to the servers that share a
-- room with them as an `m.device_list_update`, which names the device that
-- changed. So a stream row now says which device (`device_id`, NULL for a
-- change that is not one device's, such as a cross-signing signature), and
-- whether the device was deleted. `federated` is set once the row has been
-- turned into EDUs, so each change is sent once; rows that exist now were
-- never meant to be sent and start as federated.
ALTER TABLE matrix_device_list_stream
    ADD COLUMN device_id text,
    ADD COLUMN deleted   boolean NOT NULL DEFAULT false,
    ADD COLUMN federated boolean NOT NULL DEFAULT true;

ALTER TABLE matrix_device_list_stream
    ALTER COLUMN federated SET DEFAULT false;

-- The `m.direct_to_device` EDUs received, so a repeat of one (same origin,
-- same `message_id`) is delivered once. Rows are swept after 24 hours.
CREATE TABLE matrix_federation_to_device_seen (
    origin      text        NOT NULL,
    message_id  text        NOT NULL,
    inserted_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (origin, message_id)
);

CREATE INDEX matrix_federation_to_device_seen_age
    ON matrix_federation_to_device_seen (inserted_at);

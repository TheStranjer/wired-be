-- Encryption extensions of application service transactions (WBE-1112).
--
-- The outbox also queues to-device messages (`to_device`, the event as the
-- transaction carries it) and device-list changes (`device_list`,
-- `{user_id, left}`). A to-device row names the inbox message it copies, which
-- is deleted once the service accepts the transaction.
ALTER TABLE matrix_appservice_outbox
    DROP CONSTRAINT matrix_appservice_outbox_kind_check;
ALTER TABLE matrix_appservice_outbox
    ADD CONSTRAINT matrix_appservice_outbox_kind_check
        CHECK (kind IN ('event', 'ephemeral', 'to_device', 'device_list'));

ALTER TABLE matrix_appservice_outbox
    ADD COLUMN inbox_stream_id bigint;

-- An inbox message is queued for a service once.
CREATE UNIQUE INDEX matrix_appservice_outbox_inbox_message
    ON matrix_appservice_outbox (appservice_id, inbox_stream_id)
    WHERE inbox_stream_id IS NOT NULL;

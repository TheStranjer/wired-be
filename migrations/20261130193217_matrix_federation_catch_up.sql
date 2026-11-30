-- Catch-up mode for outbound federation (WBE-1046).
--
-- A destination that has been down for over an hour, or holds over 500 queued
-- PDUs, stops queueing: its PDU rows are dropped and `mode` becomes
-- 'catch_up'. When it next answers, only the room's latest local forward
-- extremities newer than `last_successful_stream_ordering` are sent, and the
-- mode returns to 'normal'. A catch-up row outlives the destination's
-- failures (a success resets its retry fields instead of deleting it).
ALTER TABLE matrix_destinations
    ADD COLUMN mode text NOT NULL DEFAULT 'normal'
        CHECK (mode IN ('normal', 'catch_up'));

-- The stream ordering of the last event of each room that a destination
-- accepted. A room whose events never arrived is recorded with 0.
-- Shape follows Synapse's `destination_rooms`.
CREATE TABLE matrix_destination_rooms (
    destination                      text   NOT NULL,
    room_id                          text   NOT NULL,
    last_successful_stream_ordering  bigint NOT NULL,
    PRIMARY KEY (destination, room_id)
);

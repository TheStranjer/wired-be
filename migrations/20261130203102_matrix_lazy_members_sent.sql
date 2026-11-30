-- Lazily loaded members a device has already received (WBE-1007).
--
-- A client that asks `/sync` for lazy loading of members gets the `m.room.member`
-- event of a room's timeline senders, and, unless it sets
-- `include_redundant_members`, not again once it has it. One row says that
-- this device was sent the member event of `member_id` in this room. The
-- table is UNLOGGED: losing it in a crash only means members are sent again.
-- An initial or `full_state` sync clears the device's rows, and a room sent
-- whole clears that room's, so stale rows (a deleted device, a room the user
-- left) are dropped by the next initial sync of the device that reuses them.
-- No foreign keys; the IDs are the Matrix text IDs.

CREATE UNLOGGED TABLE matrix_lazy_members_sent (
    user_id   text NOT NULL,
    device_id text NOT NULL,
    room_id   text NOT NULL,
    member_id text NOT NULL,
    PRIMARY KEY (user_id, device_id, room_id, member_id)
);

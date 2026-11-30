-- `matrix_room_aliases`: the local room aliases `#localpart:server` (WBE-997).
--
-- An alias maps to one room. Only aliases on this server's name are stored;
-- a remote alias is resolved by asking its server. The room's published
-- aliases are its `m.room.canonical_alias` event, not this table.
--
-- No foreign key on `room_id`, as with the other Matrix tables.
CREATE TABLE matrix_room_aliases (
    -- The full alias, `#localpart:server_name`.
    alias text PRIMARY KEY,
    -- The room the alias points at.
    room_id text NOT NULL,
    -- The user ID of whoever created the alias.
    creator text NOT NULL,
    -- When the alias was created.
    inserted_at timestamptz NOT NULL DEFAULT now()
);

CREATE INDEX matrix_room_aliases_room ON matrix_room_aliases (room_id);

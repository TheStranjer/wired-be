-- Application service room directories (WBE-1111).
--
-- The rooms an application service published under one of its networks with
-- `PUT /directory/list/appservice/{networkId}/{roomId}`, as Synapse's
-- `appservice_room_list`. `/publicRooms` lists them for a
-- `third_party_instance_id` of `appservice_id|network_id`, or with
-- `include_all_networks`. The main directory stays `matrix_rooms.is_public`.

CREATE TABLE matrix_appservice_room_list (
    appservice_id text NOT NULL,
    network_id    text NOT NULL,
    room_id       text NOT NULL,
    PRIMARY KEY (appservice_id, network_id, room_id)
);

CREATE INDEX matrix_appservice_room_list_room_id
    ON matrix_appservice_room_list (room_id);

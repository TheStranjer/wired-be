-- `matrix_filters`: the filters Matrix clients upload (WBE-961).
--
-- A client uploads a filter once (`POST /user/{userId}/filter`) and passes the
-- returned id to `/sync` and `/messages`. The id is the client-visible
-- `filter_id`, a number the server hands out; it is unique across accounts,
-- but a filter is only readable by its owner. `filter` is the JSON the client
-- uploaded, kept as sent so `GET` answers it back unchanged.
CREATE TABLE matrix_filters (
    user_id uuid NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    filter_id bigserial NOT NULL,
    filter jsonb NOT NULL,
    PRIMARY KEY (user_id, filter_id)
);

-- `matrix_event_relations`: which event relates to which (WBE-994).
--
-- A child event names its parent in `content["m.relates_to"]` with a `rel_type`
-- (`m.thread`, `m.replace`, `m.annotation`, `m.reference`, ...) and an
-- `event_id`. The persist pipeline writes one row per accepted event with a
-- valid relation, so `GET /rooms/{roomId}/relations/{eventId}` can list the
-- children of an event. Shape follows Synapse's `event_relations` table.
--
-- No foreign keys: the parent may not be stored yet (backfill gaps).
CREATE TABLE matrix_event_relations (
    -- The child event, the one carrying `m.relates_to`.
    event_id text PRIMARY KEY,
    -- The parent event the child points at.
    relates_to_id text NOT NULL,
    -- The relation type.
    rel_type text NOT NULL,
    -- The `key` of the relation (the emoji of a reaction); NULL without one.
    aggregation_key text,
    -- The room both events are in.
    room_id text NOT NULL
);

CREATE INDEX matrix_event_relations_parent
    ON matrix_event_relations (relates_to_id, rel_type);

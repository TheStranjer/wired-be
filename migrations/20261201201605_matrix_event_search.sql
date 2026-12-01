-- Full-text search of Matrix messages, room names and topics (WBE-1088).
--
-- `matrix_event_search` holds one row per searchable text of an event: the
-- `content.body` of an `m.room.message`, the `content.name` of an
-- `m.room.name` and the `content.topic` of an `m.room.topic`. Shape follows
-- Synapse's `event_search` table. Encrypted events are never indexed: their
-- type is `m.room.encrypted`, which `matrix_event_search_entries` does not
-- name.
--
-- The rows are kept by triggers on `matrix_events`, so every path that
-- stores an event is covered without the persist pipeline knowing about the
-- index: an insert adds the event's rows, and a change of the flags that
-- make an event visible (an outlier promoted, a rejection, a soft fail or
-- a redaction) rebuilds them. An event that is an outlier, rejected,
-- soft-failed or redacted has no rows. No foreign keys, as elsewhere.

CREATE TABLE matrix_event_search (
    event_id        text   NOT NULL,
    room_id         text   NOT NULL,
    -- `content.body`, `content.name` or `content.topic`.
    key             text   NOT NULL,
    vector          tsvector NOT NULL,
    -- The event's `stream_ordering`, the order `recent` results come in.
    stream_ordering bigint NOT NULL,
    PRIMARY KEY (event_id, key)
);

CREATE INDEX matrix_event_search_vector
    ON matrix_event_search USING GIN (vector);
CREATE INDEX matrix_event_search_room_stream
    ON matrix_event_search (room_id, stream_ordering);

-- The searchable texts of an event, as `(key, tsvector)` rows.
--
-- Nothing for an event clients may not see, or whose text is missing, not a
-- string or empty. A text is cut at 65,536 characters, far below the size a
-- `tsvector` cannot hold.
CREATE FUNCTION matrix_event_search_entries(ev matrix_events)
RETURNS TABLE (key text, vector tsvector)
LANGUAGE sql STABLE AS $$
    SELECT field.key, to_tsvector('english', left(field.value, 65536))
      FROM (VALUES
               ('m.room.message', 'content.body',
                ev.json #>> '{content,body}', jsonb_typeof(ev.json #> '{content,body}')),
               ('m.room.name', 'content.name',
                ev.json #>> '{content,name}', jsonb_typeof(ev.json #> '{content,name}')),
               ('m.room.topic', 'content.topic',
                ev.json #>> '{content,topic}', jsonb_typeof(ev.json #> '{content,topic}'))
           ) AS field(kind, key, value, value_type)
     WHERE ev."type" = field.kind
       AND field.value_type = 'string'
       AND field.value <> ''
       AND NOT ev.outlier
       AND ev.rejected_reason IS NULL
       AND NOT ev.soft_failed
       AND ev.redacted_by IS NULL
$$;

-- Rebuilds the search rows of the event the trigger fired for.
CREATE FUNCTION matrix_event_search_sync() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    -- Also on insert: an event stored again after its row was deleted must
    -- not meet rows an earlier copy left behind.
    DELETE FROM matrix_event_search WHERE event_id = NEW.event_id;
    INSERT INTO matrix_event_search (event_id, room_id, key, vector, stream_ordering)
         SELECT NEW.event_id, NEW.room_id, entry.key, entry.vector, NEW.stream_ordering
           FROM matrix_event_search_entries(NEW) AS entry;
    RETURN NULL;
END
$$;

-- Drops the search rows of an event that is deleted.
CREATE FUNCTION matrix_event_search_drop() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    DELETE FROM matrix_event_search WHERE event_id = OLD.event_id;
    RETURN NULL;
END
$$;

CREATE TRIGGER matrix_events_search_delete
    AFTER DELETE ON matrix_events
    FOR EACH ROW EXECUTE FUNCTION matrix_event_search_drop();

CREATE TRIGGER matrix_events_search_insert
    AFTER INSERT ON matrix_events
    FOR EACH ROW EXECUTE FUNCTION matrix_event_search_sync();

CREATE TRIGGER matrix_events_search_update
    AFTER UPDATE OF outlier, rejected_reason, soft_failed, redacted_by ON matrix_events
    FOR EACH ROW EXECUTE FUNCTION matrix_event_search_sync();

-- Index the events stored before this migration.
INSERT INTO matrix_event_search (event_id, room_id, key, vector, stream_ordering)
     SELECT ev.event_id, ev.room_id, entry.key, entry.vector, ev.stream_ordering
       FROM matrix_events AS ev
      CROSS JOIN LATERAL matrix_event_search_entries(ev) AS entry;

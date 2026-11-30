-- The stream positions of backfilled Matrix events (WBE-990).
--
-- Events fetched from the past of a room (backfill) must sort before every
-- event persisted live, so they take negative `stream_ordering` values: the
-- first backfilled event gets -1 and each next one is one lower. The live
-- values keep coming from the `matrix_events.stream_ordering` serial. Shape
-- follows Synapse's `events_backfill_stream_seq`.

CREATE SEQUENCE matrix_backfill_stream_seq
    INCREMENT BY -1
    MAXVALUE -1
    START WITH -1;

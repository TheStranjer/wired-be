-- Health of the servers we send federation requests to (WBE-988).
--
-- A row exists while a destination is failing; a success deletes it. All
-- times are milliseconds since the Unix epoch. `failure_ts` is when the
-- current run of failures began, `retry_last_ts` when the latest failure was
-- recorded, and `retry_interval_ms` how long after it the destination is left
-- alone (it grows from 10 minutes to 24 hours while failures continue).
CREATE TABLE matrix_destinations (
    destination       text   PRIMARY KEY,
    failure_ts        bigint NOT NULL,
    retry_last_ts     bigint NOT NULL,
    retry_interval_ms bigint NOT NULL
);

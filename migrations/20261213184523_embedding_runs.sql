-- The last run of each embedding job, for the admin status page.
CREATE TABLE embedding_runs (
    kind text PRIMARY KEY CHECK (kind IN ('text', 'image')),
    ran_at timestamptz NOT NULL,
    embedded integer NOT NULL,
    millis bigint NOT NULL,
    -- Peak resident memory of the process so far (VmHWM), in KiB.
    peak_rss_kb bigint,
    error text
);

-- Search-lookup backoff per remote host. A host that does not answer (connect
-- error, DNS or TLS failure, timeout, 5xx) has its failures counted and is
-- not looked up again until `lookup_retry_at`; one background probe at a time
-- (`lookup_probing_since`) is the user's retry. Any sign of life zeroes all
-- three columns.
ALTER TABLE instances
    ADD COLUMN lookup_failures INTEGER NOT NULL DEFAULT 0,
    ADD COLUMN lookup_retry_at TIMESTAMPTZ NULL,
    ADD COLUMN lookup_probing_since TIMESTAMPTZ NULL;

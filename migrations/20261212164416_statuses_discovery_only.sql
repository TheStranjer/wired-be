-- A remote post stored only because a Connected background fetch pulled
-- it (trend puller), with no local involvement. Cleared for good the
-- moment anything local touches the post; never set again. Only rows
-- with discovery_only = true may be pruned by the discovery prune.
ALTER TABLE statuses
    ADD COLUMN discovery_only boolean NOT NULL DEFAULT false,
    ADD COLUMN discovered_at timestamptz;
CREATE INDEX statuses_discovery_only_idx ON statuses (discovered_at) WHERE discovery_only;

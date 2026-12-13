-- Per post features, exploration flag and score, parallel to `status_ids`.
-- NULL for snapshots written before this column.
ALTER TABLE connected_snapshots ADD COLUMN details jsonb;

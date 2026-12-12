-- When the engagement refresh may re-read this remote post next.
ALTER TABLE post_rank_base ADD COLUMN next_refresh_at timestamptz;
CREATE INDEX post_rank_base_next_refresh_idx ON post_rank_base (next_refresh_at) WHERE NOT local;

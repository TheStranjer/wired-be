-- Store the follower, following and post counts a remote account's own server
-- reports (WBE-1064).
--
-- These are separate from `followers_count`, `following_count` and
-- `statuses_count`, which keep meaning "what this instance has seen": the
-- anti-link-spam MRF reads them as a trust signal and `follows` keeps the first
-- two in step. NULL means unknown, or hidden by the origin. The counts come from
-- the `totalItems` of the actor's followers, following and outbox collections;
-- `remote_counts_fetched_at` is when they were last read.
ALTER TABLE users
    ADD COLUMN remote_followers_count integer,
    ADD COLUMN remote_following_count integer,
    ADD COLUMN remote_statuses_count integer,
    ADD COLUMN remote_counts_fetched_at timestamptz;

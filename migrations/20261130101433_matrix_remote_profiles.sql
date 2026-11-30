-- Profiles of users of other homeservers, fetched over federation (WBE-1036).
--
-- `user_id` is the full Matrix user ID (remote users have no `users` row, as
-- in `matrix_memberships`). A row is a cache of the answer to
-- `GET /_matrix/federation/v1/query/profile`: `displayname` and `avatar_url`
-- are NULL when the remote user has none, and `fetched_at` says when the
-- answer arrived, so the cache can be aged out after ten minutes.
CREATE TABLE matrix_remote_profiles (
    user_id     text        PRIMARY KEY,
    displayname text,
    avatar_url  text,
    fetched_at  timestamptz NOT NULL
);

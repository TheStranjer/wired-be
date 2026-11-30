-- `matrix_profiles.avatar_synced_url`: the WiredBE avatar the Matrix avatar is in step with (WBE-987).
--
-- It is the `users.avatar_url` value the `avatar_mxc` was copied from, or was
-- adopted into. A profile change whose avatar still equals it has nothing to
-- sync, which is what stops an update from one side echoing back from the other.
ALTER TABLE matrix_profiles ADD COLUMN avatar_synced_url text;

-- Matrix account suspension (WBE-1011).
--
-- A WiredBE suspension is mirrored on the Matrix side as a timestamp, so the
-- Matrix API can answer a suspended sender with `M_USER_SUSPENDED`. NULL while
-- the account is not suspended.

ALTER TABLE matrix_accounts
    ADD COLUMN suspended_at timestamptz;

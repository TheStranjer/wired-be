-- `matrix_accounts`: Matrix's own data about a local account, one row per
-- account that has claimed a Matrix ID (WBE-935).
--
-- The row's `localpart` is the part of the account's `@localpart:server_name`
-- before the colon; the server name comes from `MATRIX_SERVER_NAME`, so it is
-- not stored. Modelled on `activitypub_actors`: protocol data stays out of
-- `users`.
CREATE TABLE matrix_accounts (
    user_id uuid PRIMARY KEY REFERENCES users (id) ON DELETE CASCADE,
    -- The lowercase localpart of the Matrix user ID; unique across accounts.
    localpart text NOT NULL UNIQUE,
    -- Whether the account's Matrix identity is claimed (`active`) or
    -- awaiting setup (`pending`).
    status text NOT NULL DEFAULT 'active' CHECK (status IN ('pending', 'active')),
    -- When the Matrix account was deactivated; NULL while it is not.
    deactivated_at timestamptz,
    -- Whether the account's data was erased on deactivation.
    erased boolean NOT NULL DEFAULT false,
    inserted_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now()
);

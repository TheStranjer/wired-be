-- `matrix_profiles`: the Matrix-side profile of a local account (WBE-962).
--
-- The display name is the account's own (`users.name`); the avatar is a Matrix
-- `mxc://` URI, kept here because WiredBE's avatars are https URLs.
CREATE TABLE matrix_profiles (
    user_id uuid PRIMARY KEY REFERENCES users (id) ON DELETE CASCADE,
    avatar_mxc text
);

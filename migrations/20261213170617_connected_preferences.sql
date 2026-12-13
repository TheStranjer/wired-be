-- Each user's Connected choices: how far they opt in, and which
-- languages Connected may show them.
CREATE TABLE connected_preferences (
    user_id uuid PRIMARY KEY REFERENCES users (id) ON DELETE CASCADE,
    -- NULL until the user chooses.
    consent text CHECK (consent IN ('off', 'connected', 'learning', 'device')),
    language_filter boolean NOT NULL DEFAULT true,
    -- Empty means "the user's posting language".
    languages text[] NOT NULL DEFAULT '{}',
    updated_at timestamptz NOT NULL DEFAULT now()
);

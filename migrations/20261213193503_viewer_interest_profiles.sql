-- Each local reader's taste per embedding kind: the weighted mean of
-- the vectors of posts they engaged with, scaled to unit length.
CREATE TABLE viewer_interest_profiles (
    user_id uuid NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    kind text NOT NULL CHECK (kind IN ('text', 'image')),
    model text NOT NULL,
    vector real[] NOT NULL,
    -- How many engaged posts went into the vector.
    samples integer NOT NULL,
    updated_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (user_id, kind)
);

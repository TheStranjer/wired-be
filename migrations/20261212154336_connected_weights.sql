-- A local user's Connected feed weights; no row means the defaults.
CREATE TABLE connected_weights (
    user_id uuid PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
    affinity double precision NOT NULL DEFAULT 1.0,
    social_proof double precision NOT NULL DEFAULT 1.0,
    velocity double precision NOT NULL DEFAULT 1.0,
    tag_affinity double precision NOT NULL DEFAULT 1.0,
    replies double precision NOT NULL DEFAULT 1.0,
    exploration double precision NOT NULL DEFAULT 0.2,
    out_of_network double precision NOT NULL DEFAULT 0.7,
    updated_at timestamptz NOT NULL DEFAULT now()
);

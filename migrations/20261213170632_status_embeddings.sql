-- One vector per post and kind, made by the model named in `model`
-- (a fingerprint of its files). Vectors from different models are
-- never compared: the embedding job replaces rows from older models.
CREATE TABLE status_embeddings (
    status_id uuid NOT NULL REFERENCES statuses (id) ON DELETE CASCADE,
    kind text NOT NULL CHECK (kind IN ('text', 'image')),
    model text NOT NULL,
    vector real[] NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (status_id, kind)
);

CREATE INDEX status_embeddings_kind_model ON status_embeddings (kind, model);

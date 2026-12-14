-- Every nightly training attempt of the learned Connected ranking.
CREATE TABLE connected_models (
    id uuid PRIMARY KEY,
    trained_at timestamptz NOT NULL DEFAULT now(),
    schema_version smallint NOT NULL,
    examples integer NOT NULL,
    positives integer NOT NULL,
    -- NULL when there was too little data to evaluate.
    auc_model double precision,
    auc_baseline double precision,
    -- The trained heads (learning::Heads as JSON); NULL when not trained.
    heads jsonb,
    activated boolean NOT NULL DEFAULT false
);

CREATE INDEX connected_models_trained_at ON connected_models (trained_at DESC);

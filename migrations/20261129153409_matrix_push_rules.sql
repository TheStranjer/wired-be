-- Matrix push rules (WBE-1004).
--
-- `matrix_push_rules` holds the rules a user defined; `matrix_push_rule_overrides`
-- holds a user's changes to the server-default rules (enable, disable, new
-- actions). The defaults themselves are code, not rows. Shape follows Synapse's
-- `push_rules` and `push_rules_enable` tables.
--
-- Both tables stamp every write with a `stream_id` from one shared sequence, the
-- push-rules position of a sync token: a user's rules changed after a client's
-- position when any of their rows carries a larger `stream_id`. A write that
-- changes a row must take a fresh `nextval` for it.
CREATE SEQUENCE matrix_push_rules_stream_id_seq;

CREATE TABLE matrix_push_rules (
    user_id uuid NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    -- `override`, `content`, `room`, `sender` or `underride`.
    kind text NOT NULL CHECK (kind IN ('override', 'content', 'room', 'sender', 'underride')),
    rule_id text NOT NULL,
    -- Synapse's priority class of the kind: underride 1, sender 2, room 3,
    -- content 4, override 5.
    priority_class smallint NOT NULL,
    -- Position within the kind; the lowest comes first (highest priority).
    ordering integer NOT NULL,
    -- The rule's conditions (override and underride kinds).
    conditions jsonb NOT NULL DEFAULT '[]'::jsonb,
    actions jsonb NOT NULL DEFAULT '[]'::jsonb,
    -- The glob pattern of a `content` rule.
    pattern text,
    enabled boolean NOT NULL DEFAULT true,
    stream_id bigint NOT NULL DEFAULT nextval('matrix_push_rules_stream_id_seq'),
    PRIMARY KEY (user_id, kind, rule_id)
);

CREATE INDEX matrix_push_rules_stream_idx ON matrix_push_rules (user_id, stream_id);

CREATE TABLE matrix_push_rule_overrides (
    user_id uuid NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    -- The server-default rule's id, e.g. `.m.rule.master`.
    rule_id text NOT NULL,
    -- NULL leaves the default's `enabled` alone.
    enabled boolean,
    -- NULL leaves the default's actions alone.
    actions jsonb,
    stream_id bigint NOT NULL DEFAULT nextval('matrix_push_rules_stream_id_seq'),
    PRIMARY KEY (user_id, rule_id)
);

CREATE INDEX matrix_push_rule_overrides_stream_idx
    ON matrix_push_rule_overrides (user_id, stream_id);

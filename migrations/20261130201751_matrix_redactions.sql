-- `matrix_pending_redactions`: redactions whose target is not stored yet (WBE-1000).
--
-- The persist pipeline records an accepted `m.room.redaction` that names an
-- unknown event here, and applies it (sets `matrix_events.redacted_by`) when
-- the target arrives. No foreign keys: the target is by definition not stored.
CREATE TABLE matrix_pending_redactions (
    -- The event the redaction names.
    target_id text PRIMARY KEY,
    -- The redaction event.
    redaction_id text NOT NULL
);

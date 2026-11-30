-- Outbound presence throttle (WBE-1040).
--
-- One row per (local user, destination server) that has been sent an
-- `m.presence` EDU. `last_sent_at` is when it was queued last; a change that
-- comes sooner than 30 seconds after only sets `pending`, and a later flush
-- queues the user's then-current state.

CREATE TABLE matrix_presence_outbound (
    user_id      text NOT NULL,
    destination  text NOT NULL,
    last_sent_at timestamptz NOT NULL,
    pending      boolean NOT NULL DEFAULT false,
    PRIMARY KEY (user_id, destination)
);

CREATE INDEX matrix_presence_outbound_pending
    ON matrix_presence_outbound (last_sent_at) WHERE pending;

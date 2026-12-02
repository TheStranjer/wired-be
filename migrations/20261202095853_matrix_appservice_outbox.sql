-- Outbound application service queue (WBE-1110).
--
-- One row per room event or ephemeral item waiting to be pushed to an
-- application service. An event row's `payload` is the JSON string of its event
-- ID (rendered when its transaction is built), or, for an invite held as an
-- outlier, the client-format event itself; an ephemeral row's `payload` is the
-- item as sent. `txn_id` is NULL until the row is put in a transaction, which
-- then keeps exactly those rows until the service accepts it.
CREATE TABLE matrix_appservice_outbox (
    id            bigserial   PRIMARY KEY,
    appservice_id text        NOT NULL,
    kind          text        NOT NULL CHECK (kind IN ('event', 'ephemeral')),
    payload       jsonb       NOT NULL,
    txn_id        bigint,
    inserted_at   timestamptz NOT NULL DEFAULT now()
);

CREATE INDEX matrix_appservice_outbox_service_id
    ON matrix_appservice_outbox (appservice_id, id);

-- Per service: the last transaction ID handed out and the failures in a row,
-- which set the retry back-off.
CREATE TABLE matrix_appservice_streams (
    appservice_id text    PRIMARY KEY,
    last_txn_id   bigint  NOT NULL DEFAULT 0,
    failures      integer NOT NULL DEFAULT 0
);

-- Invites pushed while held as outliers, so that the same event is not pushed
-- again if it later arrives through a transaction and is promoted.
CREATE TABLE matrix_appservice_invite_pushes (
    appservice_id text NOT NULL,
    event_id      text NOT NULL,
    PRIMARY KEY (event_id, appservice_id)
);

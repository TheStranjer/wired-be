-- When the outbox backfill of a remote actor was last claimed (WBE-919).
--
-- NULL means never. Viewing the account's posting history claims the
-- backfill with one `UPDATE ... RETURNING outbox` that stamps this column, so
-- of any number of concurrent views one queues the `federator.outbox_backfill`
-- job, and none does again until the cooldown has passed.
ALTER TABLE activitypub_actors
    ADD COLUMN outbox_fetched_at timestamptz;

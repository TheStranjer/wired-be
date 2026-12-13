-- The peer crawl's on/off switch moved to the `:wired` `:connected` mode
-- (`off`, `passive`, `crawl`); stored `enabled` values no longer mean anything.
UPDATE config_entries
   SET value = value - 'enabled', updated_at = now()
 WHERE group_name = ':wired' AND key = ':peer_crawl';

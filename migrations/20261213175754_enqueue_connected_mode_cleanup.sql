-- Upgrading moves every instance from crawling by default to the new
-- `passive` default; clean up what the crawl pulled, once. An instance
-- whose admin already chose crawl again keeps everything (the job only
-- deletes when the mode it lowers to does not crawl, and it reads the
-- args, not the live mode).
INSERT INTO jobs (id, queue, kind, args, max_attempts, unique_key)
SELECT gen_random_uuid(), 'connected', 'connected.mode_cleanup',
       '{"from":"crawl","to":"passive"}'::jsonb, 3,
       'connected.mode_cleanup:crawl:passive'
 WHERE NOT EXISTS (
       SELECT 1 FROM config_entries
        WHERE group_name = ':wired' AND key = ':connected'
          AND value->>'mode' = 'crawl');

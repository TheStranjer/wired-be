-- Some scrobblers (Web Scrobbler, through Pleroma's undocumented API) send
-- `length` in seconds, but the column is milliseconds. Lengths under 10000
-- are read as seconds (no listen is under ten seconds long) and zero or
-- negative lengths mean "unknown". Applies to local and remote rows alike.
UPDATE scrobbles SET length = NULL WHERE length <= 0;
UPDATE scrobbles SET length = length * 1000 WHERE length < 10000;

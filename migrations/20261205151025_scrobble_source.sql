-- The name of the app a listen was played in ("Spotify", "NewPipe"), when
-- the listener's client chose to send it; NULL otherwise. Clients send it
-- only to servers advertising the NodeInfo feature `wired:scrobble_source`.
ALTER TABLE scrobbles ADD COLUMN source text;

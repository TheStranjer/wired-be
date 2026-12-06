-- A quote post's fallback link ("RE: <url>") is the quoted post itself, not
-- a page the author shared, so it never gets a link card. Drop the cards
-- already made from one: a status that quotes another whose card URL is
-- the quoted status's `uri` or `url`.
DELETE FROM status_cards c
USING statuses s, statuses q
WHERE c.status_id = s.id AND s.quote_of_id = q.id
  AND (c.url = q.uri OR c.url = q.url);

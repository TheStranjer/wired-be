-- Instances the Connected crawl knows of: the crawl frontier.
CREATE TABLE crawl_peers (
    host text PRIMARY KEY,
    discovered_at timestamptz NOT NULL DEFAULT now(),
    software text,
    active_month integer,
    local_posts bigint,
    has_trends boolean NOT NULL DEFAULT false,
    nodeinfo_at timestamptz,
    local_engagement integer NOT NULL DEFAULT 0,
    in_degree integer NOT NULL DEFAULT 0,
    polls integer NOT NULL DEFAULT 0,
    priority double precision NOT NULL DEFAULT 0,
    last_polled_at timestamptz,
    next_poll_at timestamptz,
    trends_polled_at timestamptz,
    last_request_at timestamptz,
    failures integer NOT NULL DEFAULT 0,
    retry_at timestamptz
);
CREATE INDEX crawl_peers_next_poll_at_idx ON crawl_peers (next_poll_at);
CREATE INDEX crawl_peers_priority_idx ON crawl_peers (priority DESC);

-- The peer graph: source lists target in its /api/v1/instance/peers.
-- Only targets that are in crawl_peers are stored.
CREATE TABLE crawl_peer_edges (
    source_host text NOT NULL REFERENCES crawl_peers(host) ON DELETE CASCADE,
    target_host text NOT NULL REFERENCES crawl_peers(host) ON DELETE CASCADE,
    PRIMARY KEY (source_host, target_host)
);
CREATE INDEX crawl_peer_edges_target_idx ON crawl_peer_edges (target_host);

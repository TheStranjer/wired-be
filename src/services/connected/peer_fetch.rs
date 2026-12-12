//! What the Connected crawl asks of a peer, and who it may ask at all.
//!
//! Every request goes through [`background_get_json`], so it holds a
//! background permit. [`host_bar`] is the gate every Connected job that
//! contacts a host asks first.

use chrono::TimeDelta;
use serde::Deserialize;
use url::Url;

use super::fetch::{BackgroundFetchError, background_get_json};
use crate::{
    error::AppResult,
    federation::mrf,
    models::{instance, instance_policy_domain},
    state::AppState,
    util::url::host_with_port,
};

/// Software names whose servers answer `/api/v1/trends/statuses`.
pub const TRENDS_SOFTWARE: [&str; 3] = ["mastodon", "hometown", "wired"];
/// The `NodeInfo` schema relations accepted, preferred first.
pub const NODEINFO_RELS: [&str; 2] = [
    "http://nodeinfo.diaspora.software/ns/schema/2.1",
    "http://nodeinfo.diaspora.software/ns/schema/2.0",
];

/// What a host's `NodeInfo` says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeInfoFacts {
    /// `software.name`, lowercased.
    pub software: String,
    /// `usage.users.activeMonth`, when stated and non-negative.
    pub active_month: Option<i32>,
    /// `usage.localPosts`, when stated and non-negative.
    pub local_posts: Option<i64>,
}

/// The `/.well-known/nodeinfo` discovery document.
#[derive(Debug, Deserialize)]
struct Discovery {
    /// The schema documents the host offers.
    links: Vec<Link>,
}

/// One link of the discovery document.
#[derive(Debug, Deserialize)]
struct Link {
    /// The schema the linked document follows.
    rel: String,
    /// Where the document is.
    href: String,
}

/// The parts of a `NodeInfo` document the crawl reads.
#[derive(Debug, Deserialize)]
struct Document {
    /// The server software.
    software: Software,
    /// Usage statistics, which a host may leave out.
    #[serde(default)]
    usage: Option<Usage>,
}

/// The `software` object of a `NodeInfo` document.
#[derive(Debug, Deserialize)]
struct Software {
    /// The software's name.
    name: String,
}

/// The `usage` object of a `NodeInfo` document.
#[derive(Debug, Deserialize)]
struct Usage {
    /// User counts.
    #[serde(default)]
    users: Option<Users>,
    /// Posts written on the host.
    #[serde(rename = "localPosts", default)]
    local_posts: Option<i64>,
}

/// The `usage.users` object of a `NodeInfo` document.
#[derive(Debug, Deserialize)]
struct Users {
    /// Users active in the last month.
    #[serde(rename = "activeMonth", default)]
    active_month: Option<i64>,
}

/// Why a host may not be contacted now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostBar {
    /// The admin rejects the domain (instance policy or the MRF simple policy).
    Rejected,
    /// The host has failed deliveries for longer than the configured grace.
    Unreachable,
}

/// Whether servers running `software` answer the trends API.
#[must_use]
pub fn has_trends(software: &str) -> bool {
    TRENDS_SOFTWARE.contains(&software)
}

/// The origin requests to `host` go to: `https://{host}`, or `base_override` in tests.
#[must_use]
pub fn origin_for(host: &str, base_override: Option<&str>) -> String {
    base_override.map_or_else(|| format!("https://{host}"), str::to_owned)
}

/// Reads the `NodeInfo` of the host at `origin`.
///
/// Reads `{origin}/.well-known/nodeinfo`, follows the preferred link (same
/// host only) and parses the document.
///
/// # Errors
///
/// Any [`background_get_json`] failure of either request, and
/// [`BackgroundFetchError::Http`] when there is no 2.x link or the link
/// leaves the host.
pub async fn fetch_nodeinfo(
    state: &AppState,
    origin: &str,
) -> Result<NodeInfoFacts, BackgroundFetchError> {
    let url = format!("{origin}/.well-known/nodeinfo");
    let discovery = background_get_json::<Discovery>(state, &url).await?;
    let link = NODEINFO_RELS
        .iter()
        .find_map(|rel| discovery.links.iter().find(|link| link.rel == *rel))
        .ok_or_else(|| BackgroundFetchError::Http("no nodeinfo 2.x link".to_owned()))?;
    if !on_same_host(&link.href, origin) {
        return Err(BackgroundFetchError::Http(
            "nodeinfo link leaves the host".to_owned(),
        ));
    }
    let document = background_get_json::<Document>(state, &link.href).await?;
    Ok(facts(document))
}

/// Whether `href` is a URL on the host and port of `origin`.
fn on_same_host(href: &str, origin: &str) -> bool {
    Url::parse(href)
        .ok()
        .zip(Url::parse(origin).ok())
        .is_some_and(|(link, home)| host_with_port(&link) == host_with_port(&home))
}

/// The facts `document` states, dropping negative or oversized counts.
fn facts(document: Document) -> NodeInfoFacts {
    let usage = document.usage;
    let active_month = usage
        .as_ref()
        .and_then(|usage| usage.users.as_ref())
        .and_then(|users| users.active_month)
        .filter(|count| *count >= 0)
        .and_then(|count| i32::try_from(count).ok());
    let local_posts = usage
        .and_then(|usage| usage.local_posts)
        .filter(|count| *count >= 0);
    NodeInfoFacts {
        software: document.software.name.to_lowercase(),
        active_month,
        local_posts,
    }
}

/// Reads `{origin}/api/v1/instance/peers`; 401, 403 and 404 answer an empty list.
///
/// The list is as served: normalising and capping it is
/// [`normalize_peer_list`](super::peer_hosts::normalize_peer_list)'s job.
///
/// # Errors
///
/// Any other [`background_get_json`] failure.
pub async fn fetch_peers(
    state: &AppState,
    origin: &str,
) -> Result<Vec<String>, BackgroundFetchError> {
    let url = format!("{origin}/api/v1/instance/peers");
    match background_get_json::<Vec<String>>(state, &url).await {
        Err(BackgroundFetchError::Status(401 | 403 | 404)) => Ok(Vec::new()),
        other => other,
    }
}

/// Whether `host` is off limits to Connected background work, and why.
///
/// # Errors
///
/// Any database failure of the policy or reachability lookups.
pub async fn host_bar(state: &AppState, host: &str) -> AppResult<Option<HostBar>> {
    if instance_policy_domain::is_rejected(&state.db, host).await? {
        return Ok(Some(HostBar::Rejected));
    }
    if mrf::refuse_rejected(state, &format!("https://{host}/"))
        .await
        .is_err()
    {
        return Ok(Some(HostBar::Rejected));
    }
    let grace = unreachable_grace(state);
    if instance::is_host_unreachable(&state.db, host, grace).await? {
        return Ok(Some(HostBar::Unreachable));
    }
    Ok(None)
}

/// How long a host stays marked before it counts as unreachable, from the configuration.
fn unreachable_grace(state: &AppState) -> TimeDelta {
    TimeDelta::try_seconds(i64::try_from(state.config.unreachable_grace_secs).unwrap_or(i64::MAX))
        .unwrap_or(TimeDelta::MAX)
}

#[cfg(test)]
mod tests;

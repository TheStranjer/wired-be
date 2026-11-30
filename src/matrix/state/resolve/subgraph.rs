//! The conflicted state subgraph of room version 12 (state resolution v2.1).
//!
//! Starting from an event of the conflicted state set and following
//! `auth_events` edges can lead to another event of that set. The union of all
//! such paths, endpoints included, is the *conflicted state subgraph*; the
//! v2.1 *full conflicted set* includes it, so the events that authorise the
//! conflicted ones take part in the iterative auth checks.

use std::collections::{HashMap, HashSet, VecDeque};

use ruma::OwnedEventId;
use sqlx::PgPool;

use super::ResolveError;
use crate::matrix::state::auth_chain::{self, AuthWalkError};

/// The auth links of the events in `$1`: one `(event, auth event)` row each.
const EDGES_SQL: &str =
    "SELECT event_id, auth_id FROM matrix_event_auth WHERE event_id = ANY($1::text[])";

/// Auth links: an event to the events that authorise it.
type AuthEdges = HashMap<OwnedEventId, Vec<OwnedEventId>>;

/// Every event reachable from `start` by at least one step along `edges`.
///
/// `start` itself is only in the answer when a path leads back to it.
fn reach(start: &HashSet<OwnedEventId>, edges: &AuthEdges) -> HashSet<OwnedEventId> {
    let mut reached: HashSet<OwnedEventId> = HashSet::new();
    let mut queue: VecDeque<&OwnedEventId> = start.iter().collect();
    while let Some(node) = queue.pop_front() {
        for next in edges.get(node).into_iter().flatten() {
            if reached.insert(next.clone()) {
                queue.push_back(next);
            }
        }
    }
    reached
}

/// The links of `edges` turned around: an event to the events it authorises.
fn reversed(edges: &AuthEdges) -> AuthEdges {
    let mut turned = AuthEdges::new();
    for (event, auth_events) in edges {
        for auth_event in auth_events {
            turned
                .entry(auth_event.clone())
                .or_default()
                .push(event.clone());
        }
    }
    turned
}

/// The conflicted state subgraph of `conflicted`, given the auth links `edges`.
///
/// An event is on a path from one conflicted event to another when a
/// conflicted event reaches it through `auth_events` and it reaches a
/// conflicted event the same way. The conflicted events are part of the
/// answer, so a single event is its own subgraph.
#[must_use]
fn subgraph_of(conflicted: &HashSet<OwnedEventId>, edges: &AuthEdges) -> HashSet<OwnedEventId> {
    let below = reach(conflicted, edges);
    let above = reach(conflicted, &reversed(edges));
    let mut subgraph: HashSet<OwnedEventId> = below.intersection(&above).cloned().collect();
    subgraph.extend(conflicted.iter().cloned());
    subgraph
}

/// The auth links of `events`, read from `matrix_event_auth`.
async fn load_edges(
    db: &PgPool,
    events: &HashSet<OwnedEventId>,
) -> Result<AuthEdges, ResolveError> {
    let ids: Vec<&str> = events.iter().map(|id| id.as_str()).collect();
    let rows = sqlx::query_as::<_, (String, String)>(EDGES_SQL)
        .bind(ids.as_slice())
        .fetch_all(db)
        .await
        .map_err(|source| ResolveError::Store(source.to_string()))?;
    let mut edges = AuthEdges::new();
    for (event, auth_event) in rows {
        let parsed_event = OwnedEventId::try_from(event.as_str())
            .map_err(|_invalid| AuthWalkError::InvalidEventId(event))?;
        let parsed_auth = OwnedEventId::try_from(auth_event.as_str())
            .map_err(|_invalid| AuthWalkError::InvalidEventId(auth_event))?;
        edges.entry(parsed_event).or_default().push(parsed_auth);
    }
    Ok(edges)
}

/// The conflicted state subgraph of `conflicted` in the room `room_id`.
///
/// Loads the auth chain of the conflicted events (size-guarded like every
/// chain) and the links inside it, then keeps the events on a path between two
/// conflicted events. Fewer than two conflicted events have no path between
/// them, so they are returned as they are without a query.
///
/// # Errors
///
/// An auth chain failure (too large, malformed ID) or a database failure.
pub(super) async fn conflicted_subgraph(
    db: &PgPool,
    room_id: &str,
    conflicted: &HashSet<OwnedEventId>,
) -> Result<HashSet<OwnedEventId>, ResolveError> {
    if conflicted.len() < 2 {
        return Ok(conflicted.clone());
    }
    let seeds: Vec<OwnedEventId> = conflicted.iter().cloned().collect();
    let mut nodes = auth_chain::auth_chain_ids(db, room_id, &seeds).await?;
    nodes.extend(seeds);
    let edges = load_edges(db, &nodes).await?;
    Ok(subgraph_of(conflicted, &edges))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The parsed event ID for `name`.
    fn eid(name: &str) -> OwnedEventId {
        OwnedEventId::try_from(format!("${name}:example.test").as_str()).expect("a valid event id")
    }

    /// Auth links from `(event, [auth events])` pairs.
    fn edges(links: &[(&str, &[&str])]) -> AuthEdges {
        links
            .iter()
            .map(|(event, auth)| (eid(event), auth.iter().map(|name| eid(name)).collect()))
            .collect()
    }

    /// A set of event IDs.
    fn set(names: &[&str]) -> HashSet<OwnedEventId> {
        names.iter().map(|name| eid(name)).collect()
    }

    #[test]
    fn events_between_two_conflicted_events_are_kept() {
        // a -> b -> c -> d (a is authorised by b, b by c, c by d); a and d conflict.
        let links = edges(&[("a", &["b"]), ("b", &["c"]), ("c", &["d"])]);
        assert_eq!(
            subgraph_of(&set(&["a", "d"]), &links),
            set(&["a", "b", "c", "d"]),
            "the whole path, endpoints included"
        );
    }

    #[test]
    fn side_branches_off_the_path_are_dropped() {
        // a -> b -> d is the path; b also needs x (below, leads nowhere
        // conflicted) and y needs a (above, nothing conflicted reaches it).
        let links = edges(&[("a", &["b"]), ("b", &["d", "x"]), ("y", &["a"])]);
        assert_eq!(
            subgraph_of(&set(&["a", "d"]), &links),
            set(&["a", "b", "d"]),
            "x is below the path and y above it"
        );
    }

    #[test]
    fn unrelated_conflicted_events_stay_alone() {
        let links = edges(&[("a", &["c"]), ("b", &["c"])]);
        assert_eq!(
            subgraph_of(&set(&["a", "b"]), &links),
            set(&["a", "b"]),
            "a shared ancestor is not between them"
        );
        assert_eq!(
            subgraph_of(&set(&["a"]), &links),
            set(&["a"]),
            "one event is its own subgraph"
        );
        assert!(
            subgraph_of(&HashSet::new(), &links).is_empty(),
            "no events, no subgraph"
        );
    }

    #[tokio::test]
    async fn the_subgraph_is_read_from_the_database() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        for (event, auth) in [("a", "b"), ("b", "c"), ("b", "x"), ("c", "d")] {
            sqlx::query("INSERT INTO matrix_event_auth (event_id, auth_id) VALUES ($1, $2)")
                .bind(format!("${event}:example.test"))
                .bind(format!("${auth}:example.test"))
                .execute(db.pool())
                .await
                .map(drop)
                .expect("the auth link inserts");
        }
        let subgraph = conflicted_subgraph(db.pool(), "!room:example.test", &set(&["a", "d"]))
            .await
            .expect("the subgraph computes");
        assert_eq!(subgraph, set(&["a", "b", "c", "d"]), "x is off the path");
        let single = conflicted_subgraph(db.pool(), "!room:example.test", &set(&["a"]))
            .await
            .expect("the subgraph computes");
        assert_eq!(single, set(&["a"]), "one event needs no query");
    }
}

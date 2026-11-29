//! Auth chains: the events reachable through `auth_events`, recursively.
//!
//! State resolution needs the auth chain of each state set and the "auth
//! difference" between forks; federation's `/send_join` and `/event_auth`
//! return chains. The links are the rows of `matrix_event_auth`, so one
//! recursive CTE walks a whole chain in a single round trip, the way Synapse's
//! `get_auth_chain_ids` does (without its chain-cover index).
//!
//! A room's chain can be huge, so every walk has a size guard: past
//! [`DEFAULT_LIMIT`] events (or the limit the `_with_limit` variants are
//! given) the walk stops with [`AuthWalkError::TooLarge`] and logs a warning
//! naming the room, rather than loading an unbounded set into memory.

use std::{collections::HashSet, error::Error, fmt, hash::BuildHasher};

use ruma::OwnedEventId;
use sqlx::{Error as SqlxError, PgPool};
use tracing::warn;

/// The most events one auth chain may hold before the walk is refused.
pub const DEFAULT_LIMIT: usize = 100_000;

/// One recursive walk: every event reachable from the events in `$1` through
/// `auth_events`, stopping after `$2` rows.
///
/// The seeds are not in the answer unless another seed's chain reaches them.
/// `UNION` (not `UNION ALL`) removes repeats, so shared ancestry is visited
/// once and a cycle in bad data cannot loop forever. Postgres evaluates a
/// recursive CTE lazily, so the outer `LIMIT` stops the walk early.
const CHAIN_SQL: &str = "WITH RECURSIVE chain (event_id) AS (
    SELECT auth_id FROM matrix_event_auth WHERE event_id = ANY($1::text[])
    UNION
    SELECT a.auth_id FROM matrix_event_auth a JOIN chain c ON a.event_id = c.event_id
)
SELECT event_id FROM chain LIMIT $2";

/// Why an auth chain could not be computed.
#[derive(Debug)]
pub enum AuthWalkError {
    /// The chain has more events than the limit allows.
    TooLarge {
        /// The room the walk was for, for the log and the caller.
        room_id: String,
        /// The limit that was exceeded.
        limit: usize,
    },
    /// The database held an event ID that is not a valid Matrix event ID.
    InvalidEventId(String),
    /// A PostgreSQL failure.
    Database(SqlxError),
}

impl fmt::Display for AuthWalkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge { room_id, limit } => {
                write!(f, "auth chain in {room_id} exceeds {limit} events")
            }
            Self::InvalidEventId(id) => write!(f, "stored auth event id '{id}' is invalid"),
            Self::Database(source) => write!(f, "auth chain query failed: {source}"),
        }
    }
}

impl Error for AuthWalkError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Database(source) => Some(source),
            Self::TooLarge { .. } | Self::InvalidEventId(_) => None,
        }
    }
}

impl From<SqlxError> for AuthWalkError {
    fn from(source: SqlxError) -> Self {
        Self::Database(source)
    }
}

/// The auth chain of `event_ids`, with the default size guard.
///
/// See [`auth_chain_ids_with_limit`].
///
/// # Errors
///
/// [`AuthWalkError::TooLarge`] past [`DEFAULT_LIMIT`] events, or a database
/// failure.
pub async fn auth_chain_ids(
    db: &PgPool,
    room_id: &str,
    event_ids: &[OwnedEventId],
) -> Result<HashSet<OwnedEventId>, AuthWalkError> {
    auth_chain_ids_with_limit(db, room_id, event_ids, DEFAULT_LIMIT).await
}

/// Every event reachable from `event_ids` through `auth_events`.
///
/// One recursive query, however deep the chain. The given events are not part
/// of the answer unless another given event's chain reaches them. An empty
/// input is an empty chain with no query. `room_id` only names the room in the
/// warning logged when the chain holds more than `limit` events.
///
/// # Errors
///
/// [`AuthWalkError::TooLarge`] when the chain exceeds `limit` events,
/// [`AuthWalkError::InvalidEventId`] for a malformed stored ID, or a database
/// failure.
pub async fn auth_chain_ids_with_limit(
    db: &PgPool,
    room_id: &str,
    event_ids: &[OwnedEventId],
    limit: usize,
) -> Result<HashSet<OwnedEventId>, AuthWalkError> {
    if event_ids.is_empty() {
        return Ok(HashSet::new());
    }
    let seeds: Vec<&str> = event_ids.iter().map(|id| id.as_str()).collect();
    let fetch = i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX);
    let rows = sqlx::query_scalar::<_, String>(CHAIN_SQL)
        .bind(seeds.as_slice())
        .bind(fetch)
        .fetch_all(db)
        .await?;
    if rows.len() > limit {
        warn!(room_id, limit, "auth chain exceeds the size limit");
        return Err(AuthWalkError::TooLarge {
            room_id: room_id.to_owned(),
            limit,
        });
    }
    let mut chain = HashSet::with_capacity(rows.len());
    for raw in rows {
        match OwnedEventId::try_from(raw.as_str()) {
            Ok(id) => {
                let _new: bool = chain.insert(id);
            }
            Err(_) => return Err(AuthWalkError::InvalidEventId(raw)),
        }
    }
    Ok(chain)
}

/// The auth difference of `sets`, with the default size guard.
///
/// See [`auth_chain_difference_with_limit`].
///
/// # Errors
///
/// [`AuthWalkError::TooLarge`] when any set's chain passes [`DEFAULT_LIMIT`]
/// events, or a database failure.
pub async fn auth_chain_difference<S: BuildHasher + Sync>(
    db: &PgPool,
    room_id: &str,
    sets: &[HashSet<OwnedEventId, S>],
) -> Result<HashSet<OwnedEventId>, AuthWalkError> {
    auth_chain_difference_with_limit(db, room_id, sets, DEFAULT_LIMIT).await
}

/// The events in some set's auth chain but not in every set's.
///
/// This is the auth difference state resolution v2 takes as input. A set is a
/// state set (its events); its chain is the events it names plus everything
/// they reach through `auth_events`, so an event that only one fork contains
/// is in the difference itself. With no sets, or one, the difference is empty;
/// an empty set shares nothing, so the difference is then everything the other
/// sets' chains hold. Each set's chain is bounded by `limit` events.
///
/// # Errors
///
/// [`AuthWalkError::TooLarge`] when any set's chain exceeds `limit` events,
/// or a database failure.
pub async fn auth_chain_difference_with_limit<S: BuildHasher + Sync>(
    db: &PgPool,
    room_id: &str,
    sets: &[HashSet<OwnedEventId, S>],
    limit: usize,
) -> Result<HashSet<OwnedEventId>, AuthWalkError> {
    let mut chains: Vec<HashSet<OwnedEventId>> = Vec::with_capacity(sets.len());
    for set in sets {
        let seeds: Vec<OwnedEventId> = set.iter().cloned().collect();
        let mut chain = auth_chain_ids_with_limit(db, room_id, &seeds, limit).await?;
        chain.extend(seeds);
        chains.push(chain);
    }
    let difference = chains
        .iter()
        .flatten()
        .filter(|id| !chains.iter().all(|chain| chain.contains(*id)))
        .cloned()
        .collect();
    Ok(difference)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The room every test walks.
    const ROOM: &str = "!room:example.test";

    /// The event ID the tests give `name`.
    fn raw(name: &str) -> String {
        format!("${name}:example.test")
    }

    /// The parsed event ID for `name`.
    fn eid(name: &str) -> OwnedEventId {
        OwnedEventId::try_from(raw(name).as_str()).expect("a valid event id")
    }

    /// No state sets at all, typed so the hasher parameter is known.
    const fn no_sets() -> [HashSet<OwnedEventId>; 0] {
        []
    }

    /// A set of parsed event IDs.
    fn set(names: &[&str]) -> HashSet<OwnedEventId> {
        names.iter().map(|name| eid(name)).collect()
    }

    /// Stores `event`'s auth links to each of `auth`.
    async fn link(pool: &PgPool, event: &str, auth: &[&str]) {
        for parent in auth {
            sqlx::query("INSERT INTO matrix_event_auth (event_id, auth_id) VALUES ($1, $2)")
                .bind(raw(event))
                .bind(raw(parent))
                .execute(pool)
                .await
                .map(drop)
                .expect("the auth link inserts");
        }
    }

    /// Builds the shared test DAG.
    ///
    /// `create` has no auth events; `alice` authed by `create`; `power` by
    /// `create` and `alice`; `topic` by `create`, `power` and `alice`; `bob`
    /// by `create` and `power`.
    async fn build_dag(pool: &PgPool) {
        link(pool, "alice", &["create"]).await;
        link(pool, "power", &["create", "alice"]).await;
        link(pool, "topic", &["create", "power", "alice"]).await;
        link(pool, "bob", &["create", "power"]).await;
    }

    #[tokio::test]
    async fn a_chain_follows_auth_events_recursively() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        build_dag(db.pool()).await;
        let chain = auth_chain_ids(db.pool(), ROOM, &[eid("topic")])
            .await
            .expect("the chain computes");
        assert_eq!(chain, set(&["create", "power", "alice"]), "topic's chain");
        let root = auth_chain_ids(db.pool(), ROOM, &[eid("create")])
            .await
            .expect("the chain computes");
        assert!(root.is_empty(), "an event with no auth events has no chain");
    }

    #[tokio::test]
    async fn shared_ancestry_is_counted_once() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        build_dag(db.pool()).await;
        let chain = auth_chain_ids(db.pool(), ROOM, &[eid("topic"), eid("bob")])
            .await
            .expect("the chain computes");
        assert_eq!(chain, set(&["create", "power", "alice"]), "union of chains");
    }

    #[tokio::test]
    async fn a_given_event_is_included_only_when_another_reaches_it() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        build_dag(db.pool()).await;
        let chain = auth_chain_ids(db.pool(), ROOM, &[eid("power"), eid("topic")])
            .await
            .expect("the chain computes");
        assert!(chain.contains(&eid("power")), "topic reaches power");
        assert!(!chain.contains(&eid("topic")), "nothing reaches topic");
    }

    #[tokio::test]
    async fn an_empty_input_is_an_empty_chain() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        build_dag(db.pool()).await;
        let chain = auth_chain_ids(db.pool(), ROOM, &[])
            .await
            .expect("the chain computes");
        assert!(chain.is_empty(), "no seeds, no chain");
        let difference = auth_chain_difference(db.pool(), ROOM, &no_sets())
            .await
            .expect("the difference computes");
        assert!(difference.is_empty(), "no sets, no difference");
        let single = auth_chain_difference(db.pool(), ROOM, &[set(&["topic"])])
            .await
            .expect("the difference computes");
        assert!(single.is_empty(), "one set has nothing to differ from");
    }

    #[tokio::test]
    async fn the_difference_of_two_forks_is_what_only_one_holds() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        build_dag(db.pool()).await;
        let difference = auth_chain_difference(db.pool(), ROOM, &[set(&["topic"]), set(&["bob"])])
            .await
            .expect("the difference computes");
        assert_eq!(difference, set(&["topic", "bob"]), "only the fork heads");
        let same = auth_chain_difference(db.pool(), ROOM, &[set(&["topic"]), set(&["topic"])])
            .await
            .expect("the difference computes");
        assert!(same.is_empty(), "identical forks do not differ");
    }

    #[tokio::test]
    async fn an_empty_set_shares_nothing() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        build_dag(db.pool()).await;
        let difference = auth_chain_difference(db.pool(), ROOM, &[set(&["bob"]), set(&[])])
            .await
            .expect("the difference computes");
        assert_eq!(difference, set(&["bob", "power", "alice", "create"]));
    }

    #[tokio::test]
    async fn a_chain_past_the_limit_is_refused() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        build_dag(db.pool()).await;
        let seeds = [eid("topic")];
        let refused = auth_chain_ids_with_limit(db.pool(), ROOM, &seeds, 2).await;
        assert!(
            matches!(&refused, Err(AuthWalkError::TooLarge { room_id, limit: 2 }) if room_id == ROOM),
            "three events over a limit of two: {refused:?}"
        );
        let allowed = auth_chain_ids_with_limit(db.pool(), ROOM, &seeds, 3)
            .await
            .expect("a chain at the limit is allowed");
        assert_eq!(allowed.len(), 3, "the chain at the limit");
        let difference =
            auth_chain_difference_with_limit(db.pool(), ROOM, &[set(&["topic"]), set(&[])], 2)
                .await;
        assert!(
            matches!(difference, Err(AuthWalkError::TooLarge { .. })),
            "the difference is guarded too"
        );
    }

    #[test]
    fn errors_describe_themselves() {
        let too_large = AuthWalkError::TooLarge {
            room_id: ROOM.to_owned(),
            limit: 5,
        };
        assert_eq!(
            too_large.to_string(),
            "auth chain in !room:example.test exceeds 5 events"
        );
        assert!(too_large.source().is_none(), "no source for a limit error");
        let invalid = AuthWalkError::InvalidEventId("nope".to_owned());
        assert!(invalid.to_string().contains("nope"), "names the bad id");
        let database = AuthWalkError::from(SqlxError::RowNotFound);
        assert!(database.source().is_some(), "database errors have a source");
        assert!(database.to_string().contains("auth chain query failed"));
    }
}

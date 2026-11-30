//! State resolution: one agreed state out of several forks.
//!
//! When an event has several `prev_events` whose states differ, the state
//! before it is the *resolution* of those states. [`resolve_state`] wires
//! `ruma::state_res::resolve` (state resolution v2 for room versions 10 and 11,
//! v2.1 for 12) to the database: it computes each state's auth chain with
//! [`auth_chain`], batch-loads the events the algorithm reads from
//! `matrix_events` into a per-call cache (ruma's fetcher is synchronous), and
//! hands both over.
//!
//! The work is skipped when it is not needed: no state resolves to the empty
//! state, one state to itself, and states that agree on every key to that
//! state, all without loading an event. Real resolutions take a permit of the
//! semaphore in [`MatrixState`](crate::matrix::state_handle::MatrixState), so
//! only `MATRIX_STATE_RES_CONCURRENCY` of them run at once. A rejected event
//! (a stored `rejected_reason`) reaches ruma flagged as rejected, so the
//! iterative auth checks do not use it as an auth event.

mod subgraph;

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    error::Error,
    fmt,
    time::Instant,
};

use ruma::{
    OwnedEventId,
    events::StateEventType,
    room_version_rules::{AuthorizationRules, StateResolutionV2Rules},
    state_res::{Error as RumaError, Event as _, resolve, utils::event_id_set::EventIdSet},
};
use sqlx::PgPool;
use tokio::sync::Semaphore;
use tracing::{info, warn};

use super::{
    StateMap,
    auth_chain::{self, AuthWalkError},
    authorize::AuthEvent,
};
use crate::{matrix::room_version::SupportedRoomVersion, models::matrix_event};

/// A key of a [`StateMap`]: an event type and a state key.
type StateKey = (StateEventType, String);

/// A state in the form ruma resolves.
type RumaStateMap = HashMap<StateKey, OwnedEventId>;

/// The events at each key the states disagree on, in key order.
type Conflicted = BTreeMap<StateKey, BTreeSet<OwnedEventId>>;

/// Why a state could not be resolved.
#[derive(Debug)]
pub enum ResolveError {
    /// The room version has no state resolution v2 rules.
    Unsupported(String),
    /// An auth chain could not be computed.
    Chain(AuthWalkError),
    /// The database failed.
    Store(String),
    /// A stored event is unreadable.
    Unreadable {
        /// The stored event.
        event_id: String,
        /// What is wrong with it.
        reason: String,
    },
    /// An event the algorithm needs is not stored.
    Missing(OwnedEventId),
    /// Ruma refused the input.
    Ruma(String),
    /// The concurrency limiter is closed.
    Closed,
}

impl fmt::Display for ResolveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported(reason) => write!(f, "cannot resolve state: {reason}"),
            Self::Chain(source) => write!(f, "cannot resolve state: {source}"),
            Self::Store(reason) => write!(f, "cannot resolve state: database failed: {reason}"),
            Self::Unreadable { event_id, reason } => {
                write!(
                    f,
                    "cannot resolve state: stored event {event_id} unreadable: {reason}"
                )
            }
            Self::Missing(event_id) => {
                write!(f, "cannot resolve state: event {event_id} is not stored")
            }
            Self::Ruma(reason) => write!(f, "state resolution failed: {reason}"),
            Self::Closed => f.write_str("cannot resolve state: the limiter is closed"),
        }
    }
}

impl Error for ResolveError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Chain(source) => Some(source),
            Self::Unsupported(_)
            | Self::Store(_)
            | Self::Unreadable { .. }
            | Self::Missing(_)
            | Self::Ruma(_)
            | Self::Closed => None,
        }
    }
}

impl From<AuthWalkError> for ResolveError {
    fn from(source: AuthWalkError) -> Self {
        Self::Chain(source)
    }
}

/// The keys `states` disagree on, with the events they name there.
///
/// A key is agreed when every state holds the same event for it; a key that
/// some state lacks is conflicted, whatever the others hold.
fn conflicted_values(states: &[StateMap]) -> Conflicted {
    let keys: BTreeSet<&StateKey> = states.iter().flat_map(BTreeMap::keys).collect();
    let mut conflicted = Conflicted::new();
    for key in keys {
        let values: Vec<Option<&OwnedEventId>> =
            states.iter().map(|state| state.get(key)).collect();
        let agreed = values
            .first()
            .is_some_and(|first| first.is_some() && values.iter().all(|value| value == first));
        if !agreed {
            let events: BTreeSet<OwnedEventId> = values.into_iter().flatten().cloned().collect();
            let _old: Option<BTreeSet<OwnedEventId>> = conflicted.insert(key.clone(), events);
        }
    }
    conflicted
}

/// The events in some chain but not in every chain: the auth difference.
fn difference_of(chains: &[HashSet<OwnedEventId>]) -> HashSet<OwnedEventId> {
    chains
        .iter()
        .flatten()
        .filter(|id| !chains.iter().all(|chain| chain.contains(*id)))
        .cloned()
        .collect()
}

/// The auth chain of each state: its events and everything they reach.
async fn chains_of(
    db: &PgPool,
    room_id: &str,
    states: &[StateMap],
) -> Result<Vec<HashSet<OwnedEventId>>, AuthWalkError> {
    let mut chains = Vec::with_capacity(states.len());
    for state in states {
        let ids: Vec<OwnedEventId> = state.values().cloned().collect();
        let mut chain = auth_chain::auth_chain_ids(db, room_id, &ids).await?;
        chain.extend(ids);
        chains.push(chain);
    }
    Ok(chains)
}

/// The events loaded so far in one resolution, and the ones known to be absent.
#[derive(Debug)]
struct EventCache<'a> {
    /// Where events are loaded from.
    db: &'a PgPool,
    /// The loaded events.
    events: HashMap<OwnedEventId, AuthEvent>,
    /// IDs asked for that are not stored.
    absent: HashSet<OwnedEventId>,
}

impl<'a> EventCache<'a> {
    /// An empty cache over `db`.
    fn new(db: &'a PgPool) -> Self {
        Self {
            db,
            events: HashMap::new(),
            absent: HashSet::new(),
        }
    }

    /// Loads the events of `ids` that are not cached yet, in one batch.
    ///
    /// Returns the `auth_events` the newly loaded events name.
    async fn fill(
        &mut self,
        ids: HashSet<OwnedEventId>,
    ) -> Result<Vec<OwnedEventId>, ResolveError> {
        let wanted: Vec<String> = ids
            .into_iter()
            .filter(|id| !self.events.contains_key(id) && !self.absent.contains(id))
            .map(|id| id.as_str().to_owned())
            .collect();
        if wanted.is_empty() {
            return Ok(Vec::new());
        }
        let stored = matrix_event::get_many(self.db, &wanted)
            .await
            .map_err(|source| ResolveError::Store(source.to_string()))?;
        let mut neighbours = Vec::new();
        for row in &stored {
            let event = AuthEvent::from_stored(row).map_err(|source| ResolveError::Unreadable {
                event_id: row.event_id.clone(),
                reason: source.to_string(),
            })?;
            neighbours.extend(event.auth_event_ids().iter().cloned());
            let _old: Option<AuthEvent> = self.events.insert(event.event_id().clone(), event);
        }
        let unstored: Vec<OwnedEventId> = wanted
            .iter()
            .filter_map(|raw| OwnedEventId::try_from(raw.as_str()).ok())
            .filter(|id| !self.events.contains_key(id))
            .collect();
        self.absent.extend(unstored);
        Ok(neighbours)
    }

    /// Loads `ids` and, in a second batch, the auth events they name.
    async fn fill_with_neighbours(
        &mut self,
        ids: HashSet<OwnedEventId>,
    ) -> Result<(), ResolveError> {
        let neighbours = self.fill(ids).await?;
        self.fill(neighbours.into_iter().collect()).await.map(drop)
    }

    /// Loads `id` and its whole auth chain, the way a miss deep in a chain is filled.
    ///
    /// # Errors
    ///
    /// [`ResolveError::Missing`] when `id` was already known to be unloadable.
    async fn fill_chain(&mut self, room_id: &str, id: &OwnedEventId) -> Result<(), ResolveError> {
        if self.events.contains_key(id) || self.absent.contains(id) {
            return Err(ResolveError::Missing(id.clone()));
        }
        let mut chain =
            auth_chain::auth_chain_ids(self.db, room_id, std::slice::from_ref(id)).await?;
        let _new: bool = chain.insert(id.clone());
        self.fill(chain).await.map(drop)?;
        if self.events.contains_key(id) {
            Ok(())
        } else {
            Err(ResolveError::Missing(id.clone()))
        }
    }
}

/// What ruma resolves, apart from the events it reads.
#[derive(Debug)]
struct Problem {
    /// The room version's authorisation rules.
    auth: AuthorizationRules,
    /// The room version's state resolution rules.
    rules: StateResolutionV2Rules,
    /// The states to resolve.
    states: Vec<RumaStateMap>,
    /// The auth chain of each state.
    chains: Vec<HashSet<OwnedEventId>>,
    /// The conflicted state subgraph (empty before v12).
    subgraph: HashSet<OwnedEventId>,
}

impl Problem {
    /// Runs ruma's resolution reading events from `events`.
    fn solve(&self, events: &HashMap<OwnedEventId, AuthEvent>) -> Result<RumaStateMap, RumaError> {
        let chains: Vec<EventIdSet<OwnedEventId>> = self
            .chains
            .iter()
            .map(|chain| chain.iter().cloned().collect())
            .collect();
        let subgraph: EventIdSet<OwnedEventId> = self.subgraph.iter().cloned().collect();
        resolve(
            &self.auth,
            &self.rules,
            self.states.iter(),
            chains,
            |id| events.get(id).cloned(),
            |_conflicted| Some(subgraph.clone()),
        )
    }
}

/// The events worth loading before ruma runs.
///
/// The conflicted events, the auth difference, the subgraph, and the events
/// every rule check reads: the create, power levels and join rules of the
/// first state (and, from v12, the create event the room ID names).
fn preload_ids(
    version: SupportedRoomVersion,
    room_id: &str,
    states: &[StateMap],
    problem: &Problem,
    conflicted: &HashSet<OwnedEventId>,
) -> HashSet<OwnedEventId> {
    let mut ids: HashSet<OwnedEventId> = conflicted.clone();
    ids.extend(difference_of(&problem.chains));
    ids.extend(problem.subgraph.iter().cloned());
    let basics = [
        StateEventType::RoomCreate,
        StateEventType::RoomPowerLevels,
        StateEventType::RoomJoinRules,
    ];
    for kind in basics {
        let found = states
            .iter()
            .find_map(|state| state.get(&(kind.clone(), String::new())));
        ids.extend(found.cloned());
    }
    if version.creates_room_id_from_hash() {
        let create = room_id
            .strip_prefix('!')
            .and_then(|hash| OwnedEventId::try_from(format!("${hash}").as_str()).ok());
        ids.extend(create);
    }
    ids
}

/// Resolves `problem`, loading what ruma turns out to need and retrying.
///
/// A miss means ruma walked past the preloaded events (a power level chain,
/// an unconflicted event); the missing event and its auth chain are loaded and
/// the resolution runs again. Each retry loads at least one more event or
/// fails, so the loop ends.
async fn solve_loading(
    cache: &mut EventCache<'_>,
    room_id: &str,
    problem: &Problem,
) -> Result<RumaStateMap, ResolveError> {
    loop {
        let error = match problem.solve(&cache.events) {
            Ok(resolved) => return Ok(resolved),
            Err(error) => error,
        };
        if let RumaError::NotFound(id) = &error {
            cache.fill_chain(room_id, id).await?;
        } else {
            return Err(ResolveError::Ruma(error.to_string()));
        }
    }
}

/// Everything one resolution needs to know about its input.
#[derive(Clone, Copy, Debug)]
struct Request<'a> {
    /// The database.
    db: &'a PgPool,
    /// The room version.
    version: SupportedRoomVersion,
    /// The room the states are of.
    room_id: &'a str,
    /// The states, at least two of which disagree.
    states: &'a [StateMap],
    /// The keys they disagree on.
    conflicted: &'a Conflicted,
}

/// Resolves the disagreeing states of `request`; the caller holds the permit.
async fn resolve_conflicted(request: Request<'_>) -> Result<StateMap, ResolveError> {
    let Request {
        db,
        version,
        room_id,
        states,
        conflicted,
    } = request;
    let rules = version
        .rules()
        .map_err(|unsupported| ResolveError::Unsupported(unsupported.to_string()))?;
    let v2 = rules.state_res.v2_rules().copied().ok_or_else(|| {
        ResolveError::Unsupported(format!(
            "room version {} does not use state resolution v2",
            version.as_str()
        ))
    })?;
    let conflicted_ids: HashSet<OwnedEventId> = conflicted.values().flatten().cloned().collect();
    let subgraph = if v2.consider_conflicted_state_subgraph {
        subgraph::conflicted_subgraph(db, room_id, &conflicted_ids).await?
    } else {
        HashSet::new()
    };
    let problem = Problem {
        auth: rules.authorization,
        rules: v2,
        states: states
            .iter()
            .map(|state| state.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
            .collect(),
        chains: chains_of(db, room_id, states).await?,
        subgraph,
    };
    let mut cache = EventCache::new(db);
    cache
        .fill_with_neighbours(preload_ids(
            version,
            room_id,
            states,
            &problem,
            &conflicted_ids,
        ))
        .await?;
    if let Some(missing) = conflicted_ids
        .iter()
        .filter(|id| !cache.events.contains_key(*id))
        .min()
    {
        return Err(ResolveError::Missing(missing.clone()));
    }
    let resolved = solve_loading(&mut cache, room_id, &problem).await?;
    Ok(resolved.into_iter().collect())
}

/// The state that results from merging `states`.
///
/// No states resolve to the empty state, one state to itself, and states that
/// agree on every key to that state, none of which loads an event or takes a
/// permit. Otherwise the resolution runs under a permit of `permits`, so only
/// as many run at once as the semaphore allows, and logs the room, the number
/// of input states, the conflicted keys and the elapsed milliseconds.
///
/// # Errors
///
/// A [`ResolveError`] when the room version cannot be resolved, an event the
/// algorithm needs is not stored or is unreadable, a chain is too large, the
/// database fails, or ruma refuses the input.
pub async fn resolve_state(
    db: &PgPool,
    permits: &Semaphore,
    version: SupportedRoomVersion,
    room_id: &str,
    states: Vec<StateMap>,
) -> Result<StateMap, ResolveError> {
    let started = Instant::now();
    let inputs = states.len();
    let conflicted = conflicted_values(&states);
    let conflicted_keys = conflicted.len();
    let outcome = if conflicted.is_empty() {
        Ok(states.first().cloned().unwrap_or_default())
    } else {
        let request = Request {
            db,
            version,
            room_id,
            states: &states,
            conflicted: &conflicted,
        };
        match permits.acquire().await {
            Ok(permit) => {
                let resolved = resolve_conflicted(request).await;
                drop(permit);
                resolved
            }
            Err(_closed) => Err(ResolveError::Closed),
        }
    };
    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    if let Err(error) = &outcome {
        warn!(room_id, inputs, conflicted_keys, elapsed_ms, %error, "state resolution failed");
    } else {
        info!(
            room_id,
            inputs, conflicted_keys, elapsed_ms, "resolved room state"
        );
    }
    outcome
}

#[cfg(test)]
mod tests;

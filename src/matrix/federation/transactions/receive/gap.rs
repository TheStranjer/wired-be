//! Fetching what a received PDU needs before it can be persisted.
//!
//! A PDU can name prev events this server lacks: the origin sent it without
//! the events in between, or this server missed them. [`fill_prevs`] first
//! asks the origin for the events in between (one `get_missing_events` whose
//! `latest_events` is the PDU alone, at most ten events) and persists them,
//! oldest first, through the same steps as the PDU. An event of the answer
//! that is malformed for the room version is dropped and logged. A fetched
//! event whose own prevs are missing gets the room state at them instead of
//! another `get_missing_events`, as in Synapse's `_process_pulled_event`.
//!
//! If prevs of the PDU are still missing, and nothing of the answer was
//! dropped or failed to persist, the gap is too big for that: it asks for
//! the room state at each missing prev (`state_ids`, then the events it does
//! not have), persists those events as outliers, and gives the state before
//! the PDU for the persist step to use, as the prev events cannot give it. If
//! something was dropped or failed, the prevs may depend on it, so the PDU is
//! refused and nothing is asked for the state.
//!
//! [`fill_auth`] fetches missing auth events, with their own auth chain, from
//! the origin, and persists them as outliers. An outlier whose auth events
//! are not stored is not persisted, so nothing that depends on a dropped
//! event is stored.
//!
//! Spec: Server-Server API, "Checks performed on receipt of a PDU", steps 4
//! and 5. Reference: Synapse `_get_missing_events_for_pdu` and
//! `_compute_event_context_with_maybe_missing_prevs`.

use std::collections::BTreeSet;

use ruma::{OwnedEventId, events::StateEventType};
use tracing::{debug, warn};

use super::{Ctx, Ended, Fetching, accept, ended, read};
use crate::{
    matrix::{
        events::{
            builder::Pdu,
            persist::{Dispatch, PersistOptions, persist_event},
        },
        federation::fetch::{FetchError, MissingEvents},
        state::StateMap,
    },
    models::{matrix_event, matrix_state_group},
};

/// The most events one `get_missing_events` call asks for.
const MISSING_EVENTS_LIMIT: u32 = 10;
/// The most unknown events fetched one by one, before the whole state is fetched at once.
const SINGLE_FETCH_LIMIT: usize = 50;

/// The ending of a fetch that failed; the detail is logged.
fn fetch_failed(what: &str, error: &FetchError) -> Ended {
    warn!(what, %error, "fetching from the origin failed");
    ended("error", &format!("could not fetch {what}"))
}

/// The ids of `ids` that are not stored at all, as an outlier or not.
async fn unstored(ctx: &Ctx<'_>, ids: &[String]) -> Result<Vec<String>, Ended> {
    let found = read(matrix_event::get_many(&ctx.state.db, ids).await)?;
    Ok(ids
        .iter()
        .filter(|id| !found.iter().any(|event| event.event_id == **id))
        .cloned()
        .collect())
}

/// The `prev_events` of `pdu` that have no usable state: unknown, outliers, or stateless.
async fn missing_prevs(ctx: &Ctx<'_>, pdu: &Pdu) -> Result<Vec<String>, Ended> {
    let db = &ctx.state.db;
    let stored = read(matrix_event::get_many(db, &pdu.prev_events).await)?;
    let groups = read(matrix_state_group::groups_after(db, &pdu.prev_events).await)?;
    let missing: BTreeSet<String> = pdu
        .prev_events
        .iter()
        .filter(|id| {
            let usable = stored
                .iter()
                .any(|event| event.event_id == **id && !event.outlier);
            !(usable && groups.contains_key(*id))
        })
        .cloned()
        .collect();
    Ok(missing.into_iter().collect())
}

/// How asking for the events in between went.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pulled {
    /// Nothing was dropped, and every event that came was persisted (or none came).
    Whole,
    /// An event was dropped or could not be persisted, so the PDU's prevs may depend on it.
    Lossy,
}

/// Makes the prev events of `pdu` known, and gives the state before it if they cannot be.
///
/// `None` when every prev event has a state stored, so the persist step can
/// compute the state before `pdu` itself. `Some` is the state before `pdu`,
/// from the state fetched at the prevs that are still missing.
pub(super) async fn fill_prevs(
    ctx: &Ctx<'_>,
    pdu: &Pdu,
    fetching: Fetching,
) -> Result<Option<StateMap>, Ended> {
    let lacking = missing_prevs(ctx, pdu).await?;
    if lacking.is_empty() {
        return Ok(None);
    }
    let pulled = match fetching {
        Fetching::Gap => fetch_missing_events(ctx, pdu, &lacking).await?,
        Fetching::StateOnly => Pulled::Whole,
    };
    let missing = missing_prevs(ctx, pdu).await?;
    if missing.is_empty() {
        return Ok(None);
    }
    if pulled == Pulled::Lossy {
        return Err(ended(
            "missing_prev_events",
            "the prev events are unavailable: events between were dropped",
        ));
    }
    state_before(ctx, pdu, &missing).await.map(Some)
}

/// The `earliest_events` of a request for the events before `pdu`.
///
/// This server's forward extremities, and the prev events of `pdu` that it
/// has (not in `missing`), so the origin does not send those again.
async fn earliest_events(
    ctx: &Ctx<'_>,
    pdu: &Pdu,
    missing: &[String],
) -> Result<Vec<String>, Ended> {
    let mut earliest = read(matrix_event::forward_extremities(&ctx.state.db, ctx.room_id).await)?;
    for prev in &pdu.prev_events {
        if !missing.contains(prev) && !earliest.contains(prev) {
            earliest.push(prev.clone());
        }
    }
    Ok(earliest)
}

/// Asks the origin for the events between this server's latest and `pdu`, and persists them.
///
/// A failed fetch is not an error: the state is tried next. An event that
/// cannot be persisted is logged and left out, which makes the pull
/// [`Pulled::Lossy`], as does an event the fetcher dropped as malformed.
async fn fetch_missing_events(
    ctx: &Ctx<'_>,
    pdu: &Pdu,
    missing: &[String],
) -> Result<Pulled, Ended> {
    let earliest = earliest_events(ctx, pdu, missing).await?;
    let latest = [pdu.event_id.clone()];
    let request = MissingEvents {
        room_id: ctx.room_id,
        earliest_events: &earliest,
        latest_events: &latest,
        limit: MISSING_EVENTS_LIMIT,
        min_depth: 0,
    };
    let fetched = ctx
        .matrix
        .fetcher()
        .get_missing_events(&ctx.destinations, &request, ctx.version)
        .await;
    let found = match fetched {
        Ok(found) => found,
        Err(error) => {
            warn!(room_id = ctx.room_id, event_id = %pdu.event_id, %error, "could not fetch the missing events");
            return Ok(Pulled::Whole);
        }
    };
    let mut pulled = if found.dropped == 0 {
        Pulled::Whole
    } else {
        Pulled::Lossy
    };
    let mut events = found.events;
    events.sort_by_key(|event| (event.depth, event.event_id.clone()));
    ctx.count(events.len());
    for event in events {
        if event.event_id == pdu.event_id {
            continue;
        }
        let event_id = event.event_id.clone();
        if let Err(refusal) = accept(ctx, event, Fetching::StateOnly).await {
            pulled = Pulled::Lossy;
            debug!(
                room_id = ctx.room_id,
                %event_id,
                outcome = refusal.outcome,
                reason = %refusal.reason,
                "a fetched event was not persisted"
            );
        }
    }
    Ok(pulled)
}

/// The state before `pdu`: the states after its prev events, resolved.
///
/// The states after the prevs this server has are read from the database;
/// those of the `missing` prevs are fetched from the origin.
async fn state_before(ctx: &Ctx<'_>, pdu: &Pdu, missing: &[String]) -> Result<StateMap, Ended> {
    let db = &ctx.state.db;
    let known: Vec<String> = pdu
        .prev_events
        .iter()
        .filter(|id| !missing.contains(id))
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let groups = read(matrix_state_group::groups_after(db, &known).await)?;
    let mut states = Vec::new();
    let mut group_ids: Vec<i64> = groups.values().copied().collect();
    group_ids.sort_unstable();
    group_ids.dedup();
    for group in group_ids {
        states.push(read(matrix_state_group::full_state(db, group).await)?);
    }
    for prev in missing {
        states.push(state_after(ctx, prev).await?);
    }
    if states.len() == 1 {
        return Ok(states.pop().unwrap_or_default());
    }
    ctx.matrix
        .resolve_state(db, ctx.version, ctx.room_id, states)
        .await
        .map_err(|error| {
            warn!(room_id = ctx.room_id, %error, "could not resolve the fetched state");
            ended("error", "could not resolve the room state")
        })
}

/// The room state after the event `prev`, which the origin has and this server lacks.
///
/// Fetches the state events and auth chain this server does not have, and
/// persists them as outliers.
async fn state_after(ctx: &Ctx<'_>, prev: &str) -> Result<StateMap, Ended> {
    let ids = ctx
        .matrix
        .fetcher()
        .fetch_state_ids(&ctx.destinations, ctx.room_id, prev)
        .await
        .map_err(|error| fetch_failed("the room state", &error))?;
    let wanted: BTreeSet<&String> = ids.pdu_ids.iter().chain(&ids.auth_chain_ids).collect();
    let wanted: Vec<String> = wanted.into_iter().cloned().collect();
    fetch_unknown(ctx, prev, &wanted).await?;
    state_map(ctx, &ids.pdu_ids).await
}

/// Fetches the events of `ids` this server lacks, as of the state after `prev`, as outliers.
///
/// A few are fetched one by one; many come with the whole state in one call.
async fn fetch_unknown(ctx: &Ctx<'_>, prev: &str, ids: &[String]) -> Result<(), Ended> {
    let unknown = unstored(ctx, ids).await?;
    if unknown.is_empty() {
        return Ok(());
    }
    let fetcher = ctx.matrix.fetcher();
    let mut events = Vec::new();
    if unknown.len() > SINGLE_FETCH_LIMIT {
        let state = fetcher
            .fetch_state(&ctx.destinations, ctx.room_id, prev, ctx.version)
            .await
            .map_err(|error| fetch_failed("the room state", &error))?;
        events.extend(
            state
                .pdus
                .into_iter()
                .chain(state.auth_chain)
                .filter(|event| unknown.contains(&event.event_id)),
        );
    } else {
        for id in &unknown {
            let event = fetcher
                .fetch_event(&ctx.destinations, id, ctx.version)
                .await
                .map_err(|error| fetch_failed("a state event", &error))?;
            events.push(event);
        }
    }
    ctx.count(events.len());
    persist_outliers(ctx, events).await
}

/// Persists `events` as outliers, those that authorise others first.
///
/// An event's auth events are shallower than it, so sorting by depth stores
/// them before it. An event whose auth events are not all stored by then is
/// dropped and logged, not stored as rejected: what depends on it is dropped
/// in turn.
async fn persist_outliers(ctx: &Ctx<'_>, mut events: Vec<Pdu>) -> Result<(), Ended> {
    events.sort_by_key(|event| (event.depth, event.event_id.clone()));
    let opts = PersistOptions {
        outlier: true,
        backfilled: false,
        dispatch: Dispatch::Local,
    };
    for event in &events {
        let lacking = unstored(ctx, &event.auth_events).await?;
        if !lacking.is_empty() {
            warn!(
                room_id = ctx.room_id,
                event_id = %event.event_id,
                ?lacking,
                "dropping a fetched event whose auth events are missing"
            );
            continue;
        }
        read(
            persist_event(ctx.state, ctx.version, event, opts)
                .await
                .map(drop),
        )?;
    }
    Ok(())
}

/// The state map of the state events `ids`, which are stored; rejected events are left out.
async fn state_map(ctx: &Ctx<'_>, ids: &[String]) -> Result<StateMap, Ended> {
    let rows = read(matrix_event::get_many(&ctx.state.db, ids).await)?;
    let mut map = StateMap::new();
    for id in ids {
        let row = rows
            .iter()
            .find(|row| row.event_id == *id)
            .ok_or_else(|| ended("error", &format!("the state event {id} is unavailable")))?;
        let Some(state_key) = &row.state_key else {
            continue;
        };
        if row.rejected_reason.is_some() {
            continue;
        }
        let event_id = OwnedEventId::try_from(id.as_str())
            .map_err(|source| ended("error", &format!("the event id {id} is invalid: {source}")))?;
        let _previous: Option<OwnedEventId> = map.insert(
            (StateEventType::from(row.kind.as_str()), state_key.clone()),
            event_id,
        );
    }
    Ok(map)
}

/// Fetches the auth events of `pdu` this server lacks, with their chain, as outliers.
pub(super) async fn fill_auth(ctx: &Ctx<'_>, pdu: &Pdu) -> Result<(), Ended> {
    if unstored(ctx, &pdu.auth_events).await?.is_empty() {
        return Ok(());
    }
    let chain = ctx
        .matrix
        .fetcher()
        .fetch_event_auth(&ctx.destinations, ctx.room_id, &pdu.event_id, ctx.version)
        .await
        .map_err(|error| fetch_failed("the auth events", &error))?;
    let ids: Vec<String> = chain.iter().map(|event| event.event_id.clone()).collect();
    let unknown = unstored(ctx, &ids).await?;
    let events: Vec<Pdu> = chain
        .into_iter()
        .filter(|event| unknown.contains(&event.event_id))
        .collect();
    ctx.count(events.len());
    persist_outliers(ctx, events).await?;
    if unstored(ctx, &pdu.auth_events).await?.is_empty() {
        Ok(())
    } else {
        Err(ended(
            "missing_auth_events",
            "the auth events are unavailable",
        ))
    }
}

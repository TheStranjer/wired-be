//! Fetching what a received PDU needs before it can be persisted.
//!
//! A PDU can name prev events this server lacks: the origin sent it without
//! the events in between, or this server missed them. For a PDU the origin
//! pushed, [`fill_prevs`] asks the origin for the events in between (one
//! `get_missing_events` whose `latest_events` is the PDU alone, at most ten
//! events) and persists them, oldest first, through the same steps as the
//! PDU. An event of the answer that is malformed for the room version is
//! dropped and logged. If prevs of the pushed PDU are still missing after
//! that, whatever the reason, the PDU is refused (`missing_prev_events`) and
//! no state is fetched for it, as in Synapse's `on_receive_pdu`.
//!
//! A fetched event whose own prevs are missing gets the room state at them
//! instead of another `get_missing_events`, as in Synapse's
//! `_process_pulled_event`: [`fill_prevs`] asks for the room state at each of
//! them (`state_ids`, then the events of it, and the prev itself, that it
//! does not have), persists those events as outliers, and gives the state
//! before the fetched event for the persist step to use, as the prev events
//! cannot give it. An event that cannot be fetched on its own, or cannot be
//! stored, is left out of that state, and the auth rules judge the fetched
//! event on what remains. The fetched event is refused when the state itself
//! cannot be fetched (`state_ids`, or `state` when many events are unknown).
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

/// Makes the prev events of `pdu` known, and gives the state before it if they cannot be.
///
/// `None` when every prev event has a state stored, so the persist step can
/// compute the state before `pdu` itself. `Some` is the state before a
/// fetched `pdu`, from the state fetched at the prevs that are still missing.
/// A pushed `pdu` (`Fetching::Gap`) whose prevs are still missing after
/// `get_missing_events` is refused, with no state fetched.
pub(super) async fn fill_prevs(
    ctx: &Ctx<'_>,
    pdu: &Pdu,
    fetching: Fetching,
) -> Result<Option<StateMap>, Ended> {
    let lacking = missing_prevs(ctx, pdu).await?;
    if lacking.is_empty() {
        return Ok(None);
    }
    if fetching == Fetching::Gap {
        fetch_missing_events(ctx, pdu, &lacking).await?;
    }
    let missing = missing_prevs(ctx, pdu).await?;
    if missing.is_empty() {
        return Ok(None);
    }
    match fetching {
        Fetching::Gap => {
            warn!(
                room_id = ctx.room_id,
                event_id = %pdu.event_id,
                ?missing,
                "refusing a PDU whose prev events could not be fetched"
            );
            Err(ended(
                "missing_prev_events",
                "the prev events are unavailable",
            ))
        }
        Fetching::StateOnly => state_before(ctx, pdu, &missing).await.map(Some),
    }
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

/// The events the origin has between this server's latest and `pdu`.
///
/// A failed fetch is not an error: it gives no events, so the prevs stay
/// missing. How many events the fetcher dropped as malformed is logged.
async fn request_missing_events(
    ctx: &Ctx<'_>,
    pdu: &Pdu,
    missing: &[String],
) -> Result<Vec<Pdu>, Ended> {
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
            return Ok(Vec::new());
        }
    };
    if found.dropped > 0 {
        warn!(room_id = ctx.room_id, event_id = %pdu.event_id, dropped = found.dropped, "missing events were dropped as malformed");
    }
    Ok(found.events)
}

/// Asks the origin for the events between this server's latest and `pdu`, and persists them.
///
/// An event that cannot be persisted is logged and left out.
async fn fetch_missing_events(ctx: &Ctx<'_>, pdu: &Pdu, missing: &[String]) -> Result<(), Ended> {
    let mut events = request_missing_events(ctx, pdu, missing).await?;
    events.sort_by_key(|event| (event.depth, event.event_id.clone()));
    ctx.count(events.len());
    for event in events {
        if event.event_id == pdu.event_id {
            continue;
        }
        let event_id = event.event_id.clone();
        if let Err(refusal) = accept(ctx, event, Fetching::StateOnly).await {
            debug!(
                room_id = ctx.room_id,
                %event_id,
                outcome = refusal.outcome,
                reason = %refusal.reason,
                "a fetched event was not persisted"
            );
        }
    }
    Ok(())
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
/// `state_ids` gives the state before `prev`, so `prev` is fetched too and,
/// when it is a state event, added. The events this server does not have are
/// persisted as outliers.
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
    let mut after = ids.pdu_ids;
    after.push(prev.to_owned());
    state_map(ctx, &after).await
}

/// Fetches `prev` and the events of `ids` this server lacks, as outliers.
///
/// `ids` are the state and auth chain at `prev`. A few are fetched one by
/// one; many come with the whole state in one call, and `prev`, which that
/// call does not hold, on its own.
async fn fetch_unknown(ctx: &Ctx<'_>, prev: &str, ids: &[String]) -> Result<(), Ended> {
    let mut single = unstored(ctx, ids).await?;
    let mut events = Vec::new();
    if single.len() > SINGLE_FETCH_LIMIT {
        let state = ctx
            .matrix
            .fetcher()
            .fetch_state(&ctx.destinations, ctx.room_id, prev, ctx.version)
            .await
            .map_err(|error| fetch_failed("the room state", &error))?;
        events.extend(
            state
                .pdus
                .into_iter()
                .chain(state.auth_chain)
                .filter(|event| single.contains(&event.event_id)),
        );
        single.clear();
    }
    for id in unstored(ctx, &[prev.to_owned()]).await? {
        if !single.contains(&id) {
            single.push(id);
        }
    }
    events.extend(fetch_each(ctx, &single).await);
    ctx.count(events.len());
    persist_outliers(ctx, events).await
}

/// The events of `ids`, fetched one by one; one that cannot be fetched is logged and left out.
async fn fetch_each(ctx: &Ctx<'_>, ids: &[String]) -> Vec<Pdu> {
    let fetcher = ctx.matrix.fetcher();
    let mut events = Vec::new();
    for id in ids {
        let answer = fetcher
            .fetch_event(&ctx.destinations, id, ctx.version)
            .await;
        match answer {
            Ok(event) => events.push(event),
            Err(error) => {
                warn!(room_id = ctx.room_id, event_id = %id, %error, "could not fetch a state event");
            }
        }
    }
    events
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

/// The state map of the state events among `ids`; a later one replaces an earlier one.
///
/// Events that are not stored, are of another room or are rejected are left out.
async fn state_map(ctx: &Ctx<'_>, ids: &[String]) -> Result<StateMap, Ended> {
    let rows = read(matrix_event::get_many(&ctx.state.db, ids).await)?;
    let mut map = StateMap::new();
    for id in ids {
        let Some(row) = rows
            .iter()
            .find(|row| row.event_id == *id && row.room_id == ctx.room_id)
        else {
            debug!(room_id = ctx.room_id, event_id = %id, "an event of the fetched state is unavailable");
            continue;
        };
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

//! Client API server-side search: `POST /v3/search`.
//!
//! Searches the text of messages, room names and topics (client-server spec,
//! "Server-side search"). Only the `room_events` category exists; any other
//! category in `search_categories` is ignored, and an empty one is answered
//! with `{"search_categories": {}}`.
//!
//! A search covers the rooms the caller is joined to, or left or was banned
//! from after joining and has not forgotten, narrowed by the filter's `rooms`
//! and `not_rooms`. The matching events come from PostgreSQL full text search
//! (`matrix_event_search`, see [`matrix_event_search`]): every word of the
//! `search_term` must match, a word matching the words that start with it.
//! What the caller may read is decided per event afterwards: history
//! visibility, ignored users and the filter's `senders`, `types` and
//! `contains_url`. Redacted events are not found.
//!
//! Results come best first (`order_by` `rank`, the default) or newest first
//! (`recent`) and are returned as `/messages` returns events. `count` is the
//! number of events that match in the searched rooms, before the per-event
//! checks, so it can exceed what the caller can page through. A full page has
//! an opaque `next_batch`, which goes in the `next_batch` query parameter of
//! the next request; it is absent once a page comes back short.
//!
//! Optional parts of a request: `event_context` adds the events around each
//! result (see the `around` module), `include_state` the current state of
//! the result rooms the caller is joined to, and `groupings` a `groups`
//! object that sorts the page's results by room or sender.

mod answer;
mod around;
mod hits;
mod request;
mod terms;
#[cfg(test)]
mod tests;
mod token;

use std::collections::HashSet;

use axum::{
    Json, Router,
    extract::{Query, State, rejection::QueryRejection},
    routing::post,
};
use ruma::OwnedUserId;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sqlx::PgConnection;

use self::{
    answer::Entry,
    hits::{Found, Read},
    request::{Body, Plan},
};
use crate::{
    error::{AppError, AppResult},
    matrix::{
        auth::MatrixUser, error::MatrixError, filter::EventFilter, ignored_users::ignored_users,
        json::MatrixJson,
    },
    models::matrix_event_search::{self, Cursor, Search},
    state::AppState,
};

/// The search area's routes.
pub fn router() -> Router<AppState> {
    Router::new().route("/v3/search", post(search))
}

/// The query string of `POST /v3/search`.
#[derive(Debug, Default, Deserialize)]
struct SearchQuery {
    /// The `next_batch` of an earlier answer: where the page starts.
    next_batch: Option<String>,
}

/// Sets `key` of `map` to `value`.
fn put(map: &mut Map<String, Value>, key: &str, value: Value) {
    drop(map.insert(key.to_owned(), value));
}

/// The rooms of the search: those the caller may search, narrowed by the filter.
async fn searched_rooms(
    conn: &mut PgConnection,
    user_id: &str,
    filter: &EventFilter,
) -> AppResult<Vec<String>> {
    let mut rooms = matrix_event_search::searchable_rooms(&mut *conn, user_id).await?;
    rooms.retain(|room| {
        filter
            .rooms
            .as_ref()
            .is_none_or(|wanted| wanted.contains(room))
            && !filter.not_rooms.contains(room)
    });
    Ok(rooms)
}

/// How many events match, and the page of them the caller may see.
async fn find(
    conn: &mut PgConnection,
    caller: &MatrixUser,
    plan: &Plan,
    ignored: &HashSet<OwnedUserId>,
    after: Option<Cursor>,
) -> Result<(i64, Found), MatrixError> {
    let user_id = caller.user_id.as_str();
    let rooms = searched_rooms(conn, user_id, &plan.filter).await?;
    let Some(terms) = plan.terms.as_ref().filter(|_terms| !rooms.is_empty()) else {
        return Ok((
            0,
            Found {
                hits: Vec::new(),
                next: None,
            },
        ));
    };
    let search = Search {
        rooms: &rooms,
        keys: &plan.keys,
        query: &terms.query,
    };
    let total = matrix_event_search::count(&mut *conn, &search).await?;
    let read = Read {
        user_id,
        search,
        ranking: plan.ranking,
        filter: &plan.filter,
        ignored,
        limit: plan.limit(),
    };
    let found = hits::collect(conn, &read, after).await?;
    Ok((total, found))
}

/// The hits of `found` with the events around each, when the plan asks for them.
async fn entries_of(
    conn: &mut PgConnection,
    caller: &MatrixUser,
    plan: &Plan,
    ignored: &HashSet<OwnedUserId>,
    found: Found,
) -> AppResult<Vec<Entry>> {
    let user_id = caller.user_id.as_str();
    let mut entries = Vec::with_capacity(found.hits.len());
    for hit in found.hits {
        let around = match plan.neighbours {
            Some(wanted) => Some(around::of(conn, user_id, ignored, &hit.event, wanted).await?),
            None => None,
        };
        entries.push(Entry { hit, around });
    }
    Ok(entries)
}

/// The `room_events` object of the answer to the search `plan`.
async fn room_events(
    state: &AppState,
    caller: &MatrixUser,
    plan: Plan,
    after: Option<Cursor>,
) -> Result<Value, MatrixError> {
    let mut conn = state.db.acquire().await.map_err(AppError::from)?;
    let ignored = ignored_users(&mut *conn, caller.user_id.as_str()).await?;
    let (total, found) = find(&mut conn, caller, &plan, &ignored, after).await?;
    let next = found.next;
    let entries = entries_of(&mut conn, caller, &plan, &ignored, found).await?;
    let profiles = plan.neighbours.is_some_and(|wanted| wanted.profile);
    let results = answer::results(&mut conn, caller, &entries, profiles).await?;
    let mut body = Map::new();
    put(&mut body, "count", json!(total));
    put(
        &mut body,
        "highlights",
        json!(plan.terms.map_or_default(|terms| terms.words)),
    );
    put(&mut body, "results", Value::Array(results));
    if let Some(cursor) = next {
        put(
            &mut body,
            "next_batch",
            Value::String(token::encode(cursor)),
        );
    }
    if plan.include_state {
        put(
            &mut body,
            "state",
            answer::state(&mut conn, caller, &entries).await?,
        );
    }
    if !plan.groups.is_empty() {
        put(&mut body, "groups", answer::groups(&plan.groups, &entries));
    }
    Ok(Value::Object(body))
}

/// `POST /v3/search`: a server-side search.
async fn search(
    State(state): State<AppState>,
    caller: MatrixUser,
    query: Result<Query<SearchQuery>, QueryRejection>,
    MatrixJson(body): MatrixJson<Body>,
) -> Result<Json<Value>, MatrixError> {
    let Query(query) = query.map_err(|err| MatrixError::invalid_param(&err.body_text()))?;
    let mut categories = Map::new();
    if let Some(criteria) = body.search_categories.room_events {
        let plan = criteria.plan()?;
        let after = query.next_batch.as_deref().map(token::decode).transpose()?;
        let answer = room_events(&state, &caller, plan, after).await?;
        put(&mut categories, "room_events", answer);
    }
    Ok(Json(json!({"search_categories": categories})))
}

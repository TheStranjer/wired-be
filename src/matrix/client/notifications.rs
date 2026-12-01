//! Client API notifications endpoint: `GET /v3/notifications`.
//!
//! Lists the events that notified the caller, newest first, from the rows the
//! push job stores in `matrix_event_push_actions` (see
//! [`crate::matrix::push::actions`]). Each entry has the event in the client
//! format, its `room_id`, the `actions` of the rule that matched, `read`
//! (the caller's latest `m.read` or `m.read.private` receipt in the room is at
//! or after the event) and `ts`, when the notification was recorded.
//!
//! Query: `from`, the `next_token` of an earlier answer; `limit`, 50 unless
//! given and at most 100; `only=highlight`, to list highlighted events only.
//! `next_token` is present while older notifications remain. A token is the
//! `stream_ordering` of the last event of the page.

use std::collections::{BTreeMap, HashMap};

use axum::{
    Json, Router,
    extract::{Query, State},
    routing::get,
};
use chrono::Utc;
use serde_json::{Value, json};

use crate::{
    error::AppError,
    matrix::{
        auth::MatrixUser,
        error::MatrixError,
        events::render::{Requester, render_events_for},
    },
    models::{
        matrix_event::{self, MatrixEvent},
        matrix_push_action::{self, NotificationQuery, NotificationRow},
    },
    state::AppState,
};

/// The page size when the request names none.
const DEFAULT_LIMIT: i64 = 50;
/// The largest page size; a bigger `limit` is lowered to it.
const MAX_LIMIT: i64 = 100;
/// The value of `only` that lists highlighted notifications only.
const ONLY_HIGHLIGHT: &str = "highlight";

/// The notifications area's routes.
pub fn router() -> Router<AppState> {
    Router::new().route("/v3/notifications", get(notifications))
}

/// What the query string asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Params {
    /// Only notifications before this `stream_ordering`.
    from: Option<i64>,
    /// The page size.
    limit: i64,
    /// Whether only highlighted notifications are listed.
    highlight_only: bool,
}

impl Params {
    /// Reads the query string.
    ///
    /// # Errors
    ///
    /// `M_INVALID_PARAM` for a `from` that is not a token this endpoint gave
    /// out, or a `limit` that is not a whole number.
    fn parse(raw: &BTreeMap<String, String>) -> Result<Self, MatrixError> {
        let from = raw
            .get("from")
            .map(|token| {
                token
                    .parse::<i64>()
                    .ok()
                    .filter(|position| *position > 0)
                    .ok_or_else(|| MatrixError::invalid_param("Invalid from token"))
            })
            .transpose()?;
        let limit = raw
            .get("limit")
            .map(|text| {
                text.parse::<i64>()
                    .map_err(|_err| MatrixError::invalid_param("Invalid limit"))
            })
            .transpose()?
            .map_or(DEFAULT_LIMIT, |wanted| wanted.clamp(1, MAX_LIMIT));
        Ok(Self {
            from,
            limit,
            highlight_only: raw.get("only").map(String::as_str) == Some(ONLY_HIGHLIGHT),
        })
    }
}

/// `GET /v3/notifications`: the caller's notifications, newest first.
async fn notifications(
    State(state): State<AppState>,
    caller: MatrixUser,
    Query(raw): Query<BTreeMap<String, String>>,
) -> Result<Json<Value>, MatrixError> {
    let params = Params::parse(&raw)?;
    let mut rows = matrix_push_action::list(
        &state.db,
        &NotificationQuery {
            user_id: caller.user_id.as_str(),
            before: params.from,
            highlight_only: params.highlight_only,
            limit: params.limit.saturating_add(1),
        },
    )
    .await?;
    let more = rows.len() > usize::try_from(params.limit).unwrap_or(usize::MAX);
    if more {
        drop(rows.pop());
    }
    let next_token = rows
        .last()
        .filter(|_row| more)
        .map(|row| row.stream_ordering.to_string());
    let requester = Requester {
        user_id: caller.user_id.as_str(),
        device_id: caller.device_id.as_str(),
    };
    let events = rendered_events(&state, requester, &rows).await?;
    let entries: Vec<Value> = rows
        .iter()
        .filter_map(|row| events.get(&row.event_id).map(|event| entry(row, event)))
        .collect();
    let mut body = json!({"notifications": entries});
    if let (Some(token), Some(object)) = (next_token, body.as_object_mut()) {
        drop(object.insert("next_token".to_owned(), Value::String(token)));
    }
    Ok(Json(body))
}

/// One entry of the answer.
fn entry(row: &NotificationRow, event: &Value) -> Value {
    json!({
        "actions": row.actions,
        "event": event,
        "read": row.read,
        "room_id": row.room_id,
        "ts": row.inserted_at.timestamp_millis(),
    })
}

/// The client form of the events of `rows`, by event ID; an event that is no longer stored is absent.
async fn rendered_events(
    state: &AppState,
    requester: Requester<'_>,
    rows: &[NotificationRow],
) -> Result<HashMap<String, Value>, MatrixError> {
    let ids: Vec<String> = rows.iter().map(|row| row.event_id.clone()).collect();
    let stored: Vec<MatrixEvent> = matrix_event::get_many(&state.db, &ids).await?;
    let mut conn = state.db.acquire().await.map_err(AppError::from)?;
    let rendered =
        render_events_for(&mut conn, requester, &stored, Utc::now().timestamp_millis()).await?;
    Ok(stored
        .into_iter()
        .map(|event| event.event_id)
        .zip(rendered)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A query string of `pairs`.
    fn query(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn the_defaults_are_the_newest_fifty() {
        let params = Params::parse(&query(&[])).expect("no query parses");
        assert_eq!(
            params,
            Params {
                from: None,
                limit: 50,
                highlight_only: false
            }
        );
    }

    #[test]
    fn the_query_is_read() {
        let params = Params::parse(&query(&[
            ("from", "17"),
            ("limit", "3"),
            ("only", "highlight"),
        ]))
        .expect("a full query parses");
        assert_eq!(
            params,
            Params {
                from: Some(17),
                limit: 3,
                highlight_only: true
            }
        );
    }

    #[test]
    fn the_limit_is_kept_within_bounds_and_other_only_values_are_ignored() {
        let big =
            Params::parse(&query(&[("limit", "5000"), ("only", "everything")])).expect("parses");
        assert_eq!(big.limit, 100, "lowered to the maximum");
        assert!(!big.highlight_only, "only highlight narrows the list");
        let small = Params::parse(&query(&[("limit", "0")])).expect("parses");
        assert_eq!(small.limit, 1, "raised to one");
    }

    #[test]
    fn a_bad_from_or_limit_is_an_invalid_param() {
        for pairs in [
            [("from", "abc")],
            [("from", "-4")],
            [("from", "")],
            [("limit", "many")],
        ] {
            let error = Params::parse(&query(&pairs)).expect_err("refused");
            assert_eq!(error.errcode, "M_INVALID_PARAM", "{pairs:?}");
        }
    }
}

//! The public room list: `GET` and `POST /publicRooms`.
//!
//! Lists the rooms published in the directory, most joined members first
//! (see [`matrix_public_room`]). `limit` defaults to 20 and is capped at 100.
//! The page tokens `next_batch` and `prev_batch` are opaque: they encode the
//! offset of the page's first room. `server` naming another server goes to
//! `query_remote_public_rooms`, which asks that server.
//!
//! A `POST` body may pick application service lists too: a
//! `third_party_instance_id` of `appserviceId|networkId` lists that network's
//! rooms instead of the main directory, and `include_all_networks` lists the
//! main directory and every network (the two together are 400).
//!
//! [`list_local`] is the listing itself; the federation endpoint
//! `/_matrix/federation/v1/publicRooms` answers through it too.

use axum::{
    Json,
    extract::{Query, State, rejection::QueryRejection},
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::remote::query_remote_public_rooms;
use crate::{
    matrix::{
        auth::{MatrixUser, MaybeMatrixUser},
        error::MatrixError,
        json::MatrixJson,
    },
    models::matrix_public_room::{self, Networks, PublicRoom, Search},
    state::AppState,
};

/// The number of rooms when the request names no `limit`.
const DEFAULT_LIMIT: u64 = 20;
/// The most rooms one page holds, whatever `limit` asks for.
const MAX_LIMIT: u64 = 100;
/// What starts the text a page token encodes, followed by the offset.
const TOKEN_PREFIX: char = 'o';

/// The query string of both client routes.
#[derive(Debug, Default, Deserialize)]
pub(super) struct ListQuery {
    /// The server whose directory is wanted; this one when absent.
    server: Option<String>,
    /// The most rooms to return.
    limit: Option<u64>,
    /// The token of the page to start at.
    since: Option<String>,
}

/// The `filter` of a directory request.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct Filter {
    /// Text to look for in the name, topic or canonical alias.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub generic_search_term: Option<String>,
    /// The room types wanted; `null` stands for a room with no type.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub room_types: Option<Vec<Option<String>>>,
}

/// What a directory request asks for: the body of `POST /publicRooms`.
///
/// The same body goes to another server when its directory is asked for.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct Params {
    /// Which rooms to list.
    #[serde(default)]
    pub filter: Filter,
    /// The most rooms to return.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<u64>,
    /// The token of the page to start at.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
    /// Whether to list every application service network too.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub include_all_networks: Option<bool>,
    /// The one application service network to list, `appserviceId|networkId`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub third_party_instance_id: Option<String>,
}

/// The directories `params` asks for.
///
/// # Errors
///
/// 400 `M_INVALID_PARAM` for an instance ID without a `|`, or one given with
/// `include_all_networks`.
fn networks_of(params: &Params) -> Result<Networks<'_>, MatrixError> {
    let all = params.include_all_networks.unwrap_or(false);
    let Some(instance) = params.third_party_instance_id.as_deref() else {
        return Ok(if all { Networks::All } else { Networks::Main });
    };
    if all {
        return Err(MatrixError::invalid_param(
            "Can't use include_all_networks with an explicit network",
        ));
    }
    let (appservice_id, network_id) = instance
        .split_once('|')
        .ok_or_else(|| MatrixError::invalid_param("Invalid third_party_instance_id"))?;
    Ok(Networks::Of {
        appservice_id,
        network_id,
    })
}

/// One page of this server's directory, as the routes answer it.
#[derive(Debug, Serialize)]
pub struct Answer {
    /// The rooms of the page.
    chunk: Vec<PublicRoom>,
    /// How many rooms match in all.
    total_room_count_estimate: i64,
    /// The token of the next page, when there is one.
    #[serde(skip_serializing_if = "Option::is_none")]
    next_batch: Option<String>,
    /// The token of the previous page, when there is one.
    #[serde(skip_serializing_if = "Option::is_none")]
    prev_batch: Option<String>,
}

/// The token of the page that starts at `offset`.
fn token_for(offset: u64) -> String {
    URL_SAFE_NO_PAD.encode(format!("{TOKEN_PREFIX}{offset}"))
}

/// The offset a page token stands for.
fn offset_of(token: &str) -> Result<u64, MatrixError> {
    URL_SAFE_NO_PAD
        .decode(token)
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .and_then(|text| text.strip_prefix(TOKEN_PREFIX)?.parse().ok())
        .ok_or_else(|| MatrixError::invalid_param("Invalid pagination token"))
}

/// Reads this server's directory for `params`.
///
/// # Errors
///
/// 400 `M_INVALID_PARAM` for a page token this server did not issue or a
/// network selection that makes no sense; the database's failure otherwise.
pub async fn list_local(state: &AppState, params: &Params) -> Result<Answer, MatrixError> {
    let limit = params.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    let offset = params
        .since
        .as_deref()
        .map(offset_of)
        .transpose()?
        .unwrap_or(0);
    let page = matrix_public_room::list(
        &state.db,
        &Search {
            term: params.filter.generic_search_term.as_deref(),
            room_types: params.filter.room_types.as_deref(),
            limit: i64::try_from(limit).unwrap_or(i64::MAX),
            offset: i64::try_from(offset).unwrap_or(i64::MAX),
            networks: networks_of(params)?,
        },
    )
    .await?;
    let shown = u64::try_from(page.rooms.len()).unwrap_or(u64::MAX);
    let end = offset.saturating_add(shown);
    let more = i64::try_from(end).is_ok_and(|bound| bound < page.total);
    Ok(Answer {
        chunk: page.rooms,
        total_room_count_estimate: page.total,
        next_batch: more.then(|| token_for(end)),
        prev_batch: (offset > 0).then(|| token_for(offset.saturating_sub(limit))),
    })
}

/// Reads the directory of `server`, or this server's when `server` is absent or is this one.
async fn list(
    state: &AppState,
    server: Option<&str>,
    params: &Params,
) -> Result<Json<Value>, MatrixError> {
    let ours = &state.config.matrix.server_name;
    if let Some(other) = server.filter(|name| !name.eq_ignore_ascii_case(ours)) {
        return query_remote_public_rooms(state, other, params)
            .await
            .map(Json);
    }
    let answer = list_local(state, params).await?;
    serde_json::to_value(answer)
        .map(Json)
        .map_err(|err| MatrixError::unknown(&err.to_string()))
}

/// The query string of a request, or the 400 for a bad one.
fn query_of(query: Result<Query<ListQuery>, QueryRejection>) -> Result<ListQuery, MatrixError> {
    query
        .map(|Query(found)| found)
        .map_err(|err| MatrixError::invalid_param(&err.body_text()))
}

/// `GET /v3/publicRooms`: the directory, for anyone.
pub(super) async fn get_public_rooms(
    State(state): State<AppState>,
    MaybeMatrixUser(_): MaybeMatrixUser,
    query: Result<Query<ListQuery>, QueryRejection>,
) -> Result<Json<Value>, MatrixError> {
    let query = query_of(query)?;
    list(
        &state,
        query.server.as_deref(),
        &Params {
            limit: query.limit,
            since: query.since,
            ..Params::default()
        },
    )
    .await
}

/// `POST /v3/publicRooms`: the directory, filtered, for a signed-in user.
pub(super) async fn post_public_rooms(
    State(state): State<AppState>,
    _caller: MatrixUser,
    query: Result<Query<ListQuery>, QueryRejection>,
    MatrixJson(body): MatrixJson<Params>,
) -> Result<Json<Value>, MatrixError> {
    let query = query_of(query)?;
    list(&state, query.server.as_deref(), &body).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_token_round_trips_its_offset() {
        for offset in [0, 1, 20, 12_345] {
            assert_eq!(offset_of(&token_for(offset)).expect("decodes"), offset);
        }
    }

    #[test]
    fn a_junk_token_is_refused() {
        let negative = URL_SAFE_NO_PAD.encode("o-1");
        for token in ["", "!!!", "bm90IGFuIG9mZnNldA", negative.as_str()] {
            let err = offset_of(token).expect_err("refused");
            assert_eq!(err.errcode(), "M_INVALID_PARAM", "{token:?}");
        }
    }

    #[test]
    fn params_serialize_only_what_was_asked() {
        let empty = serde_json::to_value(Params::default()).expect("serializes");
        assert_eq!(empty, serde_json::json!({"filter": {}}), "nothing asked");

        let full = Params {
            filter: Filter {
                generic_search_term: Some("cats".to_owned()),
                room_types: Some(vec![None, Some("m.space".to_owned())]),
            },
            limit: Some(5),
            since: Some("t1".to_owned()),
            include_all_networks: Some(true),
            third_party_instance_id: Some("a|n".to_owned()),
        };
        assert_eq!(
            serde_json::to_value(full).expect("serializes"),
            serde_json::json!({
                "filter": {"generic_search_term": "cats", "room_types": [null, "m.space"]},
                "limit": 5,
                "since": "t1",
                "include_all_networks": true,
                "third_party_instance_id": "a|n"
            }),
            "everything asked"
        );
    }

    #[test]
    fn the_network_selection_is_read() {
        let params = |all: Option<bool>, instance: Option<&str>| Params {
            include_all_networks: all,
            third_party_instance_id: instance.map(str::to_owned),
            ..Params::default()
        };
        assert_eq!(
            networks_of(&params(None, None)).expect("main"),
            Networks::Main
        );
        assert_eq!(
            networks_of(&params(Some(true), None)).expect("all"),
            Networks::All
        );
        assert_eq!(
            networks_of(&params(Some(false), Some("bridge|irc|x"))).expect("one"),
            Networks::Of {
                appservice_id: "bridge",
                network_id: "irc|x",
            }
        );
        for bad in [
            params(None, Some("bridge")),
            params(Some(true), Some("a|n")),
        ] {
            let err = networks_of(&bad).expect_err("refused");
            assert_eq!(err.errcode(), "M_INVALID_PARAM", "{bad:?}");
        }
    }
}

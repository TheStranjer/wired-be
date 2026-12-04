//! Other servers' public room directories.
//!
//! [`query_remote_public_rooms`] lists the rooms another server publishes, for
//! a `server=` on `/publicRooms`. It `POST`s the filter, `limit` and `since`
//! to `/_matrix/federation/v1/publicRooms` there and, when the server answers
//! 404 or 405 (it has no `POST`), `GET`s the same path with `limit` and
//! `since` only: that form has no filter. The answer's `chunk` and tokens are
//! passed on as they came; a server's own tokens only mean something to that
//! server, so the client hands them back with the same `server`.
//!
//! An answer is kept for 60 seconds per server and request, by the federation
//! client's clock. A failure is not kept. Failures are 502 `M_UNKNOWN`, except
//! federation being off (403 `M_FORBIDDEN`) and a `server` that is no server
//! name or may not be contacted (400 `M_INVALID_PARAM`).
//!
//! Spec: server-server API, "Public Room Directory".

use std::time::Duration;

use axum::http::StatusCode;
use serde_json::Value;
use url::form_urlencoded;

use super::public_rooms::Params;
use crate::{
    matrix::{
        error::MatrixError,
        federation::client::{FederationClient, FederationError},
    },
    state::AppState,
};

/// How long an answer is served without asking again.
const CACHE_TTL: Duration = Duration::from_secs(60);
/// The path of the directory on the remote server.
const PATH: &str = "/_matrix/federation/v1/publicRooms";
/// The fields of the answer that are passed on.
const KEPT_FIELDS: [&str; 4] = [
    "chunk",
    "total_room_count_estimate",
    "next_batch",
    "prev_batch",
];

/// Lists the public rooms of `server`, which is not this server.
///
/// # Errors
///
/// 502 `M_UNKNOWN` when `server` cannot be reached, answers with an error, or
/// answers with something that is not a directory page; 403 `M_FORBIDDEN`
/// when federation is off; 400 `M_INVALID_PARAM` for a `server` that is not a
/// server name.
pub(super) async fn query_remote_public_rooms(
    state: &AppState,
    server: &str,
    params: &Params,
) -> Result<Value, MatrixError> {
    let client = &state
        .matrix
        .as_ref()
        .ok_or_else(|| refusal(&FederationError::Disabled, server))?
        .federation;
    let key = serde_json::to_string(params)
        .map(|text| format!("{}\n{text}", server.to_ascii_lowercase()))
        .map_err(|err| MatrixError::unknown(&err.to_string()))?;
    if let Some(kept) = client.cached_directory_answer(&key) {
        return Ok(kept);
    }
    let answer = fetch(client, server, params)
        .await
        .map_err(|err| refusal(&err, server))?;
    let page = page_of(answer, server)?;
    client.keep_directory_answer(key, page.clone(), CACHE_TTL);
    Ok(page)
}

/// Asks `server` for a page: by `POST`, or by `GET` when it has no `POST`.
async fn fetch(
    client: &FederationClient,
    server: &str,
    params: &Params,
) -> Result<Value, FederationError> {
    let body = serde_json::to_value(params)
        .map_err(|err| FederationError::InvalidRequest(err.to_string()))?;
    let posted = client.post_json(server, PATH, &body).await;
    if matches!(
        posted,
        Err(FederationError::Remote {
            status: 404 | 405,
            ..
        })
    ) {
        return client.get_json(server, &get_path(params)).await;
    }
    posted
}

/// The path and query of the `GET` form, which takes `limit` and `since`.
fn get_path(params: &Params) -> String {
    let mut query = form_urlencoded::Serializer::new(String::new());
    if let Some(limit) = params.limit {
        let _bound: &mut _ = query.append_pair("limit", &limit.to_string());
    }
    if let Some(since) = &params.since {
        let _bound: &mut _ = query.append_pair("since", since);
    }
    let query = query.finish();
    if query.is_empty() {
        PATH.to_owned()
    } else {
        format!("{PATH}?{query}")
    }
}

/// The part of `answer` that is passed on, or the 502 for one that is no page.
fn page_of(answer: Value, server: &str) -> Result<Value, MatrixError> {
    match answer {
        Value::Object(mut fields) if fields.get("chunk").is_some_and(Value::is_array) => {
            fields.retain(|name, _value| KEPT_FIELDS.contains(&name.as_str()));
            Ok(Value::Object(fields))
        }
        Value::Null
        | Value::Bool(_)
        | Value::Number(_)
        | Value::String(_)
        | Value::Array(_)
        | Value::Object(_) => Err(MatrixError::new(
            StatusCode::BAD_GATEWAY,
            "M_UNKNOWN",
            &format!("{server} answered with something that is not a room directory page"),
        )),
    }
}

/// The error a client gets for `err`, from asking `server`.
fn refusal(err: &FederationError, server: &str) -> MatrixError {
    match err {
        FederationError::Disabled => {
            MatrixError::forbidden("Federation is disabled, so other servers cannot be asked")
        }
        FederationError::OwnServer
        | FederationError::InvalidDestination(_)
        | FederationError::Blocked(_) => {
            MatrixError::invalid_param(&format!("{server} is not a server that can be asked"))
        }
        FederationError::InvalidRequest(_)
        | FederationError::Dns(_)
        | FederationError::Timeout
        | FederationError::Tls(_)
        | FederationError::Network(_)
        | FederationError::TooLarge
        | FederationError::Remote { .. }
        | FederationError::InvalidResponse(_)
        | FederationError::Signing(_)
        | FederationError::Interrupted => MatrixError::new(
            StatusCode::BAD_GATEWAY,
            "M_UNKNOWN",
            &format!(
                "Could not list the public rooms of {server}: {}",
                err.kind()
            ),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The `GET` form carries only what it can: `limit` and `since`, encoded.
    #[test]
    fn the_get_path_carries_limit_and_since() {
        let none = Params::default();
        assert_eq!(get_path(&none), PATH, "no query without parameters");

        let both = Params {
            limit: Some(5),
            since: Some("a b&c".to_owned()),
            ..Params::default()
        };
        assert_eq!(
            get_path(&both),
            format!("{PATH}?limit=5&since=a+b%26c"),
            "both, form-encoded"
        );
    }

    /// Only the page's own fields are passed on, and only a page at all.
    #[test]
    fn only_a_page_is_passed_on() {
        let page = page_of(
            serde_json::json!({"chunk": [{"room_id": "!a:x"}], "next_batch": "n", "extra": 1}),
            "x",
        )
        .expect("a page");
        assert_eq!(
            page,
            serde_json::json!({"chunk": [{"room_id": "!a:x"}], "next_batch": "n"}),
            "extra fields are dropped"
        );
        for bad in [
            serde_json::json!([]),
            serde_json::json!({}),
            serde_json::json!({"chunk": "no"}),
            Value::Null,
        ] {
            let err = page_of(bad, "x").expect_err("no page");
            assert_eq!(err.status(), StatusCode::BAD_GATEWAY, "a 502");
        }
    }
}

//! Client API push rule endpoints.
//!
//! Serves `GET /pushrules/`, `GET /pushrules/global/` and
//! `GET /pushrules/global/{kind}/{ruleId}`, and the changes to a rule in
//! [`write`]: `PUT`, `DELETE`, and `GET`/`PUT` of `enabled` and `actions`.
//! `/notifications` is still to come and pushers are in [`super::pushers`].
//! A user's ruleset is built in [`crate::matrix::push::rules`], evaluation
//! lives in [`crate::matrix::push`]. The spec writes the collection paths
//! with a trailing slash; both forms are served.

use axum::{
    Json, Router,
    extract::{Path, State},
    routing::get,
};
use serde_json::{Value, json};

use crate::{
    matrix::{auth::MatrixUser, error::MatrixError, push::rules},
    models::matrix_push_rule::Kind,
    state::AppState,
};

mod write;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod write_tests;

/// The push-rules area's routes.
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/v3/pushrules", get(get_all))
        .route("/v3/pushrules/", get(get_all))
        .route("/v3/pushrules/global", get(get_global))
        .route("/v3/pushrules/global/", get(get_global))
        .route(
            "/v3/pushrules/global/{kind}/{rule_id}",
            get(get_rule)
                .put(write::put_rule)
                .delete(write::delete_rule),
        )
        .route(
            "/v3/pushrules/global/{kind}/{rule_id}/enabled",
            get(write::get_enabled).put(write::put_enabled),
        )
        .route(
            "/v3/pushrules/global/{kind}/{rule_id}/actions",
            get(write::get_actions).put(write::put_actions),
        )
}

/// The caller's `global` ruleset in the spec's JSON form.
async fn global_json(state: &AppState, caller: &MatrixUser) -> Result<Value, MatrixError> {
    let ruleset = rules::ruleset_for(&state.db, caller).await?;
    rules::ruleset_json(&ruleset)
}

/// `GET /v3/pushrules/`: every rule of the caller, under `global`.
async fn get_all(
    State(state): State<AppState>,
    caller: MatrixUser,
) -> Result<Json<Value>, MatrixError> {
    let global = global_json(&state, &caller).await?;
    Ok(Json(json!({ "global": global })))
}

/// `GET /v3/pushrules/global/`: the caller's rules, by kind.
async fn get_global(
    State(state): State<AppState>,
    caller: MatrixUser,
) -> Result<Json<Value>, MatrixError> {
    global_json(&state, &caller).await.map(Json)
}

/// `GET /v3/pushrules/global/{kind}/{ruleId}`: one rule, 404 if the caller has none.
async fn get_rule(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path((kind, rule_id)): Path<(String, String)>,
) -> Result<Json<Value>, MatrixError> {
    let kind = Kind::parse(&kind).ok_or_else(|| MatrixError::not_found("Unknown rule kind"))?;
    let ruleset = rules::ruleset_for(&state.db, &caller).await?;
    rules::find_rule(&ruleset, kind, &rule_id)?
        .map(Json)
        .ok_or_else(|| MatrixError::not_found("Push rule does not exist"))
}

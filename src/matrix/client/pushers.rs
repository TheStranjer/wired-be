//! Client API pusher endpoints: `GET /v3/pushers` and `POST /v3/pushers/set`.
//!
//! A pusher tells the homeserver where to send an account's notifications.
//! These endpoints only store pushers (`matrix_pushers`); a job elsewhere
//! reads the table and sends to the gateways. Two kinds are accepted: `http`,
//! whose `data.url` must be an HTTPS URL ending in `/_matrix/push/v1/notify`,
//! and `email`, which is stored but never sent to. A pusher belongs to the
//! device that registered it and goes when that device is deleted.

use axum::{
    Json, Router,
    extract::State,
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use url::Url;

use crate::{
    matrix::{auth::MatrixUser, error::MatrixError, json::MatrixJson},
    models::matrix_pusher::{self, KIND_EMAIL, KIND_HTTP, MatrixPusher, NewPusher},
    state::AppState,
};

#[cfg(test)]
mod tests;

/// The most characters an `app_id` may have.
const MAX_APP_ID_CHARS: usize = 64;

/// The most bytes a `pushkey` may have.
const MAX_PUSHKEY_BYTES: usize = 512;

/// The path every push gateway URL must end with.
const GATEWAY_PATH_SUFFIX: &str = "/_matrix/push/v1/notify";

/// The pushers area's routes.
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/v3/pushers", get(list_pushers))
        .route("/v3/pushers/set", post(set_pusher))
}

/// The body of `POST /pushers/set`.
#[derive(Debug, Deserialize)]
struct SetPusher {
    /// The application's reverse-DNS identifier.
    app_id: String,
    /// The routing address of the notification.
    pushkey: String,
    /// The kind of pusher; `null` deletes the pusher. The key itself is required.
    #[serde(deserialize_with = "Option::deserialize")]
    kind: Option<String>,
    /// What the user sees as the owning application; required unless deleting.
    app_display_name: Option<String>,
    /// What the user sees as the owning device; required unless deleting.
    device_display_name: Option<String>,
    /// Which set of device-specific push rules the pusher runs.
    profile_tag: Option<String>,
    /// The preferred language of notifications; required unless deleting.
    lang: Option<String>,
    /// Data for the pusher implementation; required unless deleting.
    data: Option<Value>,
    /// Whether to keep other accounts' pushers with this app id and pushkey.
    #[serde(default)]
    append: bool,
}

/// `GET /pushers`: the caller's pushers in spec format.
async fn list_pushers(
    State(state): State<AppState>,
    caller: MatrixUser,
) -> Result<Json<Value>, MatrixError> {
    let pushers = matrix_pusher::list_for_user(&state.db, caller.user.id).await?;
    let listed: Vec<Value> = pushers.iter().map(pusher_json).collect();
    Ok(Json(json!({ "pushers": listed })))
}

/// `POST /pushers/set`: creates, updates or (for `kind: null`) deletes a pusher.
async fn set_pusher(
    State(state): State<AppState>,
    caller: MatrixUser,
    MatrixJson(body): MatrixJson<SetPusher>,
) -> Result<Json<Value>, MatrixError> {
    let Some(kind) = body.kind.as_deref() else {
        matrix_pusher::delete(&state.db, caller.user.id, &body.app_id, &body.pushkey)
            .await
            .map(drop)?;
        return Ok(Json(json!({})));
    };
    let pusher = validated(&body, kind, caller.require_device()?.as_str())?;
    matrix_pusher::set(&state.db, caller.user.id, &pusher, body.append).await?;
    Ok(Json(json!({})))
}

/// The pusher `body` asks for, once every field has passed its check.
fn validated<'a>(
    body: &'a SetPusher,
    kind: &'a str,
    device_id: &'a str,
) -> Result<NewPusher<'a>, MatrixError> {
    if kind != KIND_HTTP && kind != KIND_EMAIL {
        return Err(MatrixError::invalid_param(
            "Unsupported pusher kind; use \"http\" or \"email\"",
        ));
    }
    if body.app_id.is_empty() || body.app_id.chars().count() > MAX_APP_ID_CHARS {
        return Err(MatrixError::invalid_param(
            "app_id must be 1 to 64 characters",
        ));
    }
    if body.pushkey.is_empty() || body.pushkey.len() > MAX_PUSHKEY_BYTES {
        return Err(MatrixError::invalid_param("pushkey must be 1 to 512 bytes"));
    }
    let data = body.data.as_ref().ok_or_else(|| missing("data"))?;
    if !data.is_object() {
        return Err(MatrixError::invalid_param("data must be an object"));
    }
    if kind == KIND_HTTP {
        check_gateway_url(data)?;
    }
    Ok(NewPusher {
        app_id: &body.app_id,
        pushkey: &body.pushkey,
        kind,
        app_display_name: body
            .app_display_name
            .as_deref()
            .ok_or_else(|| missing("app_display_name"))?,
        device_display_name: body
            .device_display_name
            .as_deref()
            .ok_or_else(|| missing("device_display_name"))?,
        profile_tag: body.profile_tag.as_deref(),
        lang: body.lang.as_deref().ok_or_else(|| missing("lang"))?,
        data,
        device_id,
    })
}

/// The 400 `M_MISSING_PARAM` for the absent field `name`.
fn missing(name: &str) -> MatrixError {
    MatrixError::missing_param(&format!("Missing parameter: {name}"))
}

/// Checks that an `http` pusher's `data.url` is an HTTPS push gateway URL.
fn check_gateway_url(data: &Value) -> Result<(), MatrixError> {
    let valid = data
        .get("url")
        .and_then(Value::as_str)
        .and_then(|raw| Url::parse(raw).ok())
        .is_some_and(|url| {
            url.scheme() == "https"
                && url.host_str().is_some()
                && url.path().ends_with(GATEWAY_PATH_SUFFIX)
        });
    if valid {
        Ok(())
    } else {
        Err(MatrixError::invalid_param(
            "data.url must be an https URL ending in /_matrix/push/v1/notify",
        ))
    }
}

/// `pusher` in the spec's response shape.
fn pusher_json(pusher: &MatrixPusher) -> Value {
    let mut fields = vec![
        ("pushkey", Value::from(pusher.pushkey.as_str())),
        ("kind", Value::from(pusher.kind.as_str())),
        ("app_id", Value::from(pusher.app_id.as_str())),
        (
            "app_display_name",
            Value::from(pusher.app_display_name.as_str()),
        ),
        (
            "device_display_name",
            Value::from(pusher.device_display_name.as_str()),
        ),
        ("lang", Value::from(pusher.lang.as_str())),
        ("data", pusher.data.clone()),
    ];
    if let Some(tag) = &pusher.profile_tag {
        fields.push(("profile_tag", Value::from(tag.as_str())));
    }
    Value::Object(
        fields
            .into_iter()
            .map(|(key, value)| (key.to_owned(), value))
            .collect(),
    )
}

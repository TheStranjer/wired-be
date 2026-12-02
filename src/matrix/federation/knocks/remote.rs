//! Knocking on a room on other servers: `make_knock`, then `send_knock`.
//!
//! [`knock_remote`] is what the client knock endpoint calls for a room this
//! server is not in. It tries the candidate servers in order (see
//! [`candidate_servers`]) until one takes the knock:
//!
//! 1. `GET /v1/make_knock/{room}/{user}?ver=7&...&ver=12` gives a template
//!    of the knock and the room's version. Only the versions with knocking
//!    (7 and later) are offered, and a template of any other is refused;
//! 2. the template is filled in (origin, timestamp, the user's display name,
//!    avatar and reason), hashed, signed and named;
//! 3. `PUT /v1/send_knock/{room}/{event}` sends it. The answer's
//!    `knock_room_state` is the room's stripped state.
//!
//! The knock is stored as an outlier: this server has no state of the room to
//! place it in. The user's membership becomes `knock` and the stripped state
//! is kept in `matrix_knock_room_state`, with the server that took the knock,
//! for `/sync` and for rescinding the knock later.
//!
//! A server that is down, answers with an error or sends unusable data is
//! skipped. A refusal (403) or a room version this server does not run ends
//! the attempt for all servers, since the others would say the same. When no
//! server took the knock the user is told 404 `M_NOT_FOUND`.
//!
//! Spec: Server-Server API, "Knocking upon a room". Reference: Synapse
//! `FederationHandler.do_knock`.

use serde_json::{Map, Value, json};
use tracing::warn;

use crate::{
    error::{AppError, AppResult},
    matrix::{
        error::MatrixError,
        events::{builder::Pdu, client_format::to_stripped_state},
        federation::{
            client::FederationError, fetch::encode, leaves::remote::sign_leave,
            remote_join::candidate_servers,
        },
        room_version::SupportedRoomVersion,
        signing::to_canonical_object,
        state_handle::MatrixState,
        sync::notifier::Wakeup,
    },
    models::{
        matrix_event::{self, NewMatrixEvent},
        matrix_knock_room_state::{self, RemoteKnock},
        matrix_room_state::{StateChange, apply_current_state_delta},
    },
    state::AppState,
};

#[cfg(test)]
mod tests;

/// The path of the federation API's `v1` endpoints.
const V1: &str = "/_matrix/federation/v1";
/// The `m.room.member` event type.
const MEMBER: &str = "m.room.member";
/// The membership of a knock.
const KNOCK: &str = "knock";
/// The version of a room whose server names none, as the spec has it.
const DEFAULT_VERSION: &str = "1";

/// A local user's wish to knock on a room this server is not in.
#[derive(Clone, Debug)]
pub struct KnockRequest {
    /// The local user who knocks.
    pub user_id: String,
    /// The room.
    pub room_id: String,
    /// The servers the client named (`via`, `server_name`), in order.
    pub via: Vec<String>,
    /// The server of the alias the client knocked by, if it used one.
    pub alias_server: Option<String>,
    /// The content of the knock event: display name, avatar, reason.
    pub content: Map<String, Value>,
}

/// Why one server did not take a knock.
#[derive(Debug)]
enum Failure {
    /// This server gave nothing usable; the next one may. The reason.
    Next(String),
    /// The knock cannot work through any server: what the client is told.
    Final(Box<MatrixError>),
}

impl From<MatrixError> for Failure {
    fn from(error: MatrixError) -> Self {
        Self::Final(Box::new(error))
    }
}

impl From<FederationError> for Failure {
    fn from(error: FederationError) -> Self {
        if let FederationError::Remote {
            status,
            errcode,
            error: message,
        } = &error
        {
            if *status == 403 {
                return Self::Final(Box::new(MatrixError::forbidden(message)));
            }
            if errcode == "M_INCOMPATIBLE_ROOM_VERSION" {
                return Self::Final(Box::new(MatrixError::unsupported_room_version(
                    "The room's version is not supported by this server",
                )));
            }
            return Self::Next(format!("answered {status} {errcode}"));
        }
        Self::Next(error.kind().to_owned())
    }
}

/// The text field `name` of `event`.
fn text<'e>(event: &'e Map<String, Value>, name: &str) -> Option<&'e str> {
    event.get(name).and_then(Value::as_str)
}

/// Checks that `event` is the knock of the user on the room that was asked for.
///
/// The spec has the knocking server discard a template whose `room_id`
/// differs, whose `sender` and `state_key` are not the user, which is not an
/// `m.room.member` event or whose membership is not `knock`.
fn check_template(event: &Map<String, Value>, knock: &KnockRequest) -> Result<(), Failure> {
    let membership = event
        .get("content")
        .and_then(|content| content.get("membership"))
        .and_then(Value::as_str);
    let valid = text(event, "type") == Some(MEMBER)
        && text(event, "sender") == Some(knock.user_id.as_str())
        && text(event, "state_key") == Some(knock.user_id.as_str())
        && membership == Some(KNOCK)
        && text(event, "room_id").is_none_or(|id| id == knock.room_id);
    if valid {
        Ok(())
    } else {
        Err(Failure::Next(
            "the template is not a knock of the user on the room".to_owned(),
        ))
    }
}

/// Fills in the template: the room, origin, time and content of the knock.
///
/// What the resident server put in the content stays; the user's fields go
/// over it and the membership is `knock`.
fn fill(
    template: &Map<String, Value>,
    knock: &KnockRequest,
    origin: &str,
    now_ms: i64,
) -> Map<String, Value> {
    let mut content = template
        .get("content")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    content.extend(
        knock
            .content
            .iter()
            .map(|(key, value)| (key.clone(), value.clone())),
    );
    content.extend([("membership".to_owned(), Value::from(KNOCK))]);
    let mut event = template.clone();
    event.extend([
        ("room_id".to_owned(), json!(knock.room_id)),
        ("origin".to_owned(), json!(origin)),
        ("origin_server_ts".to_owned(), json!(now_ms)),
        ("content".to_owned(), Value::Object(content)),
    ]);
    event
}

/// Whether rooms of `version` can be knocked on: the auth rules of 7 and later.
fn allows_knocking(version: SupportedRoomVersion) -> bool {
    version
        .rules()
        .is_ok_and(|rules| rules.authorization.knocking)
}

/// The version the resident server named, if this server runs it and its rooms take knocks.
///
/// A room without a version is version 1, as the spec has it.
fn knock_version(answer: &Value) -> Result<SupportedRoomVersion, Failure> {
    let version = SupportedRoomVersion::parse(
        answer
            .get("room_version")
            .and_then(Value::as_str)
            .unwrap_or(DEFAULT_VERSION),
    )?;
    if allows_knocking(version) {
        Ok(version)
    } else {
        Err(Failure::from(MatrixError::unsupported_room_version(
            &format!(
                "Room version {} does not support knocking",
                version.as_str()
            ),
        )))
    }
}

/// Asks `server` for a template of the knock, then fills it in, signs it and names it.
///
/// The versions this server runs whose rooms take knocks are offered as `ver`.
async fn make_knock(
    matrix: &MatrixState,
    server: &str,
    knock: &KnockRequest,
) -> Result<Pdu, Failure> {
    let versions: Vec<String> = SupportedRoomVersion::ALL
        .into_iter()
        .filter(|version| allows_knocking(*version))
        .map(|version| format!("ver={}", version.as_str()))
        .collect();
    let path = format!(
        "{V1}/make_knock/{}/{}?{}",
        encode(&knock.room_id),
        encode(&knock.user_id),
        versions.join("&")
    );
    let answer = matrix.federation.get_json(server, &path).await?;
    let version = knock_version(&answer)?;
    let template = answer
        .get("event")
        .and_then(Value::as_object)
        .ok_or_else(|| Failure::Next("the answer has no event".to_owned()))?;
    check_template(template, knock)?;
    let event = fill(
        template,
        knock,
        &matrix.signing_key.server_name,
        matrix.federation.now_ms(),
    );
    sign_leave(&matrix.signing_key, version, event)
        .map_err(|error| Failure::Next(error.to_string()))
}

/// Sends the signed knock to `server` and returns the stripped state it answers with.
///
/// The answer's `knock_room_state` events are cut down to `type`,
/// `state_key`, `sender` and `content`.
async fn send_knock(
    matrix: &MatrixState,
    server: &str,
    event: &Pdu,
) -> Result<Vec<Value>, Failure> {
    let path = format!(
        "{V1}/send_knock/{}/{}",
        encode(&event.room_id),
        encode(&event.event_id)
    );
    let body = serde_json::to_value(&event.json)
        .map_err(|error| Failure::Next(format!("the knock is not JSON: {error}")))?;
    let answer = matrix.federation.put_json(server, &path, &body).await?;
    let events = answer
        .get("knock_room_state")
        .and_then(Value::as_array)
        .ok_or_else(|| Failure::Next("the answer has no knock_room_state".to_owned()))?;
    Ok(events
        .iter()
        .filter_map(|item| to_canonical_object(item).ok())
        .map(|item| to_stripped_state(&item))
        .collect())
}

/// A knock a server took, to be stored.
struct Taken<'a> {
    /// The knock event, with this server's signature.
    pdu: &'a Pdu,
    /// The knocking local user.
    user_id: &'a str,
    /// The server that took the knock.
    server: &'a str,
    /// The stripped state the server answered with.
    room_state: Vec<Value>,
}

/// Stores the knock as an outlier, makes it the user's membership and keeps its stripped state.
///
/// The three writes commit together. The user's waiting `/sync` is woken
/// once they have.
async fn record(state: &AppState, matrix: &MatrixState, taken: Taken<'_>) -> AppResult<()> {
    let pdu = taken.pdu;
    let event_json = serde_json::to_value(&pdu.json)
        .map_err(|err| AppError::Internal(format!("the knock is not JSON: {err}")))?;
    let mut tx = state.db.begin().await?;
    let new = NewMatrixEvent {
        event_id: &pdu.event_id,
        room_id: &pdu.room_id,
        kind: MEMBER,
        state_key: Some(taken.user_id),
        sender: taken.user_id,
        origin_server_ts: event_json
            .get("origin_server_ts")
            .and_then(Value::as_i64)
            .unwrap_or_default(),
        depth: pdu.depth,
        topological_ordering: pdu.depth,
        json: &event_json,
        outlier: true,
        rejected_reason: None,
        soft_failed: false,
        prev_events: &pdu.prev_events,
        auth_events: &pdu.auth_events,
    };
    let _stored = matrix_event::insert(&mut tx, &new).await?;
    let slot = StateChange {
        kind: MEMBER,
        state_key: taken.user_id,
        event_id: Some(&pdu.event_id),
    };
    apply_current_state_delta(&mut tx, &pdu.room_id, &[slot]).await?;
    let stub = RemoteKnock {
        room_id: pdu.room_id.clone(),
        user_id: taken.user_id.to_owned(),
        event_id: pdu.event_id.clone(),
        server: taken.server.to_owned(),
        knock_room_state: Value::Array(taken.room_state),
    };
    matrix_knock_room_state::upsert(&mut *tx, &stub).await?;
    tx.commit().await?;
    matrix.notifier.notify(Wakeup {
        users: vec![taken.user_id.to_owned()],
        rooms: Vec::new(),
    });
    Ok(())
}

/// The knock through `server`: ask, sign, send and store.
async fn attempt_server(
    state: &AppState,
    matrix: &MatrixState,
    knock: &KnockRequest,
    server: &str,
) -> Result<(), Failure> {
    let event = make_knock(matrix, server, knock).await?;
    let room_state = send_knock(matrix, server, &event).await?;
    let taken = Taken {
        pdu: &event,
        user_id: &knock.user_id,
        server,
        room_state,
    };
    record(state, matrix, taken)
        .await
        .map_err(|error| Failure::Final(Box::new(MatrixError::from(error))))
}

/// The 404 for a room no server could knock on.
fn not_found(room_id: &str) -> MatrixError {
    MatrixError::not_found(&format!("Could not knock on {room_id} through any server"))
}

/// Tries each candidate server in turn until one takes the knock.
async fn run(state: &AppState, knock: &KnockRequest) -> Result<String, MatrixError> {
    let matrix = state
        .matrix
        .as_deref()
        .ok_or_else(|| MatrixError::unknown("Matrix is not enabled"))?;
    let servers = candidate_servers(
        &knock.room_id,
        &knock.via,
        knock.alias_server.as_deref(),
        &matrix.signing_key.server_name,
    );
    for server in servers {
        match attempt_server(state, matrix, knock, &server).await {
            Ok(()) => return Ok(knock.room_id.clone()),
            Err(Failure::Final(error)) => return Err(*error),
            Err(Failure::Next(reason)) => warn!(
                room_id = %knock.room_id,
                server = %server,
                reason = %reason,
                "a server could not take the knock"
            ),
        }
    }
    Err(not_found(&knock.room_id))
}

/// Knocks `knock.user_id` on `knock.room_id` through the servers that have the room.
///
/// Returns the room ID once a server took the knock. The work runs as a task
/// of its own, so a client that goes away does not leave a knock half stored.
///
/// # Errors
///
/// 404 `M_NOT_FOUND` when no server could take the knock (or federation is
/// off), 403 `M_FORBIDDEN` when a server refused it, 400
/// `M_UNSUPPORTED_ROOM_VERSION` for a room of a version this server does not
/// run, 500 `M_UNKNOWN` when the knock could not be stored.
pub async fn knock_remote(state: &AppState, knock: KnockRequest) -> Result<String, MatrixError> {
    if !state.config.matrix.federation.get() {
        return Err(not_found(&knock.room_id));
    }
    let worker = state.clone();
    let job = tokio::spawn(async move { Box::pin(run(&worker, &knock)).await });
    match job.await {
        Ok(outcome) => outcome,
        Err(failure) => {
            warn!(error = %failure, "the remote knock job did not finish");
            Err(MatrixError::unknown("The knock failed unexpectedly"))
        }
    }
}

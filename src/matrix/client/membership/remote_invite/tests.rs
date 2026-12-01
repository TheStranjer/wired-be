//! Tests of inviting a user on another server, against a mock invitee server.
//!
//! The mock speaks plain HTTP on loopback; its server name is
//! `127.0.0.1:<port>`, which the resolver takes without DNS, and its signing
//! key is trusted in the key ring of the test state.

use std::sync::{Arc, Mutex};

use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::put,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::net::TcpListener;

use super::super::tests::{act, assert_forbidden, make_room, member_content, membership, signed};
use crate::{
    config::Toggle,
    matrix::{
        media::test_rig::{key_of, trust, with_matrix},
        room_version::SupportedRoomVersion,
        signing::{hash_and_sign_event, to_canonical_object},
        signing_key::ServerSigningKey,
    },
    models::matrix_room_state,
    state::AppState,
    test_support::app_state_with,
};

/// What the mock does with an invite.
#[derive(Clone, Debug)]
pub(in crate::matrix::client) enum Behaviour {
    /// Signs the event as it came and returns it.
    Countersign,
    /// Changes the content, signs and returns it.
    Alter,
    /// Returns the event as it came, without its signature.
    LeaveUnsigned,
    /// Answers with this status and body.
    Refuse(u16, Value),
}

/// One invite the mock received.
#[derive(Clone, Debug)]
pub(in crate::matrix::client) struct Seen {
    /// The room of the path.
    pub(in crate::matrix::client) room_id: String,
    /// The event ID of the path.
    pub(in crate::matrix::client) event_id: String,
    /// The request body.
    pub(in crate::matrix::client) body: Value,
}

/// A mock invitee server.
#[derive(Debug)]
pub(in crate::matrix::client) struct Mock {
    /// The key it countersigns with.
    key: ServerSigningKey,
    /// What it does now.
    behaviour: Mutex<Behaviour>,
    /// Every invite received, in order.
    log: Mutex<Vec<Seen>>,
}

impl Mock {
    /// Every invite received so far.
    pub(in crate::matrix::client) fn seen(&self) -> Vec<Seen> {
        self.log.lock().expect("the log lock").clone()
    }

    /// The event of `body`, with `alter`ations, signed by the mock.
    fn countersigned(&self, body: &Value, alter: bool) -> Value {
        let mut event = body["event"].clone();
        if alter {
            event["content"]["displayname"] = json!("Mallory");
        }
        let mut object = to_canonical_object(&event).expect("a canonical event");
        let version =
            SupportedRoomVersion::parse(body["room_version"].as_str().expect("a version"))
                .expect("a known version");
        hash_and_sign_event(
            &self.key.server_name,
            &self.key.keypair,
            &mut object,
            &version.room_version_id(),
        )
        .expect("the event signs");
        serde_json::to_value(&object).expect("JSON")
    }
}

/// Records the invite and answers as the mock's behaviour says.
async fn answer(
    State(mock): State<Arc<Mock>>,
    Path((room_id, event_id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    mock.log.lock().expect("the log lock").push(Seen {
        room_id,
        event_id,
        body: body.clone(),
    });
    let behaviour = mock.behaviour.lock().expect("the behaviour lock").clone();
    match behaviour {
        Behaviour::Refuse(status, error) => (
            StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            Json(error),
        ),
        Behaviour::LeaveUnsigned => (StatusCode::OK, Json(json!({"event": body["event"]}))),
        Behaviour::Countersign => (
            StatusCode::OK,
            Json(json!({"event": mock.countersigned(&body, false)})),
        ),
        Behaviour::Alter => (
            StatusCode::OK,
            Json(json!({"event": mock.countersigned(&body, true)})),
        ),
    }
}

/// Starts a mock that behaves as `behaviour` says, with its key trusted; gives it and its server name.
pub(in crate::matrix::client) async fn start(
    pool: &PgPool,
    behaviour: Behaviour,
) -> (Arc<Mock>, String) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a free port");
    let destination = listener.local_addr().expect("an address").to_string();
    let key = key_of(&destination, 9);
    trust(pool, &key).await;
    let mock = Arc::new(Mock {
        key,
        behaviour: Mutex::new(behaviour),
        log: Mutex::new(Vec::new()),
    });
    let app = Router::new()
        .route(
            "/_matrix/federation/v2/invite/{room_id}/{event_id}",
            put(answer),
        )
        .with_state(Arc::clone(&mock));
    drop(tokio::spawn(async move {
        if let Err(err) = axum::serve(listener, app).await {
            tracing::debug!("mock invitee server stopped: {err}");
        }
    }));
    (mock, destination)
}

/// Test state with Matrix and federation on, over plain HTTP, and no rate limit.
pub(in crate::matrix::client) fn federating_state(pool: &PgPool) -> AppState {
    with_matrix(
        app_state_with(pool, |config| {
            config.rate_limit.enabled = Toggle::new(false);
            config.matrix.federation = true.into();
        }),
        pool,
    )
}

#[tokio::test]
async fn a_countersigned_invite_is_stored_and_sent_with_the_room_state() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = federating_state(db.pool());
    let alice = signed(db.pool(), &state, "ri_ok_a").await;
    let room = make_room(&state, &alice, false).await;
    let (mock, destination) = start(db.pool(), Behaviour::Countersign).await;
    let remote = format!("@far:{destination}");

    let result = act(&state, &alice, &room, "invite", &json!({"user_id": remote})).await;

    assert_eq!(result.0, StatusCode::OK, "the invite answers {}", result.1);
    assert_eq!(
        membership(&state, &room, &remote).await.as_deref(),
        Some("invite"),
        "the invite is stored"
    );
    let stored = matrix_room_state::current_state_event(&state.db, &room, "m.room.member", &remote)
        .await
        .expect("the state reads")
        .expect("the invite is current state");
    assert!(
        stored.json["signatures"][&destination].is_object(),
        "the stored event carries the invitee server's signature: {}",
        stored.json
    );
    assert!(
        stored.json["signatures"][&state.config.matrix.server_name].is_object(),
        "and this server's"
    );
    let seen = mock.seen();
    assert_eq!(seen.len(), 1, "the mock got one invite");
    let request = seen.first().expect("one request");
    assert_eq!(request.room_id, room, "the room is in the path");
    assert_eq!(
        request.event_id, stored.event_id,
        "the event ID is in the path"
    );
    assert!(
        request.body["room_version"].is_string(),
        "the version is sent"
    );
    assert_eq!(
        request.body["event"]["state_key"], remote,
        "the invite event is sent"
    );
    let types: Vec<&str> = request.body["invite_room_state"]
        .as_array()
        .expect("a state list")
        .iter()
        .filter_map(|event| event["type"].as_str())
        .collect();
    assert!(
        types.contains(&"m.room.create"),
        "the create event: {types:?}"
    );
    assert!(
        types.contains(&"m.room.join_rules"),
        "the join rules: {types:?}"
    );
    assert!(
        types
            .iter()
            .all(|kind| *kind != "m.room.member" && *kind != "m.room.power_levels"),
        "nothing beyond the stripped types: {types:?}"
    );
}

#[tokio::test]
async fn an_event_the_remote_altered_is_refused_and_not_stored() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = federating_state(db.pool());
    let alice = signed(db.pool(), &state, "ri_alt_a").await;
    let room = make_room(&state, &alice, false).await;
    let (mock, destination) = start(db.pool(), Behaviour::Alter).await;
    let remote = format!("@far:{destination}");

    let result = act(&state, &alice, &room, "invite", &json!({"user_id": remote})).await;

    assert_eq!(
        result.0,
        StatusCode::INTERNAL_SERVER_ERROR,
        "status of {}",
        result.1
    );
    assert_eq!(result.1["errcode"], "M_UNKNOWN", "errcode of {}", result.1);
    assert_eq!(mock.seen().len(), 1, "the invite was sent");
    assert_eq!(
        membership(&state, &room, &remote).await,
        None,
        "nothing is stored"
    );
}

#[tokio::test]
async fn an_answer_without_the_remote_signature_is_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = federating_state(db.pool());
    let alice = signed(db.pool(), &state, "ri_uns_a").await;
    let room = make_room(&state, &alice, false).await;
    let (_mock, destination) = start(db.pool(), Behaviour::LeaveUnsigned).await;
    let remote = format!("@far:{destination}");

    let result = act(&state, &alice, &room, "invite", &json!({"user_id": remote})).await;

    assert_eq!(result.1["errcode"], "M_UNKNOWN", "errcode of {}", result.1);
    assert_eq!(
        membership(&state, &room, &remote).await,
        None,
        "nothing is stored"
    );
}

#[tokio::test]
async fn a_remote_403_is_passed_through_and_nothing_is_stored() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = federating_state(db.pool());
    let alice = signed(db.pool(), &state, "ri_403_a").await;
    let room = make_room(&state, &alice, false).await;
    let refusal = json!({"errcode": "M_FORBIDDEN", "error": "No invites from strangers"});
    let (_mock, destination) = start(db.pool(), Behaviour::Refuse(403, refusal)).await;
    let remote = format!("@far:{destination}");

    let result = act(&state, &alice, &room, "invite", &json!({"user_id": remote})).await;

    assert_forbidden(&result);
    assert_eq!(
        result.1["error"], "No invites from strangers",
        "the remote reason is passed on"
    );
    assert_eq!(
        membership(&state, &room, &remote).await,
        None,
        "nothing is stored"
    );
}

#[tokio::test]
async fn an_unreachable_server_is_could_not_reach() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = federating_state(db.pool());
    let alice = signed(db.pool(), &state, "ri_down_a").await;
    let room = make_room(&state, &alice, false).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a free port");
    let destination = listener.local_addr().expect("an address").to_string();
    drop(listener);
    let remote = format!("@far:{destination}");

    let result = act(&state, &alice, &room, "invite", &json!({"user_id": remote})).await;

    assert_eq!(
        result.0,
        StatusCode::INTERNAL_SERVER_ERROR,
        "status of {}",
        result.1
    );
    assert_eq!(result.1["errcode"], "M_UNKNOWN", "errcode of {}", result.1);
    assert_eq!(
        result.1["error"],
        format!("could not reach {destination}"),
        "the message names the server"
    );
    assert_eq!(
        membership(&state, &room, &remote).await,
        None,
        "nothing is stored"
    );
}

#[tokio::test]
async fn an_invite_the_sender_may_not_send_never_reaches_the_remote() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = federating_state(db.pool());
    let alice = signed(db.pool(), &state, "ri_auth_a").await;
    let stranger = signed(db.pool(), &state, "ri_auth_s").await;
    let room = make_room(&state, &alice, false).await;
    let (mock, destination) = start(db.pool(), Behaviour::Countersign).await;
    let remote = format!("@far:{destination}");

    let result = act(
        &state,
        &stranger,
        &room,
        "invite",
        &json!({"user_id": remote}),
    )
    .await;

    assert_forbidden(&result);
    assert!(mock.seen().is_empty(), "the remote server was not asked");
    assert_eq!(
        membership(&state, &room, &remote).await,
        None,
        "nothing is stored"
    );
}

#[tokio::test]
async fn a_local_invite_is_stored_without_asking_anyone() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = federating_state(db.pool());
    let alice = signed(db.pool(), &state, "ri_loc_a").await;
    let bob = signed(db.pool(), &state, "ri_loc_b").await;
    let room = make_room(&state, &alice, false).await;
    let (mock, _destination) = start(db.pool(), Behaviour::Countersign).await;

    let result = act(
        &state,
        &alice,
        &room,
        "invite",
        &json!({"user_id": bob.user_id}),
    )
    .await;

    assert_eq!(result.0, StatusCode::OK, "the invite answers {}", result.1);
    assert_eq!(
        membership(&state, &room, &bob.user_id).await.as_deref(),
        Some("invite"),
        "the invite is stored"
    );
    let content = member_content(&state, &room, &bob.user_id).await;
    assert_eq!(
        content["membership"], "invite",
        "an ordinary invite: {content}"
    );
    assert!(mock.seen().is_empty(), "no server was asked");
}

//! Tests of our own join of a restricted room, which a remote user authorises.
//!
//! The resident server vouches for the user named in
//! `join_authorised_via_users_server`. With the members left out, that user's
//! join is in the auth chain only, so our join is checked against its own
//! `auth_events`. With the full state it is checked against the state.

use std::sync::Arc;

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header::AUTHORIZATION},
};
use http_body_util::BodyExt as _;
use serde_json::{Value, json};
use tower::ServiceExt as _;

use super::{
    count, join,
    support::{ALICE, CAROL, FakeRoom, Mock, REMOTE, ROOM, Rig, Spec, id_of, rig, signed},
};
use crate::{
    matrix::{client::sync::router, federation::partial_state::KIND_RESYNC},
    models::{
        matrix_account, matrix_device, matrix_partial_state, matrix_room_state,
        oauth_app::{NewOauthApp, create as create_app},
        oauth_token::{NewToken, create_token},
    },
    test_fixtures::local_user,
};

/// A rig whose room has the join rule `restricted`.
async fn restricted_rig() -> Rig {
    let mut rig = rig().await;
    rig.room = FakeRoom::with_join_rule("restricted");
    rig
}

/// Carol's join, which the founder authorised: Carol may authorise others.
fn authoriser(room: &FakeRoom) -> Value {
    let mut auth = room.join_auth();
    auth.push(id_of(&room.founder));
    signed(
        &Spec {
            kind: "m.room.member",
            state_key: CAROL,
            sender: CAROL,
            content: json!({"membership": "join", "join_authorised_via_users_server": ALICE}),
            depth: 5,
            prev: &[id_of(&room.rules)],
            auth: &auth,
        },
        &room.key,
    )
}

/// A mock that serves `answer`, with a template that has `carol` authorise the join.
async fn serving(rig: &Rig, carol: &Value, answer: Value) -> Arc<Mock> {
    let mock = rig.serving(answer).await;
    let mut auth = rig.room.join_auth();
    auth.push(id_of(carol));
    let mut template = rig.room.template(&rig.user());
    template["event"]["auth_events"] = json!(auth);
    template["event"]["content"] =
        json!({"membership": "join", "join_authorised_via_users_server": CAROL});
    mock.answer_make_join(200, template);
    mock
}

/// The room's state and auth chain with `extra` added to the chain.
fn chain_with(room: &FakeRoom, extra: &Value) -> Vec<Value> {
    let mut chain = room.chain();
    chain.push(extra.clone());
    chain
}

/// A partial answer whose state lacks every member but the founder, with `chain` as the auth chain.
fn partial(room: &FakeRoom, chain: &[Value]) -> Value {
    let mut answer = room.partial_answer(&[REMOTE]);
    answer["auth_chain"] = json!(chain);
    answer
}

/// Whether the rig's user has a `join` membership row.
async fn is_joined(rig: &Rig) -> bool {
    matrix_room_state::is_joined(rig.db.pool(), ROOM, &rig.user())
        .await
        .expect("reads")
}

/// How many resyncs are queued.
async fn resyncs(rig: &Rig) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM jobs WHERE kind = $1")
        .bind(KIND_RESYNC)
        .fetch_one(rig.db.pool())
        .await
        .expect("the jobs count")
}

/// A token of a new account for the rig's user, bound to a device.
async fn token(rig: &Rig) -> String {
    let pool = rig.db.pool();
    let account = local_user(pool, "bob").await;
    let wrote = matrix_account::insert_new(pool, account.id, "bob")
        .await
        .expect("the Matrix account inserts");
    assert!(wrote, "the Matrix account was written");
    let app = create_app(
        pool,
        &NewOauthApp {
            client_name: "matrix-client".to_owned(),
            redirect_uris: "https://client.example/callback".to_owned(),
            scopes: "read".to_owned(),
            website: None,
            user_id: None,
        },
    )
    .await
    .expect("the app inserts");
    let token = create_token(
        pool,
        &NewToken {
            user_id: Some(account.id),
            app_id: app.id,
            scopes: "read".to_owned(),
            ttl: None,
        },
    )
    .await
    .expect("the token inserts");
    let _device = matrix_device::upsert(pool, account.id, "DEVICE1", None)
        .await
        .expect("the device inserts");
    let bound = matrix_device::bind_token(pool, account.id, "DEVICE1", token.id)
        .await
        .expect("the token binds");
    assert!(bound, "the token was bound");
    token.token
}

/// The initial `/sync` of the rig's user.
async fn initial_sync(rig: &Rig) -> Value {
    let token = token(rig).await;
    let app = Router::new()
        .nest("/_matrix/client", router())
        .with_state(rig.state.clone());
    let request = Request::get("/_matrix/client/v3/sync")
        .header(AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .expect("the request is valid");
    let response = app.oneshot(request).await.expect("the router answers");
    assert_eq!(response.status(), StatusCode::OK, "the sync works");
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("the body collects")
        .to_bytes();
    serde_json::from_slice(&bytes).expect("the body is JSON")
}

#[tokio::test]
async fn a_partial_join_is_authorised_by_a_member_only_the_auth_chain_has() {
    let rig = restricted_rig().await;
    let carol = authoriser(&rig.room);
    let answer = partial(&rig.room, &chain_with(&rig.room, &carol));
    let mock = serving(&rig, &carol, answer).await;

    let joined = join(&rig, &[&mock.destination]).await.expect("the join");

    assert_eq!(joined, ROOM, "joined");
    assert!(is_joined(&rig).await, "the user has a join row");
    assert!(
        matrix_partial_state::is_partial(rig.db.pool(), ROOM)
            .await
            .expect("reads"),
        "the state is partial"
    );
    assert_eq!(resyncs(&rig).await, 1, "the resync is queued");
    let synced = initial_sync(&rig).await;
    assert!(
        synced["rooms"]["join"].get(ROOM).is_some(),
        "the sync shows the room: {synced}"
    );
}

#[tokio::test]
async fn a_partial_join_without_the_authorising_member_in_the_chain_is_refused() {
    let rig = restricted_rig().await;
    let carol = authoriser(&rig.room);
    let answer = partial(&rig.room, &rig.room.chain());
    let mock = serving(&rig, &carol, answer).await;

    let error = join(&rig, &[&mock.destination])
        .await
        .expect_err("nothing shows the authorising user joined");

    assert_eq!(error.status.as_u16(), 403, "status");
    assert_eq!(error.errcode, "M_FORBIDDEN", "errcode");
    assert_eq!(count(&rig, "matrix_rooms").await, 0, "the room is not kept");
    assert!(!is_joined(&rig).await, "the user is not in");
    assert_eq!(resyncs(&rig).await, 0, "no resync");
}

#[tokio::test]
async fn a_full_join_is_authorised_against_the_returned_state() {
    let rig = restricted_rig().await;
    let carol = authoriser(&rig.room);
    let chain = chain_with(&rig.room, &carol);
    let answer = FakeRoom::answer(&rig.room.state(), &chain);
    let mock = serving(&rig, &carol, answer).await;

    let error = join(&rig, &[&mock.destination])
        .await
        .expect_err("the state lacks the authorising user, whatever the chain has");

    assert_eq!(error.errcode, "M_FORBIDDEN", "errcode");
    assert_eq!(count(&rig, "matrix_rooms").await, 0, "the room is not kept");
}

#[tokio::test]
async fn a_full_join_whose_state_has_the_authorising_member_is_accepted() {
    let rig = restricted_rig().await;
    let carol = authoriser(&rig.room);
    let mut state = rig.room.state();
    state.push(carol.clone());
    let answer = FakeRoom::answer(&state, &rig.room.chain());
    let mock = serving(&rig, &carol, answer).await;

    let joined = join(&rig, &[&mock.destination]).await.expect("the join");

    assert_eq!(joined, ROOM, "joined");
    assert!(is_joined(&rig).await, "the user has a join row");
    assert_eq!(resyncs(&rig).await, 0, "no resync");
}

//! Tests of the alias endpoints, through the whole client router.

use axum::{
    body::Body,
    http::{
        Request, StatusCode,
        header::{AUTHORIZATION, CONTENT_TYPE},
    },
};
use http_body_util::BodyExt as _;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt as _;

use crate::{
    config::{Config, Toggle},
    matrix::{
        ephemeral::fixtures::{Signed, join, signed},
        federation::fetch::encode,
        media::test_rig::with_matrix,
    },
    models::{
        matrix_account, matrix_room_state,
        user::admin::{Role, set_role},
    },
    state::AppState,
    test_support::app_state_with,
};

/// A server that sorts before any real one, whose member is in the room.
const REMOTE_SERVER: &str = "000.remote.test";

/// Test state with Matrix on and the rate limiter off.
pub(super) fn quiet_state(pool: &PgPool) -> AppState {
    with_matrix(
        app_state_with(pool, |config: &mut Config| {
            config.rate_limit.enabled = Toggle::new(false);
        }),
        pool,
    )
}

/// Sends one request through the client router, reporting status and JSON body.
pub(super) async fn call(
    state: &AppState,
    method: &str,
    uri: &str,
    who: Option<&Signed>,
    body: Option<&Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(user) = who {
        builder = builder.header(AUTHORIZATION, format!("Bearer {}", user.token));
    }
    if body.is_some() {
        builder = builder.header(CONTENT_TYPE, "application/json");
    }
    let payload = body.map_or_else(Body::empty, |json| Body::from(json.to_string()));
    let response = crate::matrix::client::router(state)
        .with_state(state.clone())
        .oneshot(builder.body(payload).expect("a request"))
        .await
        .expect("the router answers");
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("the body reads")
        .to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// The alias `#local:server` of this server.
fn alias_of(state: &AppState, local: &str) -> String {
    format!("#{local}:{}", state.config.matrix.server_name)
}

/// The path of the alias `local` on this server.
fn alias_uri(state: &AppState, local: &str) -> String {
    format!(
        "/v3/directory/room/%23{local}%3A{}",
        state.config.matrix.server_name
    )
}

/// A room made by `who` through `createRoom`.
pub(super) async fn make_room(state: &AppState, who: &Signed, body: &Value) -> String {
    let (status, answer) = call(state, "POST", "/v3/createRoom", Some(who), Some(body)).await;
    assert_eq!(status, StatusCode::OK, "createRoom answers: {answer}");
    answer["room_id"]
        .as_str()
        .expect("the answer has a room_id")
        .to_owned()
}

/// `PUT`s the alias `local` for `room` as `who`.
async fn put_alias(state: &AppState, who: &Signed, local: &str, room: &str) -> (StatusCode, Value) {
    call(
        state,
        "PUT",
        &alias_uri(state, local),
        Some(who),
        Some(&json!({"room_id": room})),
    )
    .await
}

/// `PUT`s the alias `local` for `room` as `who`, which must succeed.
async fn put_ok(state: &AppState, who: &Signed, local: &str, room: &str) {
    let (status, body) = put_alias(state, who, local, room).await;
    assert_eq!(status, StatusCode::OK, "PUT {local} answers: {body}");
}

/// `DELETE`s the alias `local` as `who`.
async fn delete_alias(state: &AppState, who: &Signed, local: &str) -> (StatusCode, Value) {
    call(state, "DELETE", &alias_uri(state, local), Some(who), None).await
}

/// Resolves the alias `local` without a token.
async fn resolve(state: &AppState, local: &str) -> (StatusCode, Value) {
    call(state, "GET", &alias_uri(state, local), None, None).await
}

/// The content of the room's current canonical alias event.
async fn canonical(state: &AppState, room: &str) -> Value {
    matrix_room_state::current_state_event(&state.db, room, "m.room.canonical_alias", "")
        .await
        .expect("the state reads")
        .expect("the room has a canonical alias event")
        .json["content"]
        .clone()
}

/// Makes `nickname` a `WiredBE` admin.
pub(super) async fn make_admin(state: &AppState, nickname: &str) {
    let account = matrix_account::get_by_localpart(&state.db, nickname)
        .await
        .expect("the account reads")
        .expect("the account exists");
    set_role(&state.db, account.user_id, Role::Admin, true)
        .await
        .expect("the role is set");
}

#[tokio::test]
async fn an_alias_is_created_and_resolves() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "dir_make").await;
    let room = make_room(&state, &alice, &json!({})).await;

    let (put, put_body) = put_alias(&state, &alice, "hall", &room).await;
    let (get, got) = resolve(&state, "hall").await;

    assert_eq!((put, put_body), (StatusCode::OK, json!({})), "created");
    assert_eq!(get, StatusCode::OK, "resolved without a token");
    assert_eq!(got["room_id"], room, "the room");
    assert_eq!(
        got["servers"],
        json!([state.config.matrix.server_name]),
        "the one server"
    );
}

#[tokio::test]
async fn our_server_comes_first_in_the_servers() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "dir_servers").await;
    let room = make_room(&state, &alice, &json!({})).await;
    join(db.pool(), &room, &format!("@eve:{REMOTE_SERVER}")).await;
    put_ok(&state, &alice, "mixed", &room).await;

    let (_, got) = resolve(&state, "mixed").await;

    assert_eq!(
        got["servers"],
        json!([state.config.matrix.server_name, REMOTE_SERVER]),
        "ours, then the others"
    );
}

#[tokio::test]
async fn an_unknown_alias_is_not_found() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());

    let (status, body) = resolve(&state, "nobody").await;
    let (remote, remote_body) = call(
        &state,
        "GET",
        "/v3/directory/room/%23far%3Aremote.test",
        None,
        None,
    )
    .await;

    assert_eq!(
        (status, body["errcode"].as_str()),
        (StatusCode::NOT_FOUND, Some("M_NOT_FOUND")),
        "a local alias nobody holds"
    );
    assert_eq!(
        (remote, remote_body["errcode"].as_str()),
        (StatusCode::NOT_FOUND, Some("M_NOT_FOUND")),
        "a remote alias is unknown for now"
    );
}

#[tokio::test]
async fn a_malformed_alias_is_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());

    let (status, body) = call(&state, "GET", "/v3/directory/room/abc", None, None).await;

    assert_eq!(status, StatusCode::BAD_REQUEST, "400");
    assert_eq!(body["errcode"], "M_INVALID_PARAM", "errcode");
}

#[tokio::test]
async fn a_taken_alias_conflicts() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "dir_taken_a").await;
    let bob = signed(db.pool(), &state, "dir_taken_b").await;
    let first = make_room(&state, &alice, &json!({})).await;
    let second = make_room(&state, &bob, &json!({})).await;
    put_ok(&state, &alice, "taken", &first).await;

    let (status, body) = put_alias(&state, &bob, "taken", &second).await;

    assert_eq!(status, StatusCode::CONFLICT, "409");
    assert_eq!(body["errcode"], "M_UNKNOWN", "errcode");
    assert_eq!(body["error"], "Room alias already exists", "message");
    let (_, got) = resolve(&state, "taken").await;
    assert_eq!(got["room_id"], first, "the first claim stands");
}

#[tokio::test]
async fn a_foreign_server_alias_is_refused_on_put() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "dir_foreign").await;
    let room = make_room(&state, &alice, &json!({})).await;

    let (status, body) = call(
        &state,
        "PUT",
        "/v3/directory/room/%23hall%3Aother.test",
        Some(&alice),
        Some(&json!({"room_id": room})),
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST, "400");
    assert_eq!(body["errcode"], "M_INVALID_PARAM", "errcode");
}

#[tokio::test]
async fn a_unicode_alias_round_trips() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "dir_unicode").await;
    let room = make_room(&state, &alice, &json!({})).await;
    let local = encode("老虎Â£я🤨👉ඞ");

    let (put, put_body) = put_alias(&state, &alice, &local, &room).await;
    let (get, got) = resolve(&state, &local).await;
    let listed = call(
        &state,
        "GET",
        &format!("/v3/rooms/{}/aliases", encode(&room)),
        Some(&alice),
        None,
    )
    .await;
    let (deleted, _) = delete_alias(&state, &alice, &local).await;
    let (after, _) = resolve(&state, &local).await;

    assert_eq!((put, put_body), (StatusCode::OK, json!({})), "created");
    assert_eq!(get, StatusCode::OK, "resolved");
    assert_eq!(got["room_id"], room, "the room");
    assert_eq!(
        listed.1["aliases"],
        json!([alias_of(&state, "老虎Â£я🤨👉ඞ")]),
        "listed as written"
    );
    assert_eq!(deleted, StatusCode::OK, "deleted");
    assert_eq!(after, StatusCode::NOT_FOUND, "gone");
}

#[tokio::test]
async fn characters_that_were_once_refused_are_fine() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "dir_chars").await;
    let room = make_room(&state, &alice, &json!({})).await;

    for local in ["Upper", "sp%20ace", "a%40b"] {
        let (status, body) = put_alias(&state, &alice, local, &room).await;
        assert_eq!(status, StatusCode::OK, "{local}: {body}");
    }
}

#[tokio::test]
async fn a_nul_or_an_alias_over_the_byte_limit_is_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "dir_limits").await;
    let room = make_room(&state, &alice, &json!({})).await;
    let server_len = state.config.matrix.server_name.len();
    let fits = "x".repeat(255 - 2 - server_len);

    for local in ["nu%00ll".to_owned(), "x".repeat(300), format!("{fits}x")] {
        let (status, body) = put_alias(&state, &alice, &local, &room).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{local}: 400");
        assert_eq!(body["errcode"], "M_INVALID_PARAM", "{local}: errcode");
    }
    let (status, body) = put_alias(&state, &alice, &fits, &room).await;
    assert_eq!(status, StatusCode::OK, "255 bytes exactly: {body}");
}

#[tokio::test]
async fn create_room_takes_a_unicode_alias_name() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "dir_unicode_room").await;

    let room = make_room(&state, &alice, &json!({"room_alias_name": "老虎ඞ"})).await;
    let (status, got) = resolve(&state, &encode("老虎ඞ")).await;

    assert_eq!(status, StatusCode::OK, "resolves");
    assert_eq!(got["room_id"], room, "the room");
}

#[tokio::test]
async fn only_a_joined_user_may_make_an_alias() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "dir_join_a").await;
    let bob = signed(db.pool(), &state, "dir_join_b").await;
    let room = make_room(&state, &alice, &json!({})).await;

    let (status, body) = put_alias(&state, &bob, "intruder", &room).await;
    let (anonymous, _body) = call(
        &state,
        "PUT",
        &alias_uri(&state, "anon"),
        None,
        Some(&json!({"room_id": room})),
    )
    .await;

    assert_eq!(status, StatusCode::FORBIDDEN, "403");
    assert_eq!(body["errcode"], "M_FORBIDDEN", "errcode");
    assert_eq!(anonymous, StatusCode::UNAUTHORIZED, "a token is needed");
    assert_eq!(
        resolve(&state, "intruder").await.0,
        StatusCode::NOT_FOUND,
        "nothing was made"
    );
}

#[tokio::test]
async fn the_creator_may_delete_their_alias() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "dir_del_creator_a").await;
    let bob = signed(db.pool(), &state, "dir_del_creator_b").await;
    let room = make_room(&state, &alice, &json!({})).await;
    join(db.pool(), &room, &bob.user_id).await;
    put_ok(&state, &bob, "bobs", &room).await;

    let (status, body) = delete_alias(&state, &bob, "bobs").await;

    assert_eq!((status, body), (StatusCode::OK, json!({})), "deleted");
    assert_eq!(
        resolve(&state, "bobs").await.0,
        StatusCode::NOT_FOUND,
        "gone"
    );
}

#[tokio::test]
async fn an_admin_may_delete_any_alias() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "dir_del_admin_a").await;
    let sysop = signed(db.pool(), &state, "dir_del_admin_r").await;
    make_admin(&state, "dir_del_admin_r").await;
    let room = make_room(&state, &alice, &json!({})).await;
    put_ok(&state, &alice, "adminned", &room).await;

    let (status, _) = delete_alias(&state, &sysop, "adminned").await;

    assert_eq!(status, StatusCode::OK, "an admin outside the room deletes");
    assert_eq!(
        resolve(&state, "adminned").await.0,
        StatusCode::NOT_FOUND,
        "gone"
    );
}

#[tokio::test]
async fn a_user_with_power_over_the_canonical_alias_may_delete() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "dir_del_power_a").await;
    let carol = signed(db.pool(), &state, "dir_del_power_c").await;
    let room = make_room(
        &state,
        &alice,
        &json!({"power_level_content_override": {"users": {carol.user_id.clone(): 50}}}),
    )
    .await;
    join(db.pool(), &room, &carol.user_id).await;
    put_ok(&state, &alice, "moderated", &room).await;

    let (status, _body) = delete_alias(&state, &carol, "moderated").await;

    assert_eq!(status, StatusCode::OK, "a moderator deletes");
    assert_eq!(
        resolve(&state, "moderated").await.0,
        StatusCode::NOT_FOUND,
        "gone"
    );
}

#[tokio::test]
async fn others_may_not_delete_an_alias() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "dir_deny_a").await;
    let dave = signed(db.pool(), &state, "dir_deny_d").await;
    let erin = signed(db.pool(), &state, "dir_deny_e").await;
    let room = make_room(&state, &alice, &json!({})).await;
    join(db.pool(), &room, &dave.user_id).await;
    put_ok(&state, &alice, "kept", &room).await;

    let (member, member_body) = delete_alias(&state, &dave, "kept").await;
    let (outsider, _body) = delete_alias(&state, &erin, "kept").await;

    assert_eq!(member, StatusCode::FORBIDDEN, "a powerless member");
    assert_eq!(member_body["errcode"], "M_FORBIDDEN", "errcode");
    assert_eq!(outsider, StatusCode::FORBIDDEN, "a user outside the room");
    assert_eq!(resolve(&state, "kept").await.0, StatusCode::OK, "kept");
}

#[tokio::test]
async fn deleting_an_unknown_or_remote_alias_fails() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "dir_del_bad").await;

    let (unknown, _) = delete_alias(&state, &alice, "nothing").await;
    let (remote, _) = call(
        &state,
        "DELETE",
        "/v3/directory/room/%23far%3Aremote.test",
        Some(&alice),
        None,
    )
    .await;

    assert_eq!(unknown, StatusCode::NOT_FOUND, "an alias nobody holds");
    assert_eq!(remote, StatusCode::BAD_REQUEST, "a remote alias");
}

#[tokio::test]
async fn deleting_the_canonical_alias_updates_the_event() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "dir_canon").await;
    let room = make_room(&state, &alice, &json!({"room_alias_name": "main"})).await;
    assert_eq!(
        canonical(&state, &room).await,
        json!({"alias": alias_of(&state, "main")}),
        "the room starts with the alias published"
    );

    let (status, _body) = delete_alias(&state, &alice, "main").await;

    assert_eq!(status, StatusCode::OK, "deleted");
    assert_eq!(
        canonical(&state, &room).await,
        json!({}),
        "the event no longer names it"
    );
}

#[tokio::test]
async fn deleting_a_main_alias_keeps_the_alt_aliases() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "dir_canon_alt").await;
    let main = alias_of(&state, "main");
    let alt = alias_of(&state, "alt");
    let room = make_room(
        &state,
        &alice,
        &json!({
            "room_alias_name": "main",
            "initial_state": [{
                "type": "m.room.canonical_alias",
                "content": {"alias": main, "alt_aliases": [alt]},
            }],
        }),
    )
    .await;

    let (status, _body) = delete_alias(&state, &alice, "main").await;

    assert_eq!(status, StatusCode::OK, "deleted");
    assert_eq!(
        canonical(&state, &room).await,
        json!({"alt_aliases": [alt]}),
        "the alternative stays"
    );
}

#[tokio::test]
async fn an_admin_outside_the_room_has_a_member_update_the_event() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "dir_canon_adm_a").await;
    let sysop = signed(db.pool(), &state, "dir_canon_adm_r").await;
    make_admin(&state, "dir_canon_adm_r").await;
    let room = make_room(&state, &alice, &json!({"room_alias_name": "main"})).await;

    let (status, _) = delete_alias(&state, &sysop, "main").await;

    assert_eq!(status, StatusCode::OK, "deleted");
    let event =
        matrix_room_state::current_state_event(&state.db, &room, "m.room.canonical_alias", "")
            .await
            .expect("the state reads")
            .expect("the event");
    assert_eq!(event.json["content"], json!({}), "the alias is gone");
    assert_eq!(event.sender, alice.user_id, "the room's own admin sent it");
}

#[tokio::test]
async fn an_alias_that_is_not_canonical_leaves_the_event_alone() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "dir_canon_other").await;
    let room = make_room(&state, &alice, &json!({"room_alias_name": "main"})).await;
    put_ok(&state, &alice, "side", &room).await;

    let (status, _body) = delete_alias(&state, &alice, "side").await;

    assert_eq!(status, StatusCode::OK, "deleted");
    assert_eq!(
        canonical(&state, &room).await,
        json!({"alias": alias_of(&state, "main")}),
        "the published alias is untouched"
    );
}

#[tokio::test]
async fn a_room_lists_its_local_aliases_for_its_members() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "dir_list_a").await;
    let bob = signed(db.pool(), &state, "dir_list_b").await;
    let room = make_room(&state, &alice, &json!({"room_alias_name": "zeta"})).await;
    let other = make_room(&state, &alice, &json!({})).await;
    put_ok(&state, &alice, "alpha", &room).await;
    put_ok(&state, &alice, "elsewhere", &other).await;
    let uri = format!("/v3/rooms/{}/aliases", room.replace('!', "%21"));

    let (status, body) = call(&state, "GET", &uri, Some(&alice), None).await;
    let (outsider, outsider_body) = call(&state, "GET", &uri, Some(&bob), None).await;

    assert_eq!(status, StatusCode::OK, "a member reads");
    assert_eq!(
        body,
        json!({"aliases": [alias_of(&state, "alpha"), alias_of(&state, "zeta")]}),
        "this room's aliases, sorted"
    );
    assert_eq!(outsider, StatusCode::FORBIDDEN, "a non-member is refused");
    assert_eq!(outsider_body["errcode"], "M_FORBIDDEN", "errcode");
}

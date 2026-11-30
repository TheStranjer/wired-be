//! Tests of invite, kick, ban and unban, through the area's own router.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    body::Body,
    http::{
        Request, StatusCode,
        header::{AUTHORIZATION, CONTENT_TYPE},
    },
};
use http_body_util::BodyExt as _;
use ruma::{CanonicalJsonValue, OwnedUserId};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt as _;
use uuid::Uuid;

use super::{Change, invite, router};
use crate::{
    config::{Config, Toggle},
    matrix::{
        client::rooms::create,
        events::{
            builder::{BuildRequest, build_event},
            clock::SystemEventClock,
            persist::{PersistOptions, PersistOutcome, persist_event},
        },
        media::test_rig::with_matrix,
        rate_limit::MATRIX_JOIN,
    },
    models::{
        matrix_account, matrix_device, matrix_profile, matrix_room_state,
        oauth_app::{NewOauthApp, create as create_app},
        oauth_token::{NewToken, create_token},
        user,
    },
    rate_limit::{RateLimit, RateLimiter},
    state::AppState,
    test_fixtures::local_user,
    test_support::app_state_with,
};

/// A Matrix-capable account with an access token.
struct Signed {
    /// The `users` row ID of the account.
    id: Uuid,
    /// The Matrix user ID of the account.
    user_id: String,
    /// The `Authorization` header value of its token.
    bearer: String,
}

/// Test state with Matrix on and the rate limiter off.
fn quiet_state(pool: &PgPool) -> AppState {
    with_matrix(
        app_state_with(pool, |config: &mut Config| {
            config.rate_limit.enabled = Toggle::new(false);
        }),
        pool,
    )
}

/// A user named `nickname` with a Matrix identity, a device and a token.
async fn signed(pool: &PgPool, state: &AppState, nickname: &str) -> Signed {
    let account = local_user(pool, nickname).await;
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
    .expect("app");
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
    .expect("token");
    let wrote = matrix_account::insert_new(pool, account.id, nickname)
        .await
        .expect("account");
    assert!(wrote, "the Matrix account was written");
    let _device = matrix_device::upsert(pool, account.id, "DEVICE1", None)
        .await
        .expect("device");
    let bound = matrix_device::bind_token(pool, account.id, "DEVICE1", token.id)
        .await
        .expect("bind");
    assert!(bound, "the token was bound");
    Signed {
        id: account.id,
        user_id: format!("@{nickname}:{}", state.config.matrix.server_name),
        bearer: format!("Bearer {}", token.token),
    }
}

/// Sends `body` to `uri` as `bearer`, reporting status and JSON body.
async fn post_json(state: &AppState, bearer: &str, uri: &str, body: &Value) -> (StatusCode, Value) {
    let app = router(state)
        .merge(create::router(state))
        .with_state(state.clone());
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header(CONTENT_TYPE, "application/json")
                .header(AUTHORIZATION, bearer)
                .body(Body::from(body.to_string()))
                .expect("a request"),
        )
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

/// Does `action` (`invite`, `kick`, `ban` or `unban`) to `target` in `room` as `who`.
async fn act(
    state: &AppState,
    who: &Signed,
    room: &str,
    action: &str,
    body: &Value,
) -> (StatusCode, Value) {
    post_json(
        state,
        &who.bearer,
        &format!("/v3/rooms/{room}/{action}"),
        body,
    )
    .await
}

/// A room made by `who`; `public` gives the `public_chat` preset, else `private_chat`.
async fn make_room(state: &AppState, who: &Signed, public: bool) -> String {
    let visibility = if public { "public" } else { "private" };
    let (status, answer) = post_json(
        state,
        &who.bearer,
        "/v3/createRoom",
        &json!({"visibility": visibility}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "createRoom answers: {answer}");
    answer["room_id"].as_str().expect("a room_id").to_owned()
}

/// Joins `who` to `room` by sending their join event directly.
async fn join(state: &AppState, who: &Signed, room: &str) {
    let pdu = build_event(
        state,
        &SystemEventClock,
        &BuildRequest {
            room_id: room,
            sender: &who.user_id,
            event_type: "m.room.member",
            state_key: Some(&who.user_id),
            content: &json!({"membership": "join"}),
            redacts: None,
        },
    )
    .await
    .expect("the join builds");
    let outcome = persist_event(state, pdu.version, &pdu, PersistOptions::default())
        .await
        .expect("the join persists");
    assert!(
        matches!(&outcome, PersistOutcome::Persisted { verdict, .. } if verdict.reason().is_none()),
        "the join is accepted: {outcome:?}"
    );
}

/// The current membership of `user_id` in `room`.
async fn membership(state: &AppState, room: &str, user_id: &str) -> Option<String> {
    matrix_room_state::membership_of(&state.db, room, user_id)
        .await
        .expect("the membership reads")
        .map(|row| row.membership)
}

/// The content of the current member event of `user_id` in `room`.
async fn member_content(state: &AppState, room: &str, user_id: &str) -> Value {
    matrix_room_state::current_state_event(&state.db, room, "m.room.member", user_id)
        .await
        .expect("the state reads")
        .expect("the member event exists")
        .json["content"]
        .clone()
}

/// Asserts a 403 `M_FORBIDDEN`.
fn assert_forbidden(result: &(StatusCode, Value)) {
    assert_eq!(result.0, StatusCode::FORBIDDEN, "status of {}", result.1);
    assert_eq!(
        result.1["errcode"], "M_FORBIDDEN",
        "errcode of {}",
        result.1
    );
}

#[tokio::test]
async fn a_moderator_may_invite_and_a_plain_member_may_not() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mb_inv_a").await;
    let bob = signed(db.pool(), &state, "mb_inv_b").await;
    let carol = signed(db.pool(), &state, "mb_inv_c").await;
    let room = make_room(&state, &alice, true).await;
    join(&state, &bob, &room).await;

    let refused = act(
        &state,
        &bob,
        &room,
        "invite",
        &json!({"user_id": carol.user_id}),
    )
    .await;
    assert_forbidden(&refused);
    assert_eq!(
        membership(&state, &room, &carol.user_id).await,
        None,
        "nothing was stored for carol"
    );

    let allowed = act(
        &state,
        &alice,
        &room,
        "invite",
        &json!({"user_id": carol.user_id}),
    )
    .await;
    assert_eq!(
        allowed,
        (StatusCode::OK, json!({})),
        "the invite answers {{}}"
    );
    assert_eq!(
        membership(&state, &room, &carol.user_id).await.as_deref(),
        Some("invite"),
        "carol is invited"
    );
}

#[tokio::test]
async fn an_invite_carries_the_reason_and_the_target_profile() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mb_prof_a").await;
    let carol = signed(db.pool(), &state, "mb_prof_c").await;
    let named = user::get_by_id(db.pool(), carol.id)
        .await
        .expect("read")
        .expect("the row exists");
    let _renamed = user::update_display_name(db.pool(), &named, "Carol Profile")
        .await
        .expect("rename");
    matrix_profile::set_avatar_mxc(db.pool(), carol.id, "mxc://test.example/carol")
        .await
        .expect("avatar");
    let room = make_room(&state, &alice, false).await;

    let sent = act(
        &state,
        &alice,
        &room,
        "invite",
        &json!({"user_id": carol.user_id, "reason": "come in"}),
    )
    .await;

    assert_eq!(sent.0, StatusCode::OK, "answers {}", sent.1);
    assert_eq!(
        member_content(&state, &room, &carol.user_id).await,
        json!({
            "membership": "invite",
            "reason": "come in",
            "displayname": "Carol Profile",
            "avatar_url": "mxc://test.example/carol",
        }),
        "the invite has the profile"
    );
}

#[tokio::test]
async fn inviting_someone_who_is_joined_is_forbidden() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mb_dup_a").await;
    let bob = signed(db.pool(), &state, "mb_dup_b").await;
    let room = make_room(&state, &alice, true).await;
    join(&state, &bob, &room).await;

    let result = act(
        &state,
        &alice,
        &room,
        "invite",
        &json!({"user_id": bob.user_id}),
    )
    .await;

    assert_forbidden(&result);
    assert_eq!(
        membership(&state, &room, &bob.user_id).await.as_deref(),
        Some("join"),
        "bob is still joined"
    );
}

#[tokio::test]
async fn a_bad_user_id_is_an_invalid_param() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mb_bad_a").await;
    let room = make_room(&state, &alice, false).await;

    let result = act(
        &state,
        &alice,
        &room,
        "invite",
        &json!({"user_id": "nobody"}),
    )
    .await;

    assert_eq!(result.0, StatusCode::BAD_REQUEST, "status of {}", result.1);
    assert_eq!(result.1["errcode"], "M_INVALID_PARAM", "errcode");
}

#[tokio::test]
async fn inviting_a_local_user_without_an_account_is_not_found() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mb_ghost_a").await;
    let room = make_room(&state, &alice, false).await;
    let ghost = format!("@mb_ghost:{}", state.config.matrix.server_name);

    let result = act(&state, &alice, &room, "invite", &json!({"user_id": ghost})).await;

    assert_eq!(result.0, StatusCode::NOT_FOUND, "status of {}", result.1);
    assert_eq!(result.1["errcode"], "M_NOT_FOUND", "errcode");
}

#[tokio::test]
async fn invites_use_the_join_bucket() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut config = Config::for_tests();
    config.rate_limit.enabled = Toggle::new(true);
    config.rate_limit.limits = BTreeMap::from([(
        MATRIX_JOIN.to_owned(),
        RateLimit {
            max: 2,
            window: Duration::from_secs(60),
        },
    )]);
    let state = with_matrix(
        AppState {
            rate_limiter: Arc::new(RateLimiter::from_config(&config)),
            ..AppState::for_tests(db.pool().clone(), config)
        },
        db.pool(),
    );
    let alice = signed(db.pool(), &state, "mb_rate_a").await;
    let bob = signed(db.pool(), &state, "mb_rate_b").await;
    let carol = signed(db.pool(), &state, "mb_rate_c").await;
    let room = make_room(&state, &alice, false).await;

    let first = act(
        &state,
        &alice,
        &room,
        "invite",
        &json!({"user_id": bob.user_id}),
    )
    .await;
    assert_eq!(
        first.0,
        StatusCode::OK,
        "the first invite fits: {}",
        first.1
    );
    let second = act(
        &state,
        &alice,
        &room,
        "invite",
        &json!({"user_id": carol.user_id}),
    )
    .await;
    assert_eq!(
        second.0,
        StatusCode::TOO_MANY_REQUESTS,
        "the second is over"
    );
    assert_eq!(second.1["errcode"], "M_LIMIT_EXCEEDED", "errcode");
}

#[tokio::test]
async fn a_remote_invite_is_stored_and_reaches_the_hook() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mb_rem_a").await;
    let local = signed(db.pool(), &state, "mb_rem_l").await;
    let room = make_room(&state, &alice, false).await;
    let remote = OwnedUserId::try_from("@far:other.example").expect("a user ID");
    let seen: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());
    let change = Change {
        room_id: &room,
        sender: &alice.user_id,
        target: remote.as_str(),
        reason: None,
    };

    invite(
        &state,
        &SystemEventClock,
        &change,
        &remote,
        |hook_room, event| {
            let state_key = match event.json.get("state_key") {
                Some(CanonicalJsonValue::String(text)) => text.clone(),
                Some(_) | None => String::new(),
            };
            seen.lock()
                .expect("the lock")
                .push((hook_room.to_owned(), state_key));
        },
    )
    .await
    .expect("the remote invite succeeds");

    assert_eq!(
        membership(&state, &room, remote.as_str()).await.as_deref(),
        Some("invite"),
        "the invite is stored locally"
    );
    let calls = seen.lock().expect("the lock").clone();
    assert_eq!(
        calls,
        vec![(room.clone(), "@far:other.example".to_owned())],
        "the hook ran once, with the room and the invite event"
    );
    let stored = member_content(&state, &room, remote.as_str()).await;
    assert_eq!(
        stored,
        json!({"membership": "invite"}),
        "no profile for a remote target"
    );

    let local_id = OwnedUserId::try_from(local.user_id.as_str()).expect("a user ID");
    let local_change = Change {
        target: local_id.as_str(),
        ..change
    };
    invite(
        &state,
        &SystemEventClock,
        &local_change,
        &local_id,
        |_room, _event| {
            seen.lock()
                .expect("the lock")
                .push(("local".to_owned(), String::new()));
        },
    )
    .await
    .expect("the local invite succeeds");
    assert_eq!(
        seen.lock().expect("the lock").len(),
        1,
        "a local invite does not reach the hook"
    );
}

#[tokio::test]
async fn kicking_is_allowed_by_power_and_refused_without_it() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mb_kick_a").await;
    let bob = signed(db.pool(), &state, "mb_kick_b").await;
    let carol = signed(db.pool(), &state, "mb_kick_c").await;
    let room = make_room(&state, &alice, true).await;
    join(&state, &bob, &room).await;
    join(&state, &carol, &room).await;

    let refused = act(
        &state,
        &bob,
        &room,
        "kick",
        &json!({"user_id": carol.user_id}),
    )
    .await;
    assert_forbidden(&refused);
    assert_eq!(
        membership(&state, &room, &carol.user_id).await.as_deref(),
        Some("join"),
        "carol stays"
    );

    let kicked = act(
        &state,
        &alice,
        &room,
        "kick",
        &json!({"user_id": carol.user_id, "reason": "spam"}),
    )
    .await;
    assert_eq!(kicked, (StatusCode::OK, json!({})), "the kick answers {{}}");
    assert_eq!(
        membership(&state, &room, &carol.user_id).await.as_deref(),
        Some("leave"),
        "carol left"
    );
    assert_eq!(
        member_content(&state, &room, &carol.user_id).await,
        json!({"membership": "leave", "reason": "spam"}),
        "the event has the reason"
    );
}

#[tokio::test]
async fn kicking_someone_who_is_not_in_the_room_is_forbidden() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mb_out_a").await;
    let carol = signed(db.pool(), &state, "mb_out_c").await;
    let room = make_room(&state, &alice, true).await;

    let result = act(
        &state,
        &alice,
        &room,
        "kick",
        &json!({"user_id": carol.user_id}),
    )
    .await;

    assert_forbidden(&result);
    assert_eq!(
        membership(&state, &room, &carol.user_id).await,
        None,
        "no event was stored for carol"
    );
}

#[tokio::test]
async fn banning_is_allowed_by_power_and_refused_without_it() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mb_ban_a").await;
    let bob = signed(db.pool(), &state, "mb_ban_b").await;
    let carol = signed(db.pool(), &state, "mb_ban_c").await;
    let room = make_room(&state, &alice, true).await;
    join(&state, &bob, &room).await;
    join(&state, &carol, &room).await;

    let refused = act(
        &state,
        &bob,
        &room,
        "ban",
        &json!({"user_id": carol.user_id}),
    )
    .await;
    assert_forbidden(&refused);

    let banned = act(
        &state,
        &alice,
        &room,
        "ban",
        &json!({"user_id": carol.user_id, "reason": "abuse"}),
    )
    .await;
    assert_eq!(banned, (StatusCode::OK, json!({})), "the ban answers {{}}");
    assert_eq!(
        member_content(&state, &room, &carol.user_id).await,
        json!({"membership": "ban", "reason": "abuse"}),
        "carol is banned with the reason"
    );
}

#[tokio::test]
async fn a_user_who_is_not_in_the_room_may_be_banned_ahead_of_time() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mb_pre_a").await;
    let room = make_room(&state, &alice, true).await;
    let stranger = format!("@stranger:{}", state.config.matrix.server_name);

    let result = act(&state, &alice, &room, "ban", &json!({"user_id": stranger})).await;

    assert_eq!(result.0, StatusCode::OK, "answers {}", result.1);
    assert_eq!(
        membership(&state, &room, &stranger).await.as_deref(),
        Some("ban"),
        "the stranger is banned"
    );
}

#[tokio::test]
async fn unbanning_is_allowed_by_power_and_refused_without_it() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mb_unban_a").await;
    let bob = signed(db.pool(), &state, "mb_unban_b").await;
    let carol = signed(db.pool(), &state, "mb_unban_c").await;
    let room = make_room(&state, &alice, true).await;
    join(&state, &bob, &room).await;
    join(&state, &carol, &room).await;
    let banned = act(
        &state,
        &alice,
        &room,
        "ban",
        &json!({"user_id": carol.user_id}),
    )
    .await;
    assert_eq!(
        banned.0,
        StatusCode::OK,
        "the setup ban answers {}",
        banned.1
    );

    let refused = act(
        &state,
        &bob,
        &room,
        "unban",
        &json!({"user_id": carol.user_id}),
    )
    .await;
    assert_forbidden(&refused);
    assert_eq!(
        membership(&state, &room, &carol.user_id).await.as_deref(),
        Some("ban"),
        "carol is still banned"
    );

    let unbanned = act(
        &state,
        &alice,
        &room,
        "unban",
        &json!({"user_id": carol.user_id}),
    )
    .await;
    assert_eq!(
        unbanned,
        (StatusCode::OK, json!({})),
        "the unban answers {{}}"
    );
    assert_eq!(
        membership(&state, &room, &carol.user_id).await.as_deref(),
        Some("leave"),
        "carol may come back"
    );
}

#[tokio::test]
async fn unbanning_someone_who_is_not_banned_is_forbidden() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mb_nb_a").await;
    let bob = signed(db.pool(), &state, "mb_nb_b").await;
    let room = make_room(&state, &alice, true).await;
    join(&state, &bob, &room).await;

    let result = act(
        &state,
        &alice,
        &room,
        "unban",
        &json!({"user_id": bob.user_id}),
    )
    .await;

    assert_forbidden(&result);
    assert_eq!(
        membership(&state, &room, &bob.user_id).await.as_deref(),
        Some("join"),
        "bob is untouched"
    );
}

#[tokio::test]
async fn a_caller_outside_the_room_is_refused_and_an_unknown_room_is_not_found() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mb_ext_a").await;
    let mallory = signed(db.pool(), &state, "mb_ext_m").await;
    let room = make_room(&state, &alice, true).await;

    let outsider = act(
        &state,
        &mallory,
        &room,
        "ban",
        &json!({"user_id": alice.user_id}),
    )
    .await;
    assert_forbidden(&outsider);
    assert_eq!(
        membership(&state, &room, &alice.user_id).await.as_deref(),
        Some("join"),
        "alice is untouched"
    );

    let unknown = act(
        &state,
        &alice,
        "!nowhere:test.example",
        "kick",
        &json!({"user_id": mallory.user_id}),
    )
    .await;
    assert_eq!(unknown.0, StatusCode::NOT_FOUND, "status of {}", unknown.1);
}

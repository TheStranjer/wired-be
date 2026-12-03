//! Tests of `POST /rooms/{roomId}/upgrade`, through the area's own router.

use axum::{
    body::Body,
    http::{
        Request, StatusCode,
        header::{AUTHORIZATION, CONTENT_TYPE},
    },
};
use http_body_util::BodyExt as _;
use serde_json::{Value, json};
use tower::ServiceExt as _;

use super::router;
use crate::{
    matrix::client::rooms::create::{
        profile_tests::{set_avatar, set_name},
        profiles::join_content,
        tests::{Signed, create_ok, current, event_order, has_current, quiet_state, signed},
    },
    models::matrix_room_state,
    state::AppState,
};

/// Sends one `upgrade` request, reporting status and JSON body.
async fn upgrade(
    state: &AppState,
    bearer: Option<&str>,
    room_id: &str,
    body: &Value,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method("POST")
        .uri(format!("/v3/rooms/{room_id}/upgrade"))
        .header(CONTENT_TYPE, "application/json");
    if let Some(value) = bearer {
        builder = builder.header(AUTHORIZATION, value);
    }
    let response = router(state)
        .with_state(state.clone())
        .oneshot(
            builder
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

/// A successful upgrade of `room_id` by `who`; returns the replacement room's ID.
pub(super) async fn upgrade_ok(
    state: &AppState,
    who: &Signed,
    room_id: &str,
    body: &Value,
) -> String {
    let (status, answer) = upgrade(state, Some(&who.bearer), room_id, body).await;
    assert_eq!(status, StatusCode::OK, "upgrade answers: {answer}");
    answer["replacement_room"]
        .as_str()
        .expect("the answer has a replacement_room")
        .to_owned()
}

/// The ID of the event in a slot of the room's current state.
async fn current_id(state: &AppState, room_id: &str, kind: &str) -> String {
    matrix_room_state::current_state_event(&state.db, room_id, kind, "")
        .await
        .expect("the current state reads")
        .unwrap_or_else(|| panic!("the room has no {kind}"))
        .event_id
}

/// The contents of every power levels event of the room, oldest first.
async fn power_level_events(state: &AppState, room_id: &str) -> Vec<Value> {
    sqlx::query_scalar::<_, Value>(
        "SELECT json -> 'content' FROM matrix_events
          WHERE room_id = $1 AND \"type\" = 'm.room.power_levels'
          ORDER BY stream_ordering",
    )
    .bind(room_id)
    .fetch_all(&state.db)
    .await
    .expect("the events read")
}

/// How many rooms the server knows.
async fn room_count(state: &AppState) -> i64 {
    sqlx::query_scalar::<_, i64>("SELECT count(*) FROM matrix_rooms")
        .fetch_one(&state.db)
        .await
        .expect("the rooms count")
}

/// Whether the room is published in the directory table.
pub(super) async fn is_public(state: &AppState, room_id: &str) -> bool {
    sqlx::query_scalar::<_, bool>("SELECT is_public FROM matrix_rooms WHERE room_id = $1")
        .bind(room_id)
        .fetch_one(&state.db)
        .await
        .expect("the room row reads")
}

/// The request body of a v10 room with every kind of state the upgrade copies.
fn full_room() -> Value {
    json!({
        "room_version": "10",
        "visibility": "public",
        "name": "Old name",
        "topic": "Old topic",
        "creation_content": {"type": "m.space", "m.federate": false},
        "initial_state": [
            {"type": "m.room.avatar", "content": {"url": "mxc://example.test/abc"}},
            {"type": "m.room.encryption", "content": {"algorithm": "m.megolm.v1.aes-sha2"}},
            {"type": "m.room.server_acl", "content": {"allow": ["*"], "deny": ["evil.test"]}},
            {"type": "m.room.canonical_alias", "content": {"alias": "#old:example.test"}},
            {"type": "m.room.history_visibility", "content": {"history_visibility": "invited"}},
            {"type": "m.room.guest_access", "content": {"guest_access": "forbidden"}},
        ],
    })
}

#[tokio::test]
async fn upgrading_v10_to_v11_links_copies_and_restricts() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "up_v10").await;
    let old = create_ok(&state, &alice, &full_room()).await;
    let old_levels = current(&state, &old, "m.room.power_levels", "").await;

    let new = upgrade_ok(&state, &alice, &old, &json!({"new_version": "11"})).await;

    assert_ne!(new, old, "a new room");
    let tombstone_id = current_id(&state, &old, "m.room.tombstone").await;
    let create = current(&state, &new, "m.room.create", "").await;
    assert_eq!(create["room_version"], "11", "the new version");
    assert_eq!(
        create["predecessor"],
        json!({"room_id": old, "event_id": tombstone_id}),
        "the predecessor names the old room and its tombstone"
    );
    assert_eq!(create["type"], "m.space", "the room type carries over");
    assert_eq!(create["m.federate"], false, "so does m.federate");
    assert!(is_public(&state, &new).await, "still in the directory");
    assert_eq!(
        current(&state, &new, "m.room.member", &alice.user_id).await,
        json!({"membership": "join", "displayname": "up_v10"}),
        "the caller joined, with their name"
    );
    assert_eq!(
        current(&state, &new, "m.room.power_levels", "").await,
        old_levels,
        "the power levels were copied"
    );
    for kind in [
        "m.room.name",
        "m.room.topic",
        "m.room.avatar",
        "m.room.encryption",
        "m.room.server_acl",
        "m.room.join_rules",
        "m.room.guest_access",
        "m.room.history_visibility",
        "m.room.canonical_alias",
    ] {
        assert_eq!(
            current(&state, &new, kind, "").await,
            current(&state, &old, kind, "").await,
            "{kind} was copied"
        );
    }
}

#[tokio::test]
async fn the_callers_join_carries_their_display_name_and_avatar() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let wanda = signed(db.pool(), &state, "up_wanda").await;
    let old = create_ok(&state, &wanda, &json!({})).await;
    set_name(db.pool(), "up_wanda", "Wanda").await;
    set_avatar(db.pool(), "up_wanda", "mxc://wired.test/wanda").await;

    let new = upgrade_ok(&state, &wanda, &old, &json!({"new_version": "11"})).await;

    assert_eq!(
        current(&state, &new, "m.room.member", &wanda.user_id).await,
        json!({
            "membership": "join",
            "displayname": "Wanda",
            "avatar_url": "mxc://wired.test/wanda",
        }),
        "the join carries the profile the caller has now"
    );
}

#[tokio::test]
async fn a_join_without_a_profile_is_bare() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let nobody = format!("@up_nobody:{}", state.config.matrix.server_name);

    let content = join_content(&state, &nobody)
        .await
        .expect("the profile reads");

    assert_eq!(
        content,
        json!({"membership": "join"}),
        "no profile, so no profile keys"
    );
}

#[tokio::test]
async fn the_new_room_gets_its_events_in_order() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "up_order").await;
    let old = create_ok(&state, &alice, &full_room()).await;

    let new = upgrade_ok(&state, &alice, &old, &json!({"new_version": "11"})).await;

    let kinds: Vec<String> = event_order(&state, &new)
        .await
        .into_iter()
        .map(|(kind, _key)| kind)
        .collect();
    assert_eq!(
        kinds,
        [
            "m.room.create",
            "m.room.member",
            "m.room.power_levels",
            "m.room.name",
            "m.room.topic",
            "m.room.avatar",
            "m.room.encryption",
            "m.room.server_acl",
            "m.room.join_rules",
            "m.room.guest_access",
            "m.room.history_visibility",
            "m.room.canonical_alias",
        ],
        "the create event, the join, the levels, then the copied state"
    );
}

#[tokio::test]
async fn the_old_room_gets_a_tombstone_and_is_restricted() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "up_old").await;
    let old = create_ok(&state, &alice, &json!({"preset": "private_chat"})).await;
    let mut expected = current(&state, &old, "m.room.power_levels", "").await;
    assert_eq!(expected["events_default"], 0, "anyone speaks before");
    assert_eq!(expected["invite"], 0, "anyone invites before");

    let new = upgrade_ok(&state, &alice, &old, &json!({"new_version": "11"})).await;

    assert_eq!(
        current(&state, &old, "m.room.tombstone", "").await,
        json!({"body": "This room has been replaced", "replacement_room": new}),
        "the tombstone points at the new room"
    );
    expected["events_default"] = json!(50);
    expected["invite"] = json!(50);
    assert_eq!(
        current(&state, &old, "m.room.power_levels", "").await,
        expected,
        "only events_default and invite were raised"
    );
    let tail: Vec<String> = event_order(&state, &old)
        .await
        .into_iter()
        .rev()
        .take(2)
        .map(|(kind, _key)| kind)
        .collect();
    assert_eq!(
        tail,
        ["m.room.power_levels", "m.room.tombstone"],
        "the tombstone, then the restriction"
    );
    assert_eq!(
        current(&state, &new, "m.room.power_levels", "").await["events_default"],
        0,
        "the new room is not restricted"
    );
}

#[tokio::test]
async fn restriction_goes_above_users_default() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "up_default").await;
    let old = create_ok(
        &state,
        &alice,
        &json!({"power_level_content_override": {"users_default": 60, "events_default": 70}}),
    )
    .await;

    let _new = upgrade_ok(&state, &alice, &old, &json!({"new_version": "11"})).await;

    let levels = current(&state, &old, "m.room.power_levels", "").await;
    assert_eq!(levels["invite"], 61, "one above users_default");
    assert_eq!(levels["events_default"], 70, "already higher, so unchanged");
}

#[tokio::test]
async fn upgrading_v11_to_v12_drops_the_event_id_and_the_creators_from_users() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "up_v12").await;
    let bob = signed(db.pool(), &state, "up_v12_bob").await;
    let old = create_ok(
        &state,
        &alice,
        &json!({"room_version": "11", "name": "Eleven"}),
    )
    .await;

    let new = upgrade_ok(
        &state,
        &alice,
        &old,
        &json!({"new_version": "12", "additional_creators": [bob.user_id, alice.user_id]}),
    )
    .await;

    assert!(
        new.starts_with('!') && !new.contains(':'),
        "a v12 room ID is a hash: {new}"
    );
    let create = current(&state, &new, "m.room.create", "").await;
    assert_eq!(create["room_version"], "12", "the new version");
    assert_eq!(
        create["predecessor"],
        json!({"room_id": old}),
        "no event_id in v12"
    );
    assert_eq!(
        create["additional_creators"],
        json!([bob.user_id]),
        "the extra creator, and not the caller twice"
    );
    assert_eq!(
        current(&state, &new, "m.room.power_levels", "").await["users"],
        json!({}),
        "creators are implicit in v12"
    );
    assert_eq!(
        current(&state, &new, "m.room.name", "").await,
        json!({"name": "Eleven"}),
        "the name was copied"
    );
    assert_eq!(
        current(&state, &old, "m.room.tombstone", "").await["replacement_room"],
        json!(new),
        "the old room names the new one"
    );
    assert_eq!(
        power_level_events(&state, &new).await.len(),
        1,
        "nothing to restore"
    );
}

#[tokio::test]
async fn a_v12_creator_may_upgrade_a_v12_room() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "up_v12_v12").await;
    let old = create_ok(&state, &alice, &json!({"room_version": "12"})).await;

    let new = upgrade_ok(&state, &alice, &old, &json!({"new_version": "12"})).await;

    assert!(
        has_current(&state, &old, "m.room.tombstone", "").await,
        "tombstoned"
    );
    assert_eq!(
        current(&state, &old, "m.room.power_levels", "").await["events_default"],
        50,
        "restricted by a creator with infinite power"
    );
    assert!(
        has_current(&state, &new, "m.room.create", "").await,
        "created"
    );
}

#[tokio::test]
async fn additional_creators_are_ignored_before_v12() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "up_extra").await;
    let bob = signed(db.pool(), &state, "up_extra_bob").await;
    let old = create_ok(&state, &alice, &json!({})).await;

    let new = upgrade_ok(
        &state,
        &alice,
        &old,
        &json!({"new_version": "10", "additional_creators": [bob.user_id]}),
    )
    .await;

    let create = current(&state, &new, "m.room.create", "").await;
    assert!(
        create.get("additional_creators").is_none(),
        "v10 has no additional creators"
    );
    assert_eq!(
        create["creator"],
        json!(alice.user_id),
        "v10 names the creator"
    );
}

#[tokio::test]
async fn a_caller_below_the_clone_level_is_raised_then_restored() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "up_lift").await;
    let old = create_ok(
        &state,
        &alice,
        &json!({"power_level_content_override": {"ban": 120}}),
    )
    .await;
    let old_levels = current(&state, &old, "m.room.power_levels", "").await;

    let new = upgrade_ok(&state, &alice, &old, &json!({"new_version": "11"})).await;

    let sent = power_level_events(&state, &new).await;
    assert_eq!(sent.len(), 2, "the raised levels, then the old ones");
    assert_eq!(
        sent.first()
            .map(|levels| levels["users"][&alice.user_id].clone()),
        Some(json!(120)),
        "raised to the level needed to copy everything"
    );
    assert_eq!(
        current(&state, &new, "m.room.power_levels", "").await,
        old_levels,
        "the old levels are back"
    );
}

#[tokio::test]
async fn a_caller_who_cannot_send_a_tombstone_is_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "up_weak").await;
    let old = create_ok(
        &state,
        &alice,
        &json!({"power_level_content_override": {"events": {"m.room.tombstone": 101}}}),
    )
    .await;

    let (status, answer) = upgrade(
        &state,
        Some(&alice.bearer),
        &old,
        &json!({"new_version": "11"}),
    )
    .await;

    assert_eq!(status, StatusCode::FORBIDDEN, "403");
    assert_eq!(answer["errcode"], "M_FORBIDDEN", "errcode");
    assert_eq!(room_count(&state).await, 1, "no replacement room was made");
    assert!(
        !has_current(&state, &old, "m.room.tombstone", "").await,
        "no tombstone"
    );
}

#[tokio::test]
async fn someone_outside_the_room_is_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "up_in").await;
    let bob = signed(db.pool(), &state, "up_out").await;
    let old = create_ok(&state, &alice, &json!({})).await;

    let (status, answer) = upgrade(
        &state,
        Some(&bob.bearer),
        &old,
        &json!({"new_version": "11"}),
    )
    .await;

    assert_eq!(status, StatusCode::FORBIDDEN, "403");
    assert_eq!(answer["errcode"], "M_FORBIDDEN", "errcode");
    assert_eq!(room_count(&state).await, 1, "no replacement room was made");
}

#[tokio::test]
async fn an_unknown_room_is_not_found() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "up_unknown").await;

    let (status, answer) = upgrade(
        &state,
        Some(&alice.bearer),
        "!nothing:example.test",
        &json!({"new_version": "11"}),
    )
    .await;

    assert_eq!(status, StatusCode::NOT_FOUND, "404");
    assert_eq!(answer["errcode"], "M_NOT_FOUND", "errcode");
}

#[tokio::test]
async fn an_unsupported_version_is_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "up_badver").await;
    let old = create_ok(&state, &alice, &json!({})).await;

    let (status, answer) = upgrade(
        &state,
        Some(&alice.bearer),
        &old,
        &json!({"new_version": "2"}),
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST, "400");
    assert_eq!(answer["errcode"], "M_UNSUPPORTED_ROOM_VERSION", "errcode");
    assert_eq!(room_count(&state).await, 1, "no replacement room was made");
}

#[tokio::test]
async fn requests_need_a_token_and_valid_input() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "up_input").await;
    let old = create_ok(&state, &alice, &json!({})).await;

    let anonymous = upgrade(&state, None, &old, &json!({"new_version": "11"})).await;
    assert_eq!(anonymous.0, StatusCode::UNAUTHORIZED, "no token");
    assert_eq!(anonymous.1["errcode"], "M_MISSING_TOKEN", "errcode");

    let no_version = upgrade(&state, Some(&alice.bearer), &old, &json!({})).await;
    assert_eq!(no_version.0, StatusCode::BAD_REQUEST, "no new_version");
    assert_eq!(no_version.1["errcode"], "M_BAD_JSON", "errcode");

    let bad_creator = upgrade(
        &state,
        Some(&alice.bearer),
        &old,
        &json!({"new_version": "12", "additional_creators": ["not a user"]}),
    )
    .await;
    assert_eq!(bad_creator.0, StatusCode::BAD_REQUEST, "bad creator");
    assert_eq!(bad_creator.1["errcode"], "M_INVALID_PARAM", "errcode");
    assert_eq!(room_count(&state).await, 1, "no replacement room was made");
}

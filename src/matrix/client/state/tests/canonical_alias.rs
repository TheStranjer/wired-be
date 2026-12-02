//! Tests of the aliases the state endpoint lets `m.room.canonical_alias` name.

use axum::http::StatusCode;
use serde_json::{Value, json};

use super::{AppState, Signed, make_room, put, quiet_state, signed, slot_path};
use crate::models::matrix_room_alias;

/// The alias `#local:<this server>`.
fn alias_of(state: &AppState, local: &str) -> String {
    format!("#{local}:{}", state.config.matrix.server_name)
}

/// Makes `local` an alias of `room`, held by `who`.
async fn hold(state: &AppState, who: &Signed, local: &str, room: &str) -> String {
    let alias = alias_of(state, local);
    let made = matrix_room_alias::insert(&state.db, &alias, room, &who.user_id)
        .await
        .expect("the alias is stored");
    assert!(made, "the alias was new");
    alias
}

/// Sets the canonical alias of `room` to `content`, which must answer `want`; returns the body.
async fn set_canonical(
    state: &AppState,
    who: &Signed,
    room: &str,
    content: &Value,
    want: StatusCode,
) -> Value {
    let uri = slot_path(room, "m.room.canonical_alias", "");
    put(state, &uri, who, content, want).await
}

#[tokio::test]
async fn present_aliases_are_accepted() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "ca_ok").await;
    let room = make_room(&state, &alice, &json!({})).await;
    let main = hold(&state, &alice, "ca_main", &room).await;
    let alt = hold(&state, &alice, "ca_alt", &room).await;

    let _sent = set_canonical(
        &state,
        &alice,
        &room,
        &json!({"alias": main, "alt_aliases": [main, alt]}),
        StatusCode::OK,
    )
    .await;
}

#[tokio::test]
async fn a_unicode_alias_is_accepted() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "ca_unicode").await;
    let room = make_room(&state, &alice, &json!({})).await;
    let alias = hold(&state, &alice, "老虎Â£я🤨👉ඞ", &room).await;

    let _sent = set_canonical(
        &state,
        &alice,
        &room,
        &json!({"alias": alias}),
        StatusCode::OK,
    )
    .await;
}

#[tokio::test]
async fn a_missing_alias_is_bad_alias() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "ca_missing").await;
    let room = make_room(&state, &alice, &json!({})).await;
    let held = hold(&state, &alice, "ca_held", &room).await;
    let missing = alias_of(&state, "ca_nobody");

    let main = set_canonical(
        &state,
        &alice,
        &room,
        &json!({"alias": missing}),
        StatusCode::BAD_REQUEST,
    )
    .await;
    let alt = set_canonical(
        &state,
        &alice,
        &room,
        &json!({"alias": held, "alt_aliases": [missing]}),
        StatusCode::BAD_REQUEST,
    )
    .await;

    assert_eq!(main["errcode"], "M_BAD_ALIAS", "alias");
    assert_eq!(alt["errcode"], "M_BAD_ALIAS", "alt_aliases");
}

#[tokio::test]
async fn a_deleted_alias_is_bad_alias() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "ca_deleted").await;
    let room = make_room(&state, &alice, &json!({})).await;
    let alias = hold(&state, &alice, "ca_gone", &room).await;
    let removed = matrix_room_alias::delete(&state.db, &alias)
        .await
        .expect("the alias is deleted");
    assert!(removed, "it existed");

    let refused = set_canonical(
        &state,
        &alice,
        &room,
        &json!({"alias": alias}),
        StatusCode::BAD_REQUEST,
    )
    .await;

    assert_eq!(refused["errcode"], "M_BAD_ALIAS", "the errcode");
}

#[tokio::test]
async fn an_alias_of_another_room_is_bad_alias() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "ca_other").await;
    let room = make_room(&state, &alice, &json!({})).await;
    let other = make_room(&state, &alice, &json!({})).await;
    let theirs = hold(&state, &alice, "ca_theirs", &other).await;
    let mine = hold(&state, &alice, "ca_mine", &room).await;

    let main = set_canonical(
        &state,
        &alice,
        &room,
        &json!({"alias": theirs}),
        StatusCode::BAD_REQUEST,
    )
    .await;
    let alt = set_canonical(
        &state,
        &alice,
        &room,
        &json!({"alias": mine, "alt_aliases": [theirs]}),
        StatusCode::BAD_REQUEST,
    )
    .await;

    assert_eq!(main["errcode"], "M_BAD_ALIAS", "alias");
    assert_eq!(alt["errcode"], "M_BAD_ALIAS", "alt_aliases");
}

#[tokio::test]
async fn a_malformed_alias_is_invalid_param() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "ca_invalid").await;
    let room = make_room(&state, &alice, &json!({})).await;
    let held = hold(&state, &alice, "ca_valid", &room).await;
    let wrong = "%invalid:hs1";

    let main = set_canonical(
        &state,
        &alice,
        &room,
        &json!({"alias": wrong}),
        StatusCode::BAD_REQUEST,
    )
    .await;
    let alt = set_canonical(
        &state,
        &alice,
        &room,
        &json!({"alias": held, "alt_aliases": [wrong]}),
        StatusCode::BAD_REQUEST,
    )
    .await;
    let not_text = set_canonical(
        &state,
        &alice,
        &room,
        &json!({"alias": held, "alt_aliases": [5]}),
        StatusCode::BAD_REQUEST,
    )
    .await;
    let not_list = set_canonical(
        &state,
        &alice,
        &room,
        &json!({"alt_aliases": held}),
        StatusCode::BAD_REQUEST,
    )
    .await;

    for (answer, what) in [
        (main, "alias"),
        (alt, "alt_aliases"),
        (not_text, "a number"),
        (not_list, "a string for the list"),
    ] {
        assert_eq!(answer["errcode"], "M_INVALID_PARAM", "{what}");
    }
}

#[tokio::test]
async fn an_alias_of_another_server_is_accepted_unasked() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "ca_remote").await;
    let room = make_room(&state, &alice, &json!({})).await;

    let _sent = set_canonical(
        &state,
        &alice,
        &room,
        &json!({"alias": "#far:remote.test", "alt_aliases": ["#farther:remote.test"]}),
        StatusCode::OK,
    )
    .await;
}

#[tokio::test]
async fn aliases_the_event_names_already_are_not_asked_again() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "ca_again").await;
    let room = make_room(&state, &alice, &json!({})).await;
    let alias = hold(&state, &alice, "ca_stale", &room).await;
    let _first = set_canonical(
        &state,
        &alice,
        &room,
        &json!({"alias": alias}),
        StatusCode::OK,
    )
    .await;
    let removed = matrix_room_alias::delete(&state.db, &alias)
        .await
        .expect("the alias is deleted");
    assert!(removed, "it existed");

    let _again = set_canonical(
        &state,
        &alice,
        &room,
        &json!({"alias": alias, "alt_aliases": []}),
        StatusCode::OK,
    )
    .await;
}

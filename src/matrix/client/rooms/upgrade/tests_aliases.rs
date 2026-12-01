//! Tests of what `POST /rooms/{roomId}/upgrade` does with the old room's aliases.

use serde_json::{Value, json};

use super::{
    Room,
    tests::{is_public, upgrade_ok},
};
use crate::{
    matrix::{
        client::{
            directory,
            rooms::create::tests::{create_ok, current, event_order, quiet_state, signed},
        },
        events::clock::SystemEventClock,
        room_version::SupportedRoomVersion,
    },
    models::matrix_room_alias,
    state::AppState,
};

/// Lowers `user` below what `m.room.canonical_alias` needs, but not below the tombstone.
async fn weaken(state: &AppState, room_id: &str, user: &str) {
    let mut levels = current(state, room_id, "m.room.power_levels", "").await;
    levels["users"][user] = json!(60);
    levels["events"]["m.room.tombstone"] = json!(50);
    levels["events"]["m.room.canonical_alias"] = json!(80);
    let clock = SystemEventClock;
    Room {
        state,
        clock: &clock,
        id: room_id,
        version: SupportedRoomVersion::V10,
        user,
    }
    .send("m.room.power_levels", "", &levels)
    .await
    .expect("the levels change");
}

/// The room an alias names, as the directory answers it.
async fn directory_room(state: &AppState, alias: &str) -> String {
    directory::local_target(state, alias)
        .await
        .expect("the alias resolves")
        .room_id
}

#[tokio::test]
async fn upgrading_moves_the_aliases_to_the_new_room() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "ua_move").await;
    let server = state.config.matrix.server_name.clone();
    let main = format!("#qa2:{server}");
    let extra = format!("#extra:{server}");
    let other_alias = format!("#other:{server}");
    let old = create_ok(
        &state,
        &alice,
        &json!({"room_version": "10", "visibility": "public", "room_alias_name": "qa2"}),
    )
    .await;
    let other = create_ok(&state, &alice, &json!({"room_alias_name": "other"})).await;
    let _wrote = matrix_room_alias::insert(&state.db, &extra, &old, &alice.user_id)
        .await
        .expect("the extra alias is recorded");
    assert_eq!(
        current(&state, &old, "m.room.canonical_alias", "").await,
        json!({"alias": main}),
        "the old room publishes the alias before"
    );

    let new = upgrade_ok(&state, &alice, &old, &json!({"new_version": "11"})).await;

    assert_eq!(directory_room(&state, &main).await, new, "the main alias");
    assert_eq!(directory_room(&state, &extra).await, new, "the other alias");
    assert_eq!(
        directory_room(&state, &other_alias).await,
        other,
        "another room's alias is untouched"
    );
    assert_eq!(
        current(&state, &old, "m.room.canonical_alias", "").await,
        json!({}),
        "the old room names no alias any more"
    );
    assert_eq!(
        current(&state, &new, "m.room.canonical_alias", "").await,
        json!({"alias": main}),
        "the new room keeps its alias, which is now valid"
    );
    assert_eq!(
        current(&state, &other, "m.room.canonical_alias", "").await,
        json!({"alias": other_alias}),
        "the other room's canonical alias is untouched"
    );
    assert!(is_public(&state, &new).await, "the new room is listed");
    assert!(!is_public(&state, &old).await, "the old room is not");
    let tail: Vec<String> = event_order(&state, &old)
        .await
        .into_iter()
        .rev()
        .take(3)
        .map(|(kind, _key)| kind)
        .collect();
    assert_eq!(
        tail,
        [
            "m.room.power_levels",
            "m.room.tombstone",
            "m.room.canonical_alias"
        ],
        "the alias update comes before the tombstone"
    );
}

#[tokio::test]
async fn aliases_move_when_upgrading_to_version_12() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "ua_v12").await;
    let main = format!("#twelve:{}", state.config.matrix.server_name);
    let old = create_ok(
        &state,
        &alice,
        &json!({"room_version": "11", "room_alias_name": "twelve"}),
    )
    .await;

    let new = upgrade_ok(&state, &alice, &old, &json!({"new_version": "12"})).await;

    assert_eq!(directory_room(&state, &main).await, new, "the alias moved");
    assert_eq!(
        current(&state, &old, "m.room.canonical_alias", "").await,
        json!({}),
        "the old room's event is empty"
    );
}

#[tokio::test]
async fn only_the_moved_aliases_leave_the_canonical_alias() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "ua_keep").await;
    let server = state.config.matrix.server_name.clone();
    let old = create_ok(
        &state,
        &alice,
        &json!({"room_version": "10", "room_alias_name": "mine"}),
    )
    .await;
    let clock = SystemEventClock;
    Room {
        state: &state,
        clock: &clock,
        id: &old,
        version: SupportedRoomVersion::V10,
        user: &alice.user_id,
    }
    .send(
        "m.room.canonical_alias",
        "",
        &json!({"alias": format!("#mine:{server}"), "alt_aliases": ["#elsewhere:remote.test"]}),
    )
    .await
    .expect("the canonical alias changes");

    let _new = upgrade_ok(&state, &alice, &old, &json!({"new_version": "11"})).await;

    let content: Value = current(&state, &old, "m.room.canonical_alias", "").await;
    assert!(content.get("alias").is_none(), "the moved alias is gone");
    assert_eq!(
        content["alt_aliases"],
        json!(["#elsewhere:remote.test"]),
        "an alias of another server stays"
    );
}

#[tokio::test]
async fn a_caller_who_cannot_edit_the_canonical_alias_still_upgrades() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "ua_weak").await;
    let main = format!("#weak:{}", state.config.matrix.server_name);
    let old = create_ok(
        &state,
        &alice,
        &json!({"room_version": "10", "room_alias_name": "weak"}),
    )
    .await;
    weaken(&state, &old, &alice.user_id).await;

    let new = upgrade_ok(&state, &alice, &old, &json!({"new_version": "11"})).await;

    assert_eq!(directory_room(&state, &main).await, new, "the alias moved");
    assert_eq!(
        current(&state, &old, "m.room.canonical_alias", "").await,
        json!({"alias": main}),
        "the old room's event was left as it was"
    );
    assert_eq!(
        current(&state, &old, "m.room.tombstone", "").await["replacement_room"],
        json!(new),
        "the tombstone was sent all the same"
    );
}

#[tokio::test]
async fn a_room_without_aliases_gets_no_alias_event() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "ua_none").await;
    let old = create_ok(&state, &alice, &json!({"room_version": "10"})).await;

    let _new = upgrade_ok(&state, &alice, &old, &json!({"new_version": "11"})).await;

    let kinds: Vec<String> = event_order(&state, &old)
        .await
        .into_iter()
        .map(|(kind, _key)| kind)
        .collect();
    assert!(
        !kinds.iter().any(|kind| kind == "m.room.canonical_alias"),
        "no canonical alias event: {kinds:?}"
    );
}

//! Tests of the public room directory, through the whole client router.

use axum::http::StatusCode;
use serde_json::{Value, json};

use super::tests::{call, make_admin, make_room, quiet_state};
use crate::{
    matrix::ephemeral::fixtures::{Signed, join, signed},
    state::AppState,
};

/// The path of a room's directory visibility.
fn visibility_uri(room: &str) -> String {
    format!(
        "/v3/directory/list/room/{}",
        room.replace('!', "%21").replace(':', "%3A")
    )
}

/// `PUT`s the visibility of `room` as `who`.
async fn put_visibility(
    state: &AppState,
    who: &Signed,
    room: &str,
    visibility: &str,
) -> (StatusCode, Value) {
    call(
        state,
        "PUT",
        &visibility_uri(room),
        Some(who),
        Some(&json!({"visibility": visibility})),
    )
    .await
}

/// Reads the visibility of `room` without a token.
async fn visibility_of(state: &AppState, room: &str) -> (StatusCode, Value) {
    call(state, "GET", &visibility_uri(room), None, None).await
}

/// Reads the directory at `GET /v3/publicRooms{query}` without a token.
async fn list_get(state: &AppState, query: &str) -> (StatusCode, Value) {
    call(state, "GET", &format!("/v3/publicRooms{query}"), None, None).await
}

/// Reads the directory by `POST` as `who`.
async fn list_post(state: &AppState, who: &Signed, body: &Value) -> (StatusCode, Value) {
    call(state, "POST", "/v3/publicRooms", Some(who), Some(body)).await
}

/// The room IDs of a `/publicRooms` answer, in order.
fn ids(answer: &Value) -> Vec<String> {
    answer["chunk"]
        .as_array()
        .expect("the answer has a chunk")
        .iter()
        .map(|room| room["room_id"].as_str().expect("a room ID").to_owned())
        .collect()
}

/// A published room made by `who` with `body` merged over `visibility: public`.
async fn public_room(state: &AppState, who: &Signed, body: &Value) -> String {
    let mut full = json!({"visibility": "public"});
    for (key, value) in body.as_object().expect("an object") {
        full[key] = value.clone();
    }
    make_room(state, who, &full).await
}

#[tokio::test]
async fn a_room_is_published_and_unpublished() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "pub_toggle").await;
    let room = make_room(&state, &alice, &json!({})).await;

    let (_, before) = visibility_of(&state, &room).await;
    let (put, put_body) = put_visibility(&state, &alice, &room, "public").await;
    let (_, after) = visibility_of(&state, &room).await;
    let (_, listed) = list_get(&state, "").await;
    let (back, _) = put_visibility(&state, &alice, &room, "private").await;
    let (_, unpublished) = visibility_of(&state, &room).await;
    let (_, gone) = list_get(&state, "").await;

    assert_eq!(before, json!({"visibility": "private"}), "private at first");
    assert_eq!((put, put_body), (StatusCode::OK, json!({})), "published");
    assert_eq!(after, json!({"visibility": "public"}), "now public");
    assert_eq!(ids(&listed), [room], "listed");
    assert_eq!(back, StatusCode::OK, "unpublished");
    assert_eq!(
        unpublished,
        json!({"visibility": "private"}),
        "private again"
    );
    assert!(ids(&gone).is_empty(), "no longer listed");
}

#[tokio::test]
async fn publishing_needs_the_power_over_the_canonical_alias_or_admin() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "pub_perm_a").await;
    let bob = signed(db.pool(), &state, "pub_perm_b").await;
    let carol = signed(db.pool(), &state, "pub_perm_c").await;
    let admin = signed(db.pool(), &state, "pub_perm_admin").await;
    make_admin(&state, "pub_perm_admin").await;
    let room = make_room(
        &state,
        &alice,
        &json!({"power_level_content_override": {"users": {carol.user_id.clone(): 50}}}),
    )
    .await;
    join(db.pool(), &room, &bob.user_id).await;
    join(db.pool(), &room, &carol.user_id).await;

    let (powerless, body) = put_visibility(&state, &bob, &room, "public").await;
    let (moderator, _) = put_visibility(&state, &carol, &room, "public").await;
    let (outsider, _) = put_visibility(&state, &admin, &room, "private").await;
    let (_, now) = visibility_of(&state, &room).await;

    assert_eq!(powerless, StatusCode::FORBIDDEN, "a powerless member");
    assert_eq!(body["errcode"], "M_FORBIDDEN", "errcode");
    assert_eq!(moderator, StatusCode::OK, "a moderator");
    assert_eq!(outsider, StatusCode::OK, "an admin outside the room");
    assert_eq!(
        now,
        json!({"visibility": "private"}),
        "the admin's change stuck"
    );
}

#[tokio::test]
async fn visibility_requests_that_make_no_sense_are_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "pub_bad").await;
    let room = make_room(&state, &alice, &json!({})).await;

    let (unknown, unknown_body) =
        put_visibility(&state, &alice, "!nowhere:example.test", "public").await;
    let (word, word_body) = put_visibility(&state, &alice, &room, "hidden").await;
    let (read, _) = visibility_of(&state, "!nowhere:example.test").await;
    let (anonymous, _) = call(
        &state,
        "PUT",
        &visibility_uri(&room),
        None,
        Some(&json!({"visibility": "public"})),
    )
    .await;

    assert_eq!(unknown, StatusCode::NOT_FOUND, "an unknown room");
    assert_eq!(unknown_body["errcode"], "M_NOT_FOUND", "its errcode");
    assert_eq!(word, StatusCode::BAD_REQUEST, "an unknown visibility");
    assert_eq!(word_body["errcode"], "M_INVALID_PARAM", "its errcode");
    assert_eq!(read, StatusCode::NOT_FOUND, "reading an unknown room");
    assert_eq!(anonymous, StatusCode::UNAUTHORIZED, "PUT needs a token");
}

#[tokio::test]
async fn the_list_has_the_fields_and_the_order() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "pub_order").await;
    let busy = public_room(
        &state,
        &alice,
        &json!({
            "name": "Busy",
            "topic": "Lots of people",
            "room_alias_name": "busy",
            "initial_state": [{
                "type": "m.room.history_visibility",
                "content": {"history_visibility": "world_readable"},
            }],
        }),
    )
    .await;
    join(db.pool(), &busy, "@x:far.test").await;
    join(db.pool(), &busy, "@y:far.test").await;
    let first = public_room(&state, &alice, &json!({})).await;
    let second = public_room(&state, &alice, &json!({})).await;
    let _unlisted = make_room(&state, &alice, &json!({})).await;
    let mut tied = [first, second];
    tied.sort();

    let (status, answer) = list_get(&state, "").await;

    assert_eq!(status, StatusCode::OK, "answers: {answer}");
    let order: Vec<String> = std::iter::once(busy.clone()).chain(tied).collect();
    assert_eq!(ids(&answer), order, "most members first, then by room ID");
    assert_eq!(answer["total_room_count_estimate"], 3, "the estimate");
    let top = &answer["chunk"][0];
    assert_eq!(
        *top,
        json!({
            "room_id": busy,
            "name": "Busy",
            "topic": "Lots of people",
            "canonical_alias": format!("#busy:{}", state.config.matrix.server_name),
            "num_joined_members": 3,
            "world_readable": true,
            "guest_can_join": false,
            "join_rule": "public",
        }),
        "every field, and none for what the room lacks"
    );
    assert!(answer.get("next_batch").is_none(), "one page");
    assert!(answer.get("prev_batch").is_none(), "the first page");
}

#[tokio::test]
async fn a_published_invite_only_room_shows_its_join_rule() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "pub_rules").await;
    let room = public_room(&state, &alice, &json!({"preset": "private_chat"})).await;

    let (_, answer) = list_get(&state, "").await;

    assert_eq!(ids(&answer), [room], "listed because it is published");
    assert_eq!(answer["chunk"][0]["join_rule"], "invite", "the join rule");
    assert_eq!(
        answer["chunk"][0]["guest_can_join"], true,
        "guests may join"
    );
}

#[tokio::test]
async fn search_matches_name_topic_and_alias_without_case() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "pub_search").await;
    let named = public_room(&state, &alice, &json!({"name": "Rust Lovers"})).await;
    let topical = public_room(&state, &alice, &json!({"topic": "all about RUST"})).await;
    let aliased = public_room(&state, &alice, &json!({"room_alias_name": "crustacean"})).await;
    let other = public_room(&state, &alice, &json!({"name": "Gardening"})).await;
    let mut wanted = [named, topical, aliased];
    wanted.sort();

    let (status, found) = list_post(
        &state,
        &alice,
        &json!({"filter": {"generic_search_term": "rUsT"}}),
    )
    .await;
    let (_, none) = list_post(
        &state,
        &alice,
        &json!({"filter": {"generic_search_term": "nothing like it"}}),
    )
    .await;
    let (_, wildcard) = list_post(
        &state,
        &alice,
        &json!({"filter": {"generic_search_term": "%"}}),
    )
    .await;
    let (_, blank) = list_post(
        &state,
        &alice,
        &json!({"filter": {"generic_search_term": " "}}),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "answers: {found}");
    let mut got = ids(&found);
    got.sort();
    assert_eq!(got, wanted, "name, topic and alias, in any case");
    assert!(!got.contains(&other), "the gardening room is not found");
    assert!(ids(&none).is_empty(), "no match");
    assert!(ids(&wildcard).is_empty(), "a percent sign is literal");
    assert_eq!(ids(&blank).len(), 4, "a blank term finds everything");
}

#[tokio::test]
async fn room_types_filter_the_list() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "pub_types").await;
    let space = public_room(
        &state,
        &alice,
        &json!({"creation_content": {"type": "m.space"}}),
    )
    .await;
    let plain = public_room(&state, &alice, &json!({})).await;

    let (_, spaces) = list_post(
        &state,
        &alice,
        &json!({"filter": {"room_types": ["m.space"]}}),
    )
    .await;
    let (_, untyped) = list_post(&state, &alice, &json!({"filter": {"room_types": [null]}})).await;
    let (_, both) = list_post(
        &state,
        &alice,
        &json!({"filter": {"room_types": [null, "m.space"]}}),
    )
    .await;

    assert_eq!(ids(&spaces), [space], "only the space");
    assert_eq!(
        spaces["chunk"][0]["room_type"], "m.space",
        "its type is shown"
    );
    assert_eq!(ids(&untyped), [plain], "only the room without a type");
    assert_eq!(ids(&both).len(), 2, "either");
}

#[tokio::test]
async fn pages_are_linked_by_tokens() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "pub_pages").await;
    let one = public_room(&state, &alice, &json!({})).await;
    let two = public_room(&state, &alice, &json!({})).await;
    let three = public_room(&state, &alice, &json!({})).await;
    join(db.pool(), &three, "@x:far.test").await;
    join(db.pool(), &three, "@y:far.test").await;
    join(db.pool(), &two, "@x:far.test").await;

    let (_, page_one) = list_get(&state, "?limit=1").await;
    let next = page_one["next_batch"]
        .as_str()
        .expect("a next page")
        .to_owned();
    let (_, page_two) = list_get(&state, &format!("?limit=1&since={next}")).await;
    let next_two = page_two["next_batch"]
        .as_str()
        .expect("a third page")
        .to_owned();
    let prev_two = page_two["prev_batch"]
        .as_str()
        .expect("a previous page")
        .to_owned();
    let (_, page_three) = list_get(&state, &format!("?limit=1&since={next_two}")).await;
    let (_, back) = list_get(&state, &format!("?limit=1&since={prev_two}")).await;
    let (_, posted) = list_post(&state, &alice, &json!({"limit": 2, "since": next})).await;

    assert_eq!(
        ids(&page_one),
        std::slice::from_ref(&three),
        "the busiest room first"
    );
    assert!(
        page_one.get("prev_batch").is_none(),
        "nothing before the first page"
    );
    assert_eq!(ids(&page_two), std::slice::from_ref(&two), "then the next");
    assert_eq!(
        ids(&page_three),
        std::slice::from_ref(&one),
        "then the last"
    );
    assert!(
        page_three.get("next_batch").is_none(),
        "nothing after the last page"
    );
    assert_eq!(ids(&back), [three], "prev_batch returns to the first page");
    assert_eq!(ids(&posted), [two, one], "POST pages too");
    assert_eq!(page_one["total_room_count_estimate"], 3, "the estimate");
}

#[tokio::test]
async fn a_bad_token_or_query_is_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());

    let (token, token_body) = list_get(&state, "?since=garbage").await;
    let (limit, _) = list_get(&state, "?limit=many").await;

    assert_eq!(token, StatusCode::BAD_REQUEST, "a token nobody issued");
    assert_eq!(token_body["errcode"], "M_INVALID_PARAM", "its errcode");
    assert_eq!(limit, StatusCode::BAD_REQUEST, "a limit that is no number");
}

#[tokio::test]
async fn the_post_needs_a_token_and_the_get_does_not() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());

    let (anonymous, body) = call(&state, "POST", "/v3/publicRooms", None, Some(&json!({}))).await;
    let (get, _) = list_get(&state, "").await;

    assert_eq!(anonymous, StatusCode::UNAUTHORIZED, "POST without a token");
    assert_eq!(body["errcode"], "M_MISSING_TOKEN", "its errcode");
    assert_eq!(get, StatusCode::OK, "GET without a token");
}

#[tokio::test]
async fn our_own_server_name_stays_local() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "pub_remote").await;
    let room = public_room(&state, &alice, &json!({})).await;
    let ours = state.config.matrix.server_name.clone();

    let (own, own_answer) = list_get(&state, &format!("?server={ours}")).await;
    let (upper, upper_answer) = list_get(&state, &format!("?server={}", ours.to_uppercase())).await;
    let (post, post_answer) = call(
        &state,
        "POST",
        &format!("/v3/publicRooms?server={ours}"),
        Some(&alice),
        Some(&json!({})),
    )
    .await;

    assert_eq!(own, StatusCode::OK, "our own name is fine");
    assert_eq!(ids(&own_answer), [room.as_str()], "the local list");
    assert_eq!(upper, StatusCode::OK, "in any case");
    assert_eq!(ids(&upper_answer), [room.as_str()], "the local list again");
    assert_eq!(post, StatusCode::OK, "by POST too");
    assert_eq!(ids(&post_answer), [room.as_str()], "the local list by POST");
}

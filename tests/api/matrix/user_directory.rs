//! The user directory over the whole router: who is visible through rooms.

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{Value, json};
use wired_be::{
    config::Toggle, http_client::HttpClient, matrix::state_handle::MatrixState, state::AppState,
    test_db::TestDb,
};

use crate::common::{
    self,
    matrix::{MatrixClient, TestApp, matrix_config, matrix_user},
};

/// [`matrix_config`] served with the Matrix state loaded, which making rooms needs.
async fn app_with_rooms(db: &TestDb) -> TestApp {
    let pool = db.pool().clone();
    let config = matrix_config();
    let http_client = HttpClient::new_for_tests("WiredBE user directory test");
    let matrix = MatrixState::load(&pool, &config.matrix, &http_client)
        .await
        .expect("the Matrix state loads");
    let state = AppState {
        http_client,
        matrix: Some(Arc::new(matrix)),
        ..common::test_app_state(pool.clone(), config)
    };
    TestApp {
        router: wired_be::app(state),
        pool,
    }
}

/// Creates a room with `body` as `who` and returns its ID.
async fn create(who: &MatrixClient, body: &Value) -> String {
    let (status, answer) = who.post("/v3/createRoom", body).await;
    assert_eq!(status, StatusCode::OK, "createRoom answers {answer}");
    answer["room_id"].as_str().expect("a room_id").to_owned()
}

/// `who` joins `room_id`.
async fn join(who: &MatrixClient, room_id: &str) {
    let (status, answer) = who
        .post(&format!("/v3/rooms/{room_id}/join"), &json!({}))
        .await;
    assert_eq!(status, StatusCode::OK, "join answers {answer}");
}

/// The user IDs `who` finds for `term`, in order.
async fn found(who: &MatrixClient, term: &str) -> Vec<String> {
    let (status, answer) = who
        .post("/v3/user_directory/search", &json!({"search_term": term}))
        .await;
    assert_eq!(status, StatusCode::OK, "search answers {answer}");
    answer["results"]
        .as_array()
        .expect("results is an array")
        .iter()
        .map(|user| user["user_id"].as_str().expect("a user_id").to_owned())
        .collect()
}

/// `who` against an app on the same database that searches every local user.
fn searching_all(who: &MatrixClient) -> MatrixClient {
    let mut config = matrix_config();
    config.matrix.user_directory_search_all_users = Toggle::new(true);
    let pool = who.app.pool.clone();
    MatrixClient {
        app: TestApp {
            router: common::test_app_with_config(pool.clone(), config),
            pool,
        },
        ..who.clone()
    }
}

#[tokio::test]
async fn users_are_found_through_shared_and_public_rooms() {
    let db = common::test_db().await;
    let app = app_with_rooms(&db).await;
    let seeker = matrix_user(&app, "udir_seeker").await;
    let mate = matrix_user(&app, "udir_mate").await;
    let open = matrix_user(&app, "udir_open").await;
    let loner = matrix_user(&app, "udir_loner").await;

    let private = create(
        &seeker,
        &json!({"preset": "private_chat", "invite": [mate.user_id]}),
    )
    .await;
    assert!(
        found(&seeker, "udir_mate").await.is_empty(),
        "an invite alone is not sharing a room"
    );
    join(&mate, &private).await;
    let _public = create(&open, &json!({"visibility": "public"})).await;

    assert_eq!(
        found(&seeker, "udir_mate").await,
        [mate.user_id.as_str()],
        "a shared private room"
    );
    assert_eq!(
        found(&seeker, "udir_open").await,
        [open.user_id.as_str()],
        "a public room"
    );
    assert!(
        found(&seeker, "udir_loner").await.is_empty(),
        "a user in no rooms"
    );
    assert!(
        found(&loner, "udir_mate").await.is_empty(),
        "the private room is nobody else's business"
    );
    assert_eq!(
        found(&searching_all(&seeker), "udir_loner").await,
        [loner.user_id.as_str()],
        "found again when every user is searched"
    );

    let remote = "@udir_remote:remote.example";
    sqlx::query(
        "INSERT INTO matrix_memberships
             (room_id, user_id, membership, event_id, stream_ordering, sender)
         VALUES ($1, $2, 'join', '$udir_remote', 1, $2)",
    )
    .bind(&private)
    .bind(remote)
    .execute(&app.pool)
    .await
    .map(drop)
    .expect("membership inserts");
    assert_eq!(
        found(&seeker, "udir_remote").await,
        [remote],
        "a remote user in a shared room"
    );
    assert!(
        found(&loner, "udir_remote").await.is_empty(),
        "but not to an outsider"
    );
}

/// Complement's `TestRoomSpecificUsername*`: the term `@user` finds only alice.
#[tokio::test]
async fn a_search_by_mxid_prefix_finds_only_the_user_in_a_public_room() {
    let db = common::test_db().await;
    let app = app_with_rooms(&db).await;
    let alice = matrix_user(&app, "user_1_alice").await;
    let bob = matrix_user(&app, "user_2_bob").await;
    let eve = matrix_user(&app, "user_3_eve").await;

    let renamed = alice
        .put(
            &format!("/v3/profile/{}/displayname", alice.user_id),
            &json!({"displayname": "Alice Cooper"}),
        )
        .await;
    assert_eq!(renamed.0, StatusCode::OK, "rename answers {}", renamed.1);
    let _public = create(&alice, &json!({"visibility": "public"})).await;
    let private = create(
        &bob,
        &json!({"visibility": "private", "invite": [alice.user_id]}),
    )
    .await;
    join(&alice, &private).await;
    let revealed = alice
        .put(
            &format!("/v3/rooms/{private}/state/m.room.member/{}", alice.user_id),
            &json!({"membership": "join", "displayname": "Freddy"}),
        )
        .await;
    assert_eq!(
        revealed.0,
        StatusCode::OK,
        "member update answers {}",
        revealed.1
    );

    assert_eq!(
        found(&eve, "@user").await,
        [alice.user_id.as_str()],
        "eve finds only alice"
    );
    assert_eq!(
        found(&bob, "@user").await,
        [alice.user_id.as_str()],
        "bob's private room does not make him find himself"
    );
    assert!(found(&eve, "Freddy").await.is_empty(), "room-specific name");
}

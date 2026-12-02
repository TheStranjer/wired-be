//! Forwarded activities over HTTP: a forwarder signs an origin's `Create`,
//! `Update` or `Delete`, the inbox answers `202`, and only what the origin
//! confirms is applied. Both servers are [`remote::MockPeer`]s.

#![cfg(test)]

use axum::{Router, http::StatusCode};
use serde_json::{Value, json};
use sqlx::PgPool;
use wired_be::{
    models::status::{self, Status},
    state::AppState,
};

use crate::{common, remote};

/// The origin's account: the author of every activity here.
const AUTHOR: &str = "ann";
/// The forwarder's account: the signer of every forwarded delivery.
const FORWARDER: &str = "fred";
/// The object name every scenario is about.
const NOTE: &str = "n1";

/// This instance and the two peers around it.
struct Scene {
    /// The test database's pool.
    pool: PgPool,
    /// The router under test.
    app: Router,
    /// The state its jobs run on.
    state: AppState,
    /// The author's server.
    origin: remote::MockPeer,
    /// The server passing the author's activities on.
    forwarder: remote::MockPeer,
}

impl Scene {
    /// A fresh instance over `pool` with its two peers.
    async fn new(pool: PgPool) -> Self {
        let (app, state) = remote::app_and_state(pool.clone());
        Self {
            pool,
            app,
            state,
            origin: remote::MockPeer::start().await,
            forwarder: remote::MockPeer::start().await,
        }
    }

    /// The author's note [`NOTE`] saying `content`, with `extra` merged over.
    fn note(&self, content: &str, extra: Value) -> Value {
        self.origin
            .note_document(NOTE, &self.origin.actor(AUTHOR), content, extra)
    }

    /// The author's activity of `kind`, named `name`, about `object`.
    fn activity(&self, kind: &str, name: &str, object: &Value) -> Value {
        self.origin
            .activity(kind, name, &self.origin.actor(AUTHOR), object)
    }

    /// The author's `Delete` of [`NOTE`], in the shape Mastodon forwards.
    fn delete(&self) -> Value {
        let id = self.origin.note(NOTE);
        self.activity("Delete", "gone", &json!({"id": id, "type": "Tombstone"}))
    }

    /// Stores [`NOTE`] saying `original`, delivered by its author.
    async fn store_note(&self) {
        let create = self.activity("Create", "first", &self.note("original", json!({})));
        let author = self.origin.actor(AUTHOR);
        let answer = self
            .origin
            .deliver(&self.app, &author, remote::INBOX, &create)
            .await;
        common::assert_answer(&answer, StatusCode::ACCEPTED, "the author's Create");
        let _drained = common::run_all_jobs(&self.state).await;
        assert!(self.stored().await.is_some(), "the note is stored");
    }

    /// Delivers `activity` under the forwarder's signature and drains the
    /// queue.
    async fn forward(&self, activity: &Value) {
        let signer = self.forwarder.actor(FORWARDER);
        let answer = self
            .forwarder
            .deliver(&self.app, &signer, remote::INBOX, activity)
            .await;
        common::assert_answer(&answer, StatusCode::ACCEPTED, "the forwarded delivery");
        let _drained = common::run_all_jobs(&self.state).await;
    }

    /// The stored row of [`NOTE`], tombstone included.
    async fn stored(&self) -> Option<Status> {
        status::get_by_uri(&self.pool, &self.origin.note(NOTE))
            .await
            .expect("the status read runs")
    }

    /// The stored row of [`NOTE`], which must be there and live.
    async fn live(&self) -> Status {
        let row = self.stored().await.expect("the note is stored");
        assert!(row.deleted_at.is_none(), "and live");
        row
    }
}

/// The regression: a forwarded `Delete` the origin confirms with a 410
/// withdraws the stored copy.
#[tokio::test]
async fn a_forwarded_delete_of_a_gone_note_deletes_the_copy() {
    let db = common::test_db().await;
    let scene = Scene::new(db.pool().clone()).await;
    scene.store_note().await;
    scene.origin.serve_gone(NOTE);

    scene.forward(&scene.delete()).await;

    let row = scene.stored().await.expect("the tombstone stays");
    assert!(row.deleted_at.is_some(), "the status is soft-deleted");
}

#[tokio::test]
async fn a_forwarded_delete_of_a_note_still_served_keeps_it() {
    let db = common::test_db().await;
    let scene = Scene::new(db.pool().clone()).await;
    scene.store_note().await;
    scene
        .origin
        .serve_note(NOTE, scene.note("original", json!({})));
    let before = scene.origin.note_fetches();

    scene.forward(&scene.delete()).await;

    assert_eq!(
        scene.origin.note_fetches(),
        before + 1,
        "the origin was asked"
    );
    let _row = scene.live().await;
}

#[tokio::test]
async fn a_forwarded_delete_of_an_unknown_note_fetches_nothing() {
    let db = common::test_db().await;
    let scene = Scene::new(db.pool().clone()).await;
    scene.origin.serve_gone(NOTE);

    scene.forward(&scene.delete()).await;

    assert_eq!(scene.origin.note_fetches(), 0, "the origin was not asked");
    assert!(scene.stored().await.is_none(), "and nothing was written");
}

#[tokio::test]
async fn a_forwarded_create_stores_the_origins_content() {
    let db = common::test_db().await;
    let scene = Scene::new(db.pool().clone()).await;
    scene
        .origin
        .serve_note(NOTE, scene.note("from the origin", json!({})));
    let forged = scene.activity("Create", "fwd", &scene.note("forged", json!({})));

    scene.forward(&forged).await;

    let row = scene.live().await;
    assert!(row.content.contains("from the origin"), "{}", row.content);
    assert!(!row.content.contains("forged"), "{}", row.content);
}

#[tokio::test]
async fn a_forwarded_create_of_anothers_note_stores_nothing() {
    let db = common::test_db().await;
    let scene = Scene::new(db.pool().clone()).await;
    let other = json!({"attributedTo": scene.origin.actor("someone")});
    scene.origin.serve_note(NOTE, scene.note("theirs", other));
    let claimed = scene.activity("Create", "fwd", &scene.note("theirs", json!({})));

    scene.forward(&claimed).await;

    assert_eq!(scene.origin.note_fetches(), 1, "the origin was asked");
    assert!(scene.stored().await.is_none(), "and nothing was stored");
}

#[tokio::test]
async fn a_forwarded_update_applies_the_origins_content() {
    let db = common::test_db().await;
    let scene = Scene::new(db.pool().clone()).await;
    scene.store_note().await;
    let updated = json!({"updated": "2026-11-03T00:00:00Z"});
    scene
        .origin
        .serve_note(NOTE, scene.note("edited", updated.clone()));
    let forged = scene.activity("Update", "edit", &scene.note("forged", updated));

    scene.forward(&forged).await;

    let row = scene.live().await;
    assert!(row.content.contains("edited"), "{}", row.content);
}

#[tokio::test]
async fn a_forwarded_delete_across_hosts_is_ignored_without_a_fetch() {
    let db = common::test_db().await;
    let scene = Scene::new(db.pool().clone()).await;
    scene.store_note().await;
    scene.origin.serve_gone(NOTE);
    let before = scene.origin.note_fetches();
    let foreign = json!({
        "id": "https://elsewhere.example/activities/delete",
        "type": "Delete",
        "actor": "https://elsewhere.example/users/ann",
        "object": scene.origin.note(NOTE),
    });

    scene.forward(&foreign).await;

    assert_eq!(scene.origin.note_fetches(), before, "nothing was fetched");
    let _row = scene.live().await;
}

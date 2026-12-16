//! Tests of the engagement refresh over a loopback mock origin.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Router,
    extract::State,
    http::{StatusCode, Uri, header},
    response::{IntoResponse as _, Response},
};
use serde_json::{Value, json};
use sqlx::PgPool;

use super::*;
use crate::{
    config::{Config, TEST_BASE_URL},
    jobs::{QUEUE_CONNECTED, QUEUE_DEFAULT, scheduler::periodic_jobs},
    models::{
        job::{NewJob, enqueue_batch},
        post_rank::{self, PostRankBase},
        status::{self, NewStatus},
        user::{self, NewUser, User},
    },
    services::{
        config_registry::{GROUP_WIRED, KEY_CONNECTED, KEY_PEER_CRAWL},
        runtime_config,
    },
    test_server::{bind, origin, spawn},
    test_support::broken_state,
};

/// The host the mock origin answers on.
const HOST: &str = "127.0.0.1";

/// The status and body the mock answers each path with.
type Answers = Arc<Mutex<HashMap<String, (StatusCode, String)>>>;

/// What the mock origin answers, and the paths it was asked for.
#[derive(Clone, Debug)]
struct Origin {
    /// The `http://{addr}` origin of the mock.
    base: String,
    /// The answer of each path; any other is a 404.
    answers: Answers,
    /// The paths asked for, in order.
    hits: Arc<Mutex<Vec<String>>>,
}

impl Origin {
    /// Starts a mock that answers nothing yet.
    async fn start() -> Self {
        let listener = bind().await;
        let mock = Self {
            base: origin(&listener),
            answers: Arc::default(),
            hits: Arc::default(),
        };
        let app = Router::new().fallback(serve).with_state(mock.clone());
        let _server = spawn(listener, app);
        mock
    }

    /// The URL of `path` on this origin.
    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    /// Makes `path` answer `status` and `body`.
    fn answer(&self, path: &str, status: StatusCode, body: &Value) {
        let _previous = self
            .answers
            .lock()
            .expect("the answers lock")
            .insert(path.to_owned(), (status, body.to_string()));
    }

    /// The paths asked for so far.
    fn hits(&self) -> Vec<String> {
        self.hits.lock().expect("the hits lock").clone()
    }

    /// A bare `Note` named `name`, by this origin's `alice`.
    fn note(&self, name: &str) -> Value {
        json!({
            "@context": "https://www.w3.org/ns/activitystreams",
            "type": "Note",
            "id": self.url(&format!("/notes/{name}")),
            "attributedTo": self.url("/users/alice"),
            "content": "<p>hello</p>",
        })
    }

    /// Serves `name` as `Mastodon` does, with `likes` and `shares` totals.
    fn serve_note(&self, name: &str, likes: u32, shares: u32) {
        let mut note = self.note(name);
        note["likes"] = json!({"type": "Collection", "totalItems": likes});
        note["shares"] = json!({"type": "Collection", "totalItems": shares});
        self.answer(&format!("/notes/{name}"), StatusCode::OK, &note);
    }

    /// Serves `name` as `Pleroma` does with a reply limit of 0: a bare `replies` URL.
    fn serve_pleroma_note(&self, name: &str, replies: &str) {
        let mut note = self.note(name);
        note["replies"] = json!(replies);
        self.answer(&format!("/notes/{name}"), StatusCode::OK, &note);
    }

    /// Serves the replies collection of `name`, holding seven replies.
    fn serve_replies(&self, name: &str, status: StatusCode) {
        let path = format!("/notes/{name}/replies");
        let collection = json!({
            "id": self.url(&path),
            "type": "OrderedCollection",
            "totalItems": 7,
        });
        self.answer(&path, status, &collection);
    }
}

/// Records the hit and answers the path's document.
async fn serve(State(mock): State<Origin>, uri: Uri) -> Response {
    let path = uri.path().to_owned();
    mock.hits.lock().expect("the hits lock").push(path.clone());
    let answer = mock
        .answers
        .lock()
        .expect("the answers lock")
        .get(&path)
        .cloned();
    let Some((status, body)) = answer else {
        return StatusCode::NOT_FOUND.into_response();
    };
    (
        status,
        [(header::CONTENT_TYPE, "application/activity+json")],
        body,
    )
        .into_response()
}

/// The state, the mock origin and its author, with the statuses seeded so far.
#[derive(Debug)]
struct Rig {
    /// The state under test.
    state: AppState,
    /// The mock origin.
    mock: Origin,
    /// The mirrored account that wrote every seeded post.
    author: User,
    /// Every status seeded, none of which the job may delete.
    seeded: Vec<Uuid>,
}

impl Rig {
    /// A rig over `pool`, in crawl mode, with a started mock and its author.
    async fn new(pool: PgPool) -> Self {
        let mock = Origin::start().await;
        let new = NewUser {
            nickname: format!("alice@{HOST}"),
            ap_id: mock.url("/users/alice"),
            domain: Some(HOST.to_owned()),
            ..NewUser::default()
        };
        let author = user::insert(&pool, &new).await.expect("the author inserts");
        let rig = Self {
            state: AppState::for_tests(pool, Config::for_tests()),
            mock,
            author,
            seeded: Vec::new(),
        };
        rig.mode("crawl").await;
        rig
    }

    /// Stores `mode` as the `:connected` mode.
    async fn mode(&self, mode: &str) {
        let value = json!({"mode": mode});
        runtime_config::write(&self.state.db, GROUP_WIRED, KEY_CONNECTED, &value)
            .await
            .expect("the mode is stored");
    }

    /// Stores a public remote post whose object id is `uri`.
    async fn status_at(&mut self, uri: String) -> Uuid {
        let new = NewStatus {
            uri: Some(uri),
            user_id: self.author.id,
            content: "<p>from elsewhere</p>".to_owned(),
            local: false,
            ..NewStatus::default()
        };
        let stored = status::insert(&self.state.db, TEST_BASE_URL, &new)
            .await
            .expect("the mirrored post inserts");
        self.seeded.push(stored.id);
        stored.id
    }

    /// Stores the mock's post `name`.
    async fn status(&mut self, name: &str) -> Uuid {
        let uri = self.mock.url(&format!("/notes/{name}"));
        self.status_at(uri).await
    }

    /// Runs one refresh.
    async fn run(&self) -> RefreshReport {
        refresh(&self.state).await.expect("the refresh runs")
    }

    /// Re-reads one post with no host claimed yet.
    async fn run_one(&self, id: Uuid) -> Outcome {
        refresh_one(&self.state, id, &mut HashSet::new())
            .await
            .expect("the re-read runs")
    }

    /// The rank row of status `id`, if any.
    async fn rank(&self, id: Uuid) -> Option<PostRankBase> {
        post_rank::get(&self.state.db, id)
            .await
            .expect("the rank row reads")
    }

    /// When the post is next due, `None` for a post never scheduled.
    async fn next_refresh(&self, id: Uuid) -> Option<chrono::DateTime<Utc>> {
        self.rank(id).await.expect("ranked").next_refresh_at
    }

    /// Seconds from now until the post is next due.
    async fn due_in(&self, id: Uuid) -> f64 {
        sqlx::query_scalar::<_, f64>(
            "SELECT EXTRACT(EPOCH FROM next_refresh_at - now())::double precision
               FROM post_rank_base WHERE status_id = $1",
        )
        .bind(id)
        .fetch_one(&self.state.db)
        .await
        .expect("the post is scheduled")
    }

    /// The stored remote favourites and replies totals of status `id`.
    async fn totals(&self, id: Uuid) -> (Option<i32>, Option<i32>) {
        sqlx::query_as::<_, (Option<i32>, Option<i32>)>(
            "SELECT remote_favourites_count, remote_replies_count FROM statuses WHERE id = $1",
        )
        .bind(id)
        .fetch_one(&self.state.db)
        .await
        .expect("the status reads")
    }

    /// Sets the likes of the rank row of `id`, which moves its `base`.
    async fn set_likes(&self, id: Uuid, likes: i32) {
        let changed = sqlx::query("UPDATE post_rank_base SET likes = $2 WHERE status_id = $1")
            .bind(id)
            .bind(likes)
            .execute(&self.state.db)
            .await
            .expect("the likes are set")
            .rows_affected();
        assert_eq!(changed, 1, "one rank row moved");
    }

    /// Back-dates the post's schedule and every host's last request.
    async fn make_due(&self, id: Uuid) {
        sqlx::query(
            "UPDATE post_rank_base SET next_refresh_at = now() - interval '1 minute'
              WHERE status_id = $1",
        )
        .bind(id)
        .execute(&self.state.db)
        .await
        .map(drop)
        .expect("the schedule is back-dated");
        sqlx::query("UPDATE crawl_peers SET last_request_at = NULL")
            .execute(&self.state.db)
            .await
            .map(drop)
            .expect("the spacing is cleared");
    }

    /// Stores `value` as the peer crawl settings.
    async fn settings(&self, value: Value) {
        runtime_config::write(&self.state.db, GROUP_WIRED, KEY_PEER_CRAWL, &value)
            .await
            .expect("the settings are stored");
    }

    /// Asserts that every seeded status is still stored and live.
    async fn assert_statuses_kept(&self) {
        let kept = sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM statuses WHERE id = ANY($1) AND deleted_at IS NULL",
        )
        .bind(self.seeded.as_slice())
        .fetch_one(&self.state.db)
        .await
        .expect("the statuses count");
        assert_eq!(
            kept,
            i64::try_from(self.seeded.len()).expect("a small count"),
            "the refresh never deletes a status"
        );
    }
}

/// A report of one post read, `changed` saying whether its totals moved.
fn one_read(changed: u32) -> RefreshReport {
    RefreshReport {
        refreshed: 1,
        changed,
        ..RefreshReport::default()
    }
}

/// New totals are stored, reach the rank row and schedule the next read.
#[tokio::test]
async fn a_refresh_stores_new_totals_and_reranks() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut rig = Rig::new(db.pool().clone()).await;
    let id = rig.status("a").await;
    rig.mock.serve_note("a", 12, 3);

    let report = rig.run().await;

    assert_eq!(report, one_read(1), "one post read and changed");
    let rank = rig.rank(id).await.expect("still ranked");
    assert_eq!(rank.likes, 12, "the rank row was recomputed");
    assert_eq!(rank.boosts, 3, "shares too");
    assert!(rank.next_refresh_at.is_some(), "the next read is scheduled");
    rig.assert_statuses_kept().await;
}

/// A second read of the same totals changes nothing.
#[tokio::test]
async fn unchanged_totals_change_nothing() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut rig = Rig::new(db.pool().clone()).await;
    let id = rig.status("a").await;
    rig.mock.serve_note("a", 12, 3);
    assert_eq!(rig.run().await, one_read(1), "the first run");
    rig.make_due(id).await;

    let report = rig.run().await;

    assert_eq!(report, one_read(0), "read again, nothing moved");
    rig.assert_statuses_kept().await;
}

/// A bare `replies` URL on the same host is read for its total.
#[tokio::test]
async fn a_bare_replies_url_is_fetched_for_its_total() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut rig = Rig::new(db.pool().clone()).await;
    let id = rig.status("p").await;
    let replies = rig.mock.url("/notes/p/replies");
    rig.mock.serve_pleroma_note("p", &replies);
    rig.mock.serve_replies("p", StatusCode::OK);

    let report = rig.run().await;

    assert_eq!(report, one_read(1), "one post read and changed");
    assert_eq!(
        rig.totals(id).await,
        (None, Some(7)),
        "the collection's total"
    );
    rig.assert_statuses_kept().await;
}

/// A replies collection elsewhere is left alone.
#[tokio::test]
async fn a_replies_collection_on_another_host_is_not_fetched() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut rig = Rig::new(db.pool().clone()).await;
    let id = rig.status("p").await;
    let elsewhere = rig.mock.url("/notes/p/replies").replace(HOST, "localhost");
    rig.mock.serve_pleroma_note("p", &elsewhere);
    rig.mock.serve_replies("p", StatusCode::OK);

    let report = rig.run().await;

    assert_eq!(report, one_read(0), "read, with nothing to store");
    assert_eq!(rig.totals(id).await, (None, None), "no total");
    assert_eq!(rig.mock.hits(), ["/notes/p"], "only the note was asked for");
    rig.assert_statuses_kept().await;
}

/// A collection that cannot be read leaves the replies total unreported.
#[tokio::test]
async fn an_unreadable_replies_collection_leaves_replies_unreported() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut rig = Rig::new(db.pool().clone()).await;
    let id = rig.status("p").await;
    let replies = rig.mock.url("/notes/p/replies");
    rig.mock.serve_pleroma_note("p", &replies);
    rig.mock
        .serve_replies("p", StatusCode::INTERNAL_SERVER_ERROR);

    let report = rig.run().await;

    assert_eq!(report, one_read(0), "the note itself was read");
    assert_eq!(rig.totals(id).await, (None, None), "no total");
    assert_eq!(rig.mock.hits().len(), 2, "the collection was asked for");
    rig.assert_statuses_kept().await;
}

/// A 410 or 404 drops the rank row and keeps the status.
#[tokio::test]
async fn a_gone_post_loses_its_rank_row_but_not_its_status() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut rig = Rig::new(db.pool().clone()).await;
    let gone = rig.status("gone").await;
    let missing = rig.status("missing").await;
    rig.mock.answer("/notes/gone", StatusCode::GONE, &json!({}));

    let report = rig.run().await;

    assert_eq!(report.dropped, 2, "both were dropped");
    assert_eq!(rig.rank(gone).await, None, "the 410 lost its rank row");
    assert_eq!(rig.rank(missing).await, None, "the 404 lost its rank row");
    rig.assert_statuses_kept().await;
}

/// A document attributed to another account says nothing about the post.
#[tokio::test]
async fn a_document_by_someone_else_is_ignored() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut rig = Rig::new(db.pool().clone()).await;
    let id = rig.status("a").await;
    let mut note = rig.mock.note("a");
    note["attributedTo"] = json!(rig.mock.url("/users/mallory"));
    note["likes"] = json!({"totalItems": 99});
    rig.mock.answer("/notes/a", StatusCode::OK, &note);

    let report = rig.run().await;

    assert_eq!(report.failed, 1, "counted as failed");
    assert_eq!(rig.totals(id).await, (None, None), "nothing stored");
    assert!(rig.next_refresh(id).await.is_some(), "still scheduled");
    rig.assert_statuses_kept().await;
}

/// The interval shrinks with engagement, grows with age and stays in bounds.
#[tokio::test]
async fn strong_young_posts_come_due_sooner() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut rig = Rig::new(db.pool().clone()).await;
    let weak = rig.status("weak").await;
    let strong = rig.status("strong").await;
    let old = rig.status("old").await;
    for name in ["weak", "strong", "old"] {
        let note = rig.mock.note(name);
        rig.mock
            .answer(&format!("/notes/{name}"), StatusCode::OK, &note);
    }
    rig.set_likes(strong, 50).await;
    sqlx::query(
        "UPDATE post_rank_base SET posted_at = now() - CASE WHEN status_id = $1
             THEN interval '47 hours' ELSE interval '1 hour' END",
    )
    .bind(old)
    .execute(&rig.state.db)
    .await
    .map(drop)
    .expect("the posts are aged");

    assert_eq!(rig.run().await.refreshed, 3, "all three are read");

    let weak_due = rig.due_in(weak).await;
    let strong_due = rig.due_in(strong).await;
    assert!(strong_due < weak_due, "engagement shortens the interval");
    assert!(
        strong_due > 290.0 && strong_due <= 300.0,
        "the floor, got {strong_due}"
    );
    assert!(
        weak_due > 960.0 && weak_due <= 976.0,
        "an hour-old post without engagement, got {weak_due}"
    );
    let old_due = rig.due_in(old).await;
    assert!(
        old_due > 3590.0 && old_due <= 3600.0,
        "the cap, got {old_due}"
    );
    rig.assert_statuses_kept().await;
}

/// A batch is the strongest posts plus a random share of the others.
///
/// The batch is checked where it is chosen: a run of ten real reads can stop
/// early under load (a yield, or one slow read backing the only host off), which
/// says nothing about which posts were picked.
#[tokio::test]
async fn the_sample_takes_its_share() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut rig = Rig::new(db.pool().clone()).await;
    let mut by_likes = Vec::new();
    for likes in 0..20 {
        let id = rig.status(&format!("n{likes}")).await;
        rig.set_likes(id, likes).await;
        by_likes.push(id);
    }

    let batch = select_batch(&rig.state.db, 10, 0.3)
        .await
        .expect("the batch is chosen");

    assert_eq!(batch.len(), 10, "seven strongest and three sampled");
    let strongest: Vec<Uuid> = by_likes.iter().rev().take(7).copied().collect();
    assert_eq!(
        batch.get(..7),
        Some(strongest.as_slice()),
        "the strongest come first, strongest first"
    );
    let distinct: HashSet<&Uuid> = batch.iter().collect();
    assert_eq!(distinct.len(), 10, "each post once");
    assert!(
        batch.iter().all(|id| by_likes.contains(id)),
        "only seeded posts are picked"
    );
    rig.assert_statuses_kept().await;
}

/// The strong pass leaves a post that is not due alone.
#[tokio::test]
async fn not_due_posts_are_skipped_by_the_strong_pass() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut rig = Rig::new(db.pool().clone()).await;
    rig.settings(json!({"refresh_sample_ratio": 0.0})).await;
    let id = rig.status("a").await;
    rig.mock.serve_note("a", 1, 1);
    sqlx::query("UPDATE post_rank_base SET next_refresh_at = now() + interval '1 hour'")
        .execute(&rig.state.db)
        .await
        .map(drop)
        .expect("the post is put off");

    let report = rig.run().await;

    assert_eq!(report, RefreshReport::default(), "nothing is due");
    assert!(rig.mock.hits().is_empty(), "nothing was asked for");
    assert!(rig.rank(id).await.is_some(), "still ranked");
    rig.assert_statuses_kept().await;
}

/// A rejected host is never contacted, and its post is put off.
#[tokio::test]
async fn rejected_hosts_are_not_fetched() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut rig = Rig::new(db.pool().clone()).await;
    let id = rig.status("a").await;
    rig.mock.serve_note("a", 1, 1);
    sqlx::query("INSERT INTO instance_policy_domains (domain, action) VALUES ($1, 'reject')")
        .bind(HOST)
        .execute(&rig.state.db)
        .await
        .map(drop)
        .expect("the policy row inserts");

    let report = rig.run().await;

    assert_eq!(report, RefreshReport::default(), "nothing read");
    assert!(rig.mock.hits().is_empty(), "nothing was sent");
    assert!(rig.next_refresh(id).await.is_some(), "put off");
    rig.assert_statuses_kept().await;
}

/// Any mode but crawl, or a budget under one post per run, reads nothing.
#[tokio::test]
async fn outside_crawl_mode_nothing_is_refreshed() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut rig = Rig::new(db.pool().clone()).await;
    let _id = rig.status("a").await;
    rig.mock.serve_note("a", 1, 1);

    for mode in ["off", "passive"] {
        rig.mode(mode).await;
        assert_eq!(rig.run().await, RefreshReport::default(), "{mode}");
    }
    let removed = runtime_config::remove(&rig.state.db, GROUP_WIRED, KEY_CONNECTED)
        .await
        .expect("the row goes");
    assert!(removed, "a row was stored");
    assert_eq!(rig.run().await, RefreshReport::default(), "unset");
    rig.mode("crawl").await;
    rig.settings(json!({"refresh_hourly_budget": 11})).await;
    assert_eq!(rig.run().await, RefreshReport::default(), "no budget");

    assert!(rig.mock.hits().is_empty(), "nothing was sent");
    rig.assert_statuses_kept().await;
}

/// A backlog of other jobs makes the refresh stand aside.
#[tokio::test]
async fn a_busy_server_refreshes_nothing() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut rig = Rig::new(db.pool().clone()).await;
    let id = rig.status("a").await;
    rig.mock.serve_note("a", 1, 1);
    let jobs: Vec<NewJob<'_>> = std::iter::repeat_with(|| NewJob {
        queue: QUEUE_DEFAULT,
        kind: "test",
        args: json!({}),
        run_at: None,
        max_attempts: None,
        unique_key: None,
    })
    .take(100)
    .collect();
    let queued = enqueue_batch(&rig.state.db, &jobs)
        .await
        .expect("the jobs insert");
    assert_eq!(queued, 100, "the backlog is there");

    assert_eq!(rig.run().await, RefreshReport::default(), "nothing read");

    assert!(rig.mock.hits().is_empty(), "nothing was sent");
    assert_eq!(rig.next_refresh(id).await, None, "still due");
    rig.assert_statuses_kept().await;
}

/// With every background permit held, the run stops.
#[tokio::test]
async fn saturated_permits_refresh_nothing() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut rig = Rig::new(db.pool().clone()).await;
    let id = rig.status("a").await;
    rig.mock.serve_note("a", 1, 1);
    let _held = Arc::clone(&rig.state.background_fetches)
        .try_acquire_many_owned(2)
        .expect("both permits are free");

    let report = tokio::time::timeout(Duration::from_secs(10), rig.run())
        .await
        .expect("the run never waits for a permit");

    assert_eq!(report, RefreshReport::default(), "nothing read");
    assert!(rig.mock.hits().is_empty(), "nothing was sent");
    assert_eq!(rig.next_refresh(id).await, None, "still due");
    rig.assert_statuses_kept().await;
}

/// A server error backs the host off, for the rest of the run too.
#[tokio::test]
async fn a_failure_backs_the_host_off() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut rig = Rig::new(db.pool().clone()).await;
    for name in ["a", "b"] {
        let _id = rig.status(name).await;
        rig.mock.answer(
            &format!("/notes/{name}"),
            StatusCode::INTERNAL_SERVER_ERROR,
            &json!({}),
        );
    }

    let report = rig.run().await;

    assert_eq!(report.failed, 1, "the first read failed");
    assert_eq!(
        rig.mock.hits().len(),
        1,
        "the second post was not asked for"
    );
    let peer = crawl_peer::get(&rig.state.db, HOST)
        .await
        .expect("the peer reads")
        .expect("the claim stored the peer");
    assert_eq!(peer.failures, 1, "one failure recorded");
    rig.assert_statuses_kept().await;
}

/// A host asked a moment ago is left for later without rescheduling.
#[tokio::test]
async fn a_spaced_host_is_skipped_without_rescheduling() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut rig = Rig::new(db.pool().clone()).await;
    let id = rig.status("a").await;
    let claimed = crawl_peer::try_claim(&rig.state.db, HOST)
        .await
        .expect("the claim runs");
    assert!(claimed, "the host was free");

    assert_eq!(rig.run_one(id).await, Outcome::Skipped, "spaced");

    assert!(rig.mock.hits().is_empty(), "nothing was sent");
    assert_eq!(rig.next_refresh(id).await, None, "not rescheduled");
    rig.assert_statuses_kept().await;
}

/// An unknown status and one without an HTTP id are skipped.
#[tokio::test]
async fn a_post_without_a_readable_origin_is_skipped() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut rig = Rig::new(db.pool().clone()).await;
    let opaque = rig.status_at("urn:uuid:not-fetchable".to_owned()).await;

    assert_eq!(
        rig.run_one(Uuid::now_v7()).await,
        Outcome::Skipped,
        "unknown"
    );
    assert_eq!(rig.run_one(opaque).await, Outcome::Skipped, "no host");

    assert!(rig.next_refresh(opaque).await.is_some(), "put off");
    rig.assert_statuses_kept().await;
}

/// No kind of answer makes the job delete a status.
#[tokio::test]
async fn refresh_never_deletes_a_status() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut rig = Rig::new(db.pool().clone()).await;
    for (likes, name) in (0..).zip(["broken", "foreign", "gone", "missing", "fine"]) {
        let id = rig.status(name).await;
        rig.set_likes(id, likes).await;
    }
    rig.mock.answer(
        "/notes/broken",
        StatusCode::INTERNAL_SERVER_ERROR,
        &json!({}),
    );
    let mut foreign = rig.mock.note("foreign");
    foreign["attributedTo"] = json!(rig.mock.url("/users/mallory"));
    rig.mock.answer("/notes/foreign", StatusCode::OK, &foreign);
    rig.mock.answer("/notes/gone", StatusCode::GONE, &json!({}));
    rig.mock.serve_note("fine", 1, 1);

    let report = rig.run().await;

    assert_eq!(report.refreshed, 1, "the good one");
    assert_eq!(report.dropped, 2, "gone and missing");
    assert_eq!(report.failed, 2, "foreign and broken");
    rig.assert_statuses_kept().await;
}

/// The handler runs a refresh and retries when the database cannot answer.
#[tokio::test]
async fn the_handler_reports_the_run() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let rig = Rig::new(db.pool().clone()).await;
    let attempt = AttemptInfo {
        attempts: 1,
        max_attempts: 1,
    };

    let ran = handle_refresh(rig.state.clone(), attempt, json!({})).await;
    assert_eq!(ran, Ok(()), "an empty window is a successful run");

    let failed = handle_refresh(broken_state().await, attempt, json!({})).await;
    assert!(
        matches!(&failed, Err(crate::jobs::JobError::Retry(detail))
            if detail.starts_with("connected refresh")),
        "a database failure retries: {failed:?}"
    );
}

/// The single-post bucket the clock is in now.
fn bucket_now() -> i64 {
    Utc::now().timestamp().div_euclid(REFRESH_ONE_BUCKET_SECS)
}

/// The queue and kind of every stored job.
async fn queued_jobs(pool: &PgPool) -> Vec<(String, String)> {
    sqlx::query_as::<_, (String, String)>("SELECT queue, kind FROM jobs")
        .fetch_all(pool)
        .await
        .expect("the jobs read")
}

/// The stored status `id`.
async fn stored(rig: &Rig, id: Uuid) -> Status {
    status::get_by_id(&rig.state.db, id)
        .await
        .expect("the status reads")
        .expect("the status is stored")
}

/// Two lookups in one bucket queue one job.
#[tokio::test]
async fn a_remote_window_post_is_queued_once_per_bucket() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut rig = Rig::new(db.pool().clone()).await;
    let id = rig.status("a").await;
    let post = stored(&rig, id).await;
    let before = bucket_now();

    enqueue_refresh_one(&rig.state.db, &post).await;
    enqueue_refresh_one(&rig.state.db, &post).await;

    let queued = queued_jobs(&rig.state.db).await;
    // A bucket boundary between the two calls rightly queues a second job.
    assert!(
        queued.len() == 1 || bucket_now() != before,
        "one job per bucket: {queued:?}"
    );
    assert_eq!(
        queued.first(),
        Some(&(QUEUE_CONNECTED.to_owned(), KIND_REFRESH_ONE.to_owned())),
        "on the Connected queue"
    );
}

/// A local post and one older than the rank window are left alone.
#[tokio::test]
async fn local_and_old_posts_are_not_queued() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut rig = Rig::new(db.pool().clone()).await;
    let id = rig.status("a").await;
    let post = stored(&rig, id).await;
    let local = Status {
        local: true,
        ..post.clone()
    };
    let old = Status {
        inserted_at: Utc::now() - TimeDelta::hours(49),
        ..post
    };

    enqueue_refresh_one(&rig.state.db, &local).await;
    enqueue_refresh_one(&rig.state.db, &old).await;

    assert!(
        queued_jobs(&rig.state.db).await.is_empty(),
        "nothing queued"
    );
}

/// The single-post job re-reads its post, in crawl mode only.
#[tokio::test]
async fn the_handler_refreshes_the_post() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut rig = Rig::new(db.pool().clone()).await;
    let id = rig.status("a").await;
    rig.mock.serve_note("a", 9, 0);
    let attempt = AttemptInfo {
        attempts: 1,
        max_attempts: 1,
    };
    let args = json!({"status_id": id});

    rig.mode("passive").await;
    let idle = handle_refresh_one(rig.state.clone(), attempt, args.clone()).await;
    assert_eq!(idle, Ok(()), "passive is a successful run");
    assert!(rig.mock.hits().is_empty(), "nothing was sent");

    rig.mode("crawl").await;
    let ran = handle_refresh_one(rig.state.clone(), attempt, args.clone()).await;
    assert_eq!(ran, Ok(()), "the re-read succeeds");
    assert_eq!(rig.totals(id).await.0, Some(9), "the likes are stored");

    let failed = handle_refresh_one(broken_state().await, attempt, args).await;
    assert!(
        matches!(&failed, Err(crate::jobs::JobError::Retry(detail))
            if detail.starts_with("connected single refresh")),
        "a database failure retries: {failed:?}"
    );
    rig.assert_statuses_kept().await;
}

/// A payload that names no post is discarded.
#[tokio::test]
async fn a_bad_payload_is_an_error() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let rig = Rig::new(db.pool().clone()).await;
    let attempt = AttemptInfo {
        attempts: 1,
        max_attempts: 1,
    };

    let failed = handle_refresh_one(rig.state.clone(), attempt, json!({"status_id": 5})).await;

    assert!(
        matches!(failed, Err(crate::jobs::JobError::Discard(_))),
        "a bad payload is discarded: {failed:?}"
    );
}

/// The job is scheduled every five minutes on the Connected queue.
#[test]
fn the_refresh_is_scheduled_on_the_connected_queue() {
    let job = periodic_jobs()
        .into_iter()
        .find(|job| job.kind == KIND_REFRESH)
        .expect("the refresh is periodic");

    assert_eq!(job.queue, QUEUE_CONNECTED, "the low-priority lane");
    assert_eq!(job.every, Duration::from_secs(300), "every five minutes");
}

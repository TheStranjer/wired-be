//! The counts a remote account's own server reports, on the two reads that
//! wait for them (`GET /api/v1/accounts/{id}` and `…/lookup`) and on the
//! ones that never do.

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{
    Router,
    extract::{Path, State},
    http::{StatusCode, header},
    response::{IntoResponse as _, Response},
    routing::get,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::{net::TcpListener, task::JoinHandle};
use wired_be::{
    federation::remote_counts::{INLINE_REFRESH_WAIT, KIND_REFRESH},
    models::{
        activitypub_actor::ActivityPubActorWrite,
        user::{NewUser, User, insert},
    },
};

use super::support::{lookup, show};
use crate::common;

/// How the mock origin answers a collection.
#[derive(Clone, Copy)]
enum Behaviour {
    /// 357 followers, 329 followed, 30993 posts.
    Totals,
    /// Never answers: the request hangs until the test ends.
    Stall,
    /// A 500.
    Fail,
}

/// The mock origin: its behaviour and how many requests it has seen.
#[derive(Clone)]
struct Peer {
    /// How it answers.
    behaviour: Behaviour,
    /// Requests received, answered or not.
    hits: Arc<AtomicUsize>,
}

/// Serves one of the account's collections as `behaviour` says.
async fn collection(State(peer): State<Peer>, Path(name): Path<String>) -> Response {
    let _hits = peer.hits.fetch_add(1, Ordering::SeqCst);
    let total = match (peer.behaviour, name.as_str()) {
        (Behaviour::Stall, _) => {
            std::future::pending::<()>().await;
            0
        }
        (Behaviour::Fail, _) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        (Behaviour::Totals, "followers") => 357,
        (Behaviour::Totals, "following") => 329,
        (Behaviour::Totals, _) => 30993,
    };
    (
        [(header::CONTENT_TYPE, "application/activity+json")],
        json!({"type": "OrderedCollection", "totalItems": total}).to_string(),
    )
        .into_response()
}

/// A running mock, the app over the same database, and the account the mock
/// hosts: what this instance has seen of it is 1 follower, 1 followed and
/// 281 posts, as in the report that asked for the real counts.
struct Remote {
    /// The application router.
    app: Router,
    /// The test database.
    pool: PgPool,
    /// The mirror of the mock's `bob`.
    bob: User,
    /// Requests the mock has received.
    hits: Arc<AtomicUsize>,
    /// The task serving the mock.
    server: JoinHandle<()>,
}

impl Remote {
    /// Starts a mock answering as `behaviour` and mirrors its `bob`.
    async fn start(pool: &PgPool, behaviour: Behaviour) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a loopback port binds");
        let base = format!(
            "http://{}",
            listener.local_addr().expect("the port is bound")
        );
        let hits = Arc::new(AtomicUsize::new(0));
        let peer = Peer {
            behaviour,
            hits: Arc::clone(&hits),
        };
        let router = Router::new()
            .route("/users/bob/{collection}", get(collection))
            .with_state(peer);
        let server = tokio::spawn(async move {
            axum::serve(listener, router)
                .await
                .expect("the mock origin serves");
        });
        let ap_id = format!("{base}/users/bob");
        let authority = base.trim_start_matches("http://").to_owned();
        let bob = insert(
            pool,
            &NewUser {
                nickname: format!("bob@{authority}"),
                ap_id: ap_id.clone(),
                domain: Some(authority),
                followers_count: 1,
                following_count: 1,
                statuses_count: 281,
                ..NewUser::default()
            },
        )
        .await
        .expect("the remote account inserts");
        let _row = common::write_actor(
            pool,
            &ActivityPubActorWrite {
                followers_url: Some(format!("{ap_id}/followers")),
                following_url: Some(format!("{ap_id}/following")),
                outbox: Some(format!("{ap_id}/outbox")),
                ..ActivityPubActorWrite::bare(bob.id)
            },
        )
        .await;
        Self {
            app: common::test_app(pool.clone()),
            pool: pool.clone(),
            bob,
            hits,
            server,
        }
    }

    /// Stores counts of 10 / 20 / 30 read `hours` ago.
    async fn stored_counts_read(&self, hours: i32) {
        let changed = sqlx::query(
            "UPDATE users SET remote_followers_count = 10, remote_following_count = 20,
                    remote_statuses_count = 30,
                    remote_counts_fetched_at = now() - make_interval(hours => $2)
              WHERE id = $1",
        )
        .bind(self.bob.id)
        .bind(hours)
        .execute(&self.pool)
        .await
        .expect("the counts store")
        .rows_affected();
        assert_eq!(changed, 1, "the one account row changed");
    }

    /// The handle `lookup` asks for.
    fn acct(&self) -> &str {
        &self.bob.nickname
    }

    /// Requests the mock has received.
    fn hit_count(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }

    /// The args of every refresh job queued.
    async fn queued_jobs(&self) -> Vec<Value> {
        sqlx::query_scalar::<_, Value>("SELECT args FROM jobs WHERE kind = $1")
            .bind(KIND_REFRESH)
            .fetch_all(&self.pool)
            .await
            .expect("the job queue reads")
    }
}

/// The three counts of a rendered account.
fn counts_of(body: &Value) -> [Value; 3] {
    [
        body["followers_count"].clone(),
        body["following_count"].clone(),
        body["statuses_count"].clone(),
    ]
}

/// The counts 10 / 20 / 30 [`Remote::stored_counts_read`] stores.
fn stored_counts() -> [Value; 3] {
    [json!(10), json!(20), json!(30)]
}

#[tokio::test]
async fn show_waits_for_the_counts_of_a_remote_account_never_read() {
    let db = common::test_db().await;
    let remote = Remote::start(db.pool(), Behaviour::Totals).await;

    let response = show(&remote.app, &remote.bob.id.to_string()).await;

    assert_eq!(response.status, StatusCode::OK, "the read answers");
    assert_eq!(
        counts_of(&response.json_value()),
        [json!(357), json!(329), json!(30993)],
        "the counts its own server reports, not the 1 / 1 / 281 seen here"
    );
    assert_eq!(remote.hit_count(), 3, "one read per collection");
    assert!(
        remote.queued_jobs().await.is_empty(),
        "nothing is left to queue"
    );
    remote.server.abort();
}

#[tokio::test]
async fn lookup_waits_for_stale_counts_too() {
    let db = common::test_db().await;
    let remote = Remote::start(db.pool(), Behaviour::Totals).await;
    remote.stored_counts_read(48).await;

    let response = lookup(&remote.app, &format!("?acct={}", remote.acct())).await;

    assert_eq!(response.status, StatusCode::OK, "the lookup answers");
    assert_eq!(
        counts_of(&response.json_value()),
        [json!(357), json!(329), json!(30993)],
        "counts read two days ago are read again"
    );
    assert_eq!(remote.hit_count(), 3, "one read per collection");
    remote.server.abort();
}

#[tokio::test]
async fn fresh_counts_are_rendered_without_a_fetch() {
    let db = common::test_db().await;
    let remote = Remote::start(db.pool(), Behaviour::Totals).await;
    remote.stored_counts_read(1).await;

    let shown = show(&remote.app, &remote.bob.id.to_string()).await;
    let looked = lookup(&remote.app, &format!("?acct={}", remote.acct())).await;

    assert_eq!(counts_of(&shown.json_value()), stored_counts(), "show");
    assert_eq!(counts_of(&looked.json_value()), stored_counts(), "lookup");
    assert_eq!(remote.hit_count(), 0, "nothing was fetched");
    assert!(remote.queued_jobs().await.is_empty(), "nor queued");
    remote.server.abort();
}

#[tokio::test]
async fn a_failed_refresh_renders_the_stored_counts_and_queues_one_job() {
    let db = common::test_db().await;
    let remote = Remote::start(db.pool(), Behaviour::Fail).await;
    remote.stored_counts_read(48).await;

    let first = show(&remote.app, &remote.bob.id.to_string()).await;
    let second = lookup(&remote.app, &format!("?acct={}", remote.acct())).await;

    assert_eq!(counts_of(&first.json_value()), stored_counts(), "show");
    assert_eq!(counts_of(&second.json_value()), stored_counts(), "lookup");
    assert_eq!(
        remote.queued_jobs().await,
        vec![json!({"user_id": remote.bob.id})],
        "one job for the account, however many reads asked"
    );
    remote.server.abort();
}

#[tokio::test]
async fn a_refresh_past_the_wait_renders_the_stored_counts_and_queues_the_job() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let remote = Remote::start(&pool, Behaviour::Stall).await;
    remote.stored_counts_read(48).await;
    let uri = format!("/api/v1/accounts/{}", remote.bob.id);

    // The paused clock is driven by hand, as the mention resolver's test
    // does: the inhibitor keeps tokio from auto-advancing over the real
    // Postgres round trips, and each step's own query hands the request
    // the time to land. The stalled mock never answers, so the inline wait
    // runs out in virtual time.
    tokio::time::pause();
    let (hold_tx, hold_rx) = std::sync::mpsc::channel::<()>();
    let inhibitor = tokio::task::spawn_blocking(move || {
        let _held = hold_rx.recv();
    });
    let app = remote.app.clone();
    let request = tokio::spawn(async move { common::TestRequest::get(&uri).send(&app).await });
    // The clock stands still until the request has reached the mock: the
    // instance actor's key is generated on the first signed fetch, which
    // takes real time the virtual clock must not outrun.
    let mut polls = 0_u32;
    while remote.hit_count() < 3 {
        polls += 1;
        assert!(polls < 20_000, "the collections were never asked for");
        assert!(!request.is_finished(), "the request ended before the mock");
        let _probe = sqlx::query_scalar::<_, i64>("SELECT count(*) FROM users")
            .fetch_one(&pool)
            .await
            .expect("the probe reads");
    }
    let step = Duration::from_millis(100);
    let mut steps = 0_u32;
    while !request.is_finished() {
        steps += 1;
        assert!(steps < 400, "the inline wait never ended");
        tokio::time::advance(step).await;
        let _probe = sqlx::query_scalar::<_, i64>("SELECT count(*) FROM users")
            .fetch_one(&pool)
            .await
            .expect("the probe reads");
    }
    let response = request.await.expect("the request task ran");
    drop(hold_tx);
    inhibitor
        .await
        .expect("the clock inhibitor exits with its channel");
    tokio::time::resume();

    assert_eq!(response.status, StatusCode::OK, "the read still answers");
    assert_eq!(
        counts_of(&response.json_value()),
        stored_counts(),
        "with the stored counts"
    );
    assert!(
        step * steps >= INLINE_REFRESH_WAIT,
        "the read waited the whole bound: {steps} steps of 100 ms"
    );
    assert_eq!(remote.hit_count(), 3, "the collections were asked for");
    assert_eq!(
        remote.queued_jobs().await,
        vec![json!({"user_id": remote.bob.id})],
        "and the refresh was left to the queue"
    );
    remote.server.abort();
}

#[tokio::test]
async fn reads_that_only_embed_the_account_never_wait() {
    let db = common::test_db().await;
    let remote = Remote::start(db.pool(), Behaviour::Totals).await;
    remote.stored_counts_read(48).await;

    let batch = common::TestRequest::get(&format!("/api/v1/accounts?id[]={}", remote.bob.id))
        .send(&remote.app)
        .await;

    assert_eq!(batch.status, StatusCode::OK, "the batch answers");
    assert_eq!(
        counts_of(&batch.json_value()[0]),
        stored_counts(),
        "with the stored counts"
    );
    assert_eq!(remote.hit_count(), 0, "nothing was fetched");
    assert!(remote.queued_jobs().await.is_empty(), "nor queued");
    remote.server.abort();
}

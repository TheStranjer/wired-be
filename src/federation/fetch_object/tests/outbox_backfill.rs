//! Tests of the `federator.outbox_backfill` job over a loopback peer whose
//! outbox serves the documents each test builds.

use super::*;
use crate::{
    config::Toggle,
    federation::fetch_object::{
        KIND_OUTBOX_BACKFILL, OUTBOX_BACKFILL_MAX_ATTEMPTS, handle_outbox_backfill,
        outbox_backfill_key, queue_outbox_backfill,
    },
    models::job,
    test_fixtures::{local_user, write_actor},
};

/// A running peer: its origin, request counter and server task.
struct Outbox {
    /// The `http://{addr}` origin.
    base: String,
    /// The peer fixture whose counter every route runs up.
    peer: Peer,
    /// The server task, aborted by [`Outbox::stop`].
    server: tokio::task::JoinHandle<()>,
}

impl Outbox {
    /// Requests the peer answered.
    fn hits(&self) -> usize {
        self.peer.hits.load(Ordering::SeqCst)
    }

    /// Stops the server.
    fn stop(self) {
        self.server.abort();
    }
}

/// The outbox root of the peer at `base`, with `first` as given.
fn root_doc(base: &str, first: Option<Value>) -> Value {
    let mut root = json!({
        "@context": "https://www.w3.org/ns/activitystreams",
        "id": format!("{base}/users/{ALICE}/outbox"),
        "type": "OrderedCollection",
        "totalItems": 3,
    });
    if let Some(first) = first {
        root["first"] = first;
    }
    root
}

/// The outbox page of the peer at `base`, holding `items` under `key`.
fn page_doc(base: &str, key: &str, items: &[Value]) -> Value {
    json!({
        "@context": "https://www.w3.org/ns/activitystreams",
        "id": format!("{base}/users/{ALICE}/outbox/page"),
        "type": "OrderedCollectionPage",
        key: items,
    })
}

/// The URL of the page [`page_doc`] builds.
fn page_url(base: &str) -> String {
    format!("{base}/users/{ALICE}/outbox/page")
}

/// A `Create` of the fixture note `name` by alice, the object embedded.
fn create_item(peer: &Peer, name: &str) -> Value {
    json!({
        "id": format!("{}/activities/{name}", peer.base),
        "type": "Create",
        "actor": format!("{}/users/{ALICE}", peer.base),
        "to": [PUBLIC],
        "object": note_document(peer, name),
    })
}

/// A `Create` of alice's whose object is only the id of fixture note `name`.
fn bare_create_item(peer: &Peer, name: &str) -> Value {
    let mut item = create_item(peer, name);
    item["object"] = json!(object_url(&peer.base, name));
    item
}

/// Serves the peer's objects and actor, its outbox `root` and, when given, its
/// outbox `page`.
fn serve_outbox(
    listener: tokio::net::TcpListener,
    peer: &Peer,
    root: Value,
    page: Option<Value>,
) -> tokio::task::JoinHandle<()> {
    let mut app = peer_app(peer.clone()).merge(counted_fixed_app(
        peer,
        &format!("/users/{ALICE}/outbox"),
        root,
    ));
    if let Some(page) = page {
        app = app.merge(counted_fixed_app(
            peer,
            &format!("/users/{ALICE}/outbox/page"),
            page,
        ));
    }
    spawn(listener, app)
}

/// Builds the documents of a peer from its origin and starts it.
async fn start<F>(build: F) -> Outbox
where
    F: FnOnce(&Peer) -> (Value, Option<Value>),
{
    let listener = bind().await;
    let base = origin(&listener);
    let peer = peer_at(&base);
    let (root, page) = build(&peer);
    let server = serve_outbox(listener, &peer, root, page);
    Outbox { base, peer, server }
}

/// A peer whose root's `first` is the URL of a page holding `items`.
async fn start_with_page<F>(items: F) -> Outbox
where
    F: FnOnce(&Peer) -> Vec<Value>,
{
    start(|peer| {
        let root = root_doc(&peer.base, Some(json!(page_url(&peer.base))));
        (
            root,
            Some(page_doc(&peer.base, "orderedItems", &items(peer))),
        )
    })
    .await
}

/// The remote account alice at `base`, its row naming her outbox.
async fn alice_with_outbox(pool: &PgPool, base: &str) -> User {
    let alice = alice_mirror(pool, base).await;
    let _row = write_actor(
        pool,
        &ActivityPubActorWrite {
            outbox: Some(format!("{base}/users/{ALICE}/outbox")),
            followers_url: Some(format!("{base}/users/{ALICE}/followers")),
            ..ActivityPubActorWrite::bare(alice.id)
        },
    )
    .await;
    alice
}

/// Runs the job for `user_id`.
async fn run(state: &AppState, user_id: Uuid) -> Result<(), JobError> {
    handle_outbox_backfill(state.clone(), json!({ "user_id": user_id.to_string() })).await
}

/// The stored status of fixture note `name` on `base`, if any.
async fn stored(pool: &PgPool, base: &str, name: &str) -> Option<status::Status> {
    status::get_by_uri(pool, &object_url(base, name))
        .await
        .expect("the status read")
}

/// How many `statuses` rows exist.
async fn status_count(pool: &PgPool) -> i64 {
    sqlx::query_scalar::<_, i64>("SELECT count(*) FROM statuses")
        .fetch_one(pool)
        .await
        .expect("the status count reads")
}

#[tokio::test]
async fn a_url_first_page_is_stored_as_history_below_a_newer_post() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let state = test_state(pool.clone());
    let outbox = start_with_page(|peer| {
        vec![
            create_item(peer, "three"),
            create_item(peer, "two"),
            create_item(peer, "one"),
        ]
    })
    .await;
    let alice = alice_with_outbox(&pool, &outbox.base).await;
    let IngestOutcome::Created(newer) =
        ingest::ingest_note(&state, &alice, &note_document(&outbox.peer, "stored-live"))
            .await
            .expect("the live note ingests")
    else {
        panic!("the note is stored");
    };

    run(&state, alice.id).await.expect("the job runs");

    for name in ["one", "two", "three"] {
        let row = stored(&pool, &outbox.base, name)
            .await
            .unwrap_or_else(|| panic!("{name} is stored"));
        assert!(row.id < newer.id, "{name} sorts below the newer live post");
    }
    outbox.stop();
}

#[tokio::test]
async fn backfilled_posts_notify_no_one_even_when_they_mention_a_local_user() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let state = test_state(pool.clone());
    let local = user::insert(
        &pool,
        &NewUser::local("bob", &user::local_ap_id(TEST_BASE_URL, "bob")),
    )
    .await
    .expect("the local account inserts");
    let local_ap_id = local.ap_id.clone();
    let outbox = start_with_page(|peer| {
        let mut item = create_item(peer, "mentions");
        item["object"]["tag"] = json!([{ "type": "Mention", "href": local_ap_id, "name": "@bob" }]);
        vec![item]
    })
    .await;
    let alice = alice_with_outbox(&pool, &outbox.base).await;

    run(&state, alice.id).await.expect("the job runs");

    assert!(
        stored(&pool, &outbox.base, "mentions").await.is_some(),
        "mentions is stored"
    );
    let notifications =
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM notifications WHERE user_id = $1")
            .bind(local.id)
            .fetch_one(&pool)
            .await
            .expect("the notification count reads");
    assert_eq!(notifications, 0, "history is not a delivery");
    outbox.stop();
}

#[tokio::test]
async fn an_inline_first_page_is_read_under_items_or_ordered_items() {
    for key in ["items", "orderedItems"] {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let state = test_state(pool.clone());
        let outbox = start(|peer| {
            let page = page_doc(&peer.base, key, &[create_item(peer, "inline")]);
            (root_doc(&peer.base, Some(page)), None)
        })
        .await;
        let alice = alice_with_outbox(&pool, &outbox.base).await;

        run(&state, alice.id).await.expect("the job runs");

        assert!(
            stored(&pool, &outbox.base, "inline").await.is_some(),
            "an inline page under `{key}` is read"
        );
        outbox.stop();
    }
}

#[tokio::test]
async fn an_id_less_first_page_is_read() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let state = test_state(pool.clone());
    let outbox = start(|peer| {
        let mut page = page_doc(
            &peer.base,
            "orderedItems",
            &[create_item(peer, "one"), create_item(peer, "two")],
        );
        let _removed = page.as_object_mut().and_then(|map| map.remove("id"));
        let root = root_doc(&peer.base, Some(json!(page_url(&peer.base))));
        (root, Some(page))
    })
    .await;
    let alice = alice_with_outbox(&pool, &outbox.base).await;

    run(&state, alice.id)
        .await
        .expect("a page without an id is read");

    for name in ["one", "two"] {
        assert!(
            stored(&pool, &outbox.base, name).await.is_some(),
            "{name} is stored from the id-less page"
        );
    }
    outbox.stop();
}

#[tokio::test]
async fn pleromas_empty_page_completes_quietly() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let state = test_state(pool.clone());
    let outbox = start(|peer| {
        let page = json!({
            "@context": "https://www.w3.org/ns/activitystreams",
            "type": "OrderedCollectionPage",
            "orderedItems": [],
        });
        let root = root_doc(&peer.base, Some(json!(page_url(&peer.base))));
        (root, Some(page))
    })
    .await;
    let alice = alice_with_outbox(&pool, &outbox.base).await;
    let before = status_count(&pool).await;

    let result = run(&state, alice.id).await;

    assert!(result.is_ok(), "an empty page completes: {result:?}");
    assert_eq!(status_count(&pool).await, before, "nothing is stored");
    assert_eq!(outbox.hits(), 2, "the root and the page were fetched");
    outbox.stop();
}

#[tokio::test]
async fn a_missing_or_malformed_first_stores_nothing_and_completes() {
    for first in [None, Some(json!(42)), Some(json!({ "type": "Nothing" }))] {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let state = test_state(pool.clone());
        let outbox = start(|peer| (root_doc(&peer.base, first), None)).await;
        let alice = alice_with_outbox(&pool, &outbox.base).await;

        run(&state, alice.id)
            .await
            .expect("an unreadable outbox is a quiet completion");

        assert_eq!(status_count(&pool).await, 0, "nothing is stored");
        outbox.stop();
    }
}

#[tokio::test]
async fn at_most_twenty_items_are_read() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let state = test_state(pool.clone());
    let outbox = start_with_page(|peer| {
        (0..25)
            .map(|n| create_item(peer, &format!("n{n}")))
            .collect()
    })
    .await;
    let alice = alice_with_outbox(&pool, &outbox.base).await;

    run(&state, alice.id).await.expect("the job runs");

    assert_eq!(status_count(&pool).await, 20, "the first twenty items");
    assert!(
        stored(&pool, &outbox.base, "n19").await.is_some(),
        "n19 is stored"
    );
    assert!(
        stored(&pool, &outbox.base, "n20").await.is_none(),
        "n20 is past the cap"
    );
    outbox.stop();
}

#[tokio::test]
async fn items_of_another_actor_origin_type_or_object_are_skipped() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let state = test_state(pool.clone());
    let outbox = start_with_page(|peer| {
        let mut foreign_actor = create_item(peer, "foreign-actor");
        foreign_actor["actor"] = json!("https://elsewhere.example/users/mallory");
        let mut foreign_object = create_item(peer, "foreign-object");
        foreign_object["object"]["id"] = json!("https://elsewhere.example/objects/foreign-object");
        let mut foreign_bare = create_item(peer, "foreign-bare");
        foreign_bare["object"] = json!("https://elsewhere.example/objects/foreign-bare");
        let mut announce = create_item(peer, "announced");
        announce["type"] = json!("Announce");
        announce["object"] = json!(object_url(&peer.base, "announced"));
        let mut update = create_item(peer, "updated");
        update["type"] = json!("Update");
        vec![
            foreign_actor,
            foreign_object,
            foreign_bare,
            announce,
            update,
            create_item(peer, "good"),
        ]
    })
    .await;
    let alice = alice_with_outbox(&pool, &outbox.base).await;

    run(&state, alice.id).await.expect("the job runs");

    assert_eq!(status_count(&pool).await, 1, "only the good item is stored");
    assert!(
        stored(&pool, &outbox.base, "good").await.is_some(),
        "good is stored"
    );
    outbox.stop();
}

#[tokio::test]
async fn a_bare_id_create_is_resolved_through_the_object_fetcher() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let state = test_state(pool.clone());
    let outbox = start_with_page(|peer| vec![bare_create_item(peer, "bare")]).await;
    let alice = alice_with_outbox(&pool, &outbox.base).await;

    run(&state, alice.id).await.expect("the job runs");

    assert!(
        stored(&pool, &outbox.base, "bare").await.is_some(),
        "bare is stored"
    );
    outbox.stop();
}

#[tokio::test]
async fn a_spent_fetch_budget_stops_the_run_quietly() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let mut config = Config::for_tests();
    config.fetch.limits.max_fetches_per_activity = 1;
    let state = state_with_config(pool.clone(), config);
    let outbox = start_with_page(|peer| {
        vec![
            bare_create_item(peer, "c"),
            bare_create_item(peer, "b"),
            bare_create_item(peer, "a"),
        ]
    })
    .await;
    let alice = alice_with_outbox(&pool, &outbox.base).await;

    run(&state, alice.id)
        .await
        .expect("a spent budget is a quiet completion");

    assert_eq!(status_count(&pool).await, 1, "one dereference, one post");
    assert!(
        stored(&pool, &outbox.base, "a").await.is_some(),
        "the oldest item went first"
    );
    outbox.stop();
}

#[tokio::test]
async fn an_outbox_on_a_rejected_host_is_not_fetched() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    set_simple_lists(&pool, &json!({"reject": ["127.0.0.1"]})).await;
    let state = test_state(pool.clone());
    let outbox = start_with_page(|peer| vec![create_item(peer, "refused")]).await;
    let alice = alice_with_outbox(&pool, &outbox.base).await;

    run(&state, alice.id).await.expect("the job completes");

    assert_eq!(outbox.hits(), 0, "no request left");
    assert_eq!(status_count(&pool).await, 0, "nothing is stored");
    outbox.stop();
}

#[tokio::test]
async fn a_local_or_deactivated_account_fetches_nothing() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let state = test_state(pool.clone());
    let outbox = start_with_page(|peer| vec![create_item(peer, "unwanted")]).await;
    let alice = alice_with_outbox(&pool, &outbox.base).await;
    let _updated = sqlx::query("UPDATE users SET is_active = false WHERE id = $1")
        .bind(alice.id)
        .execute(&pool)
        .await
        .expect("the account deactivates");
    let local = local_user(&pool, "carol").await;

    run(&state, alice.id)
        .await
        .expect("a deactivated account completes");
    run(&state, local.id)
        .await
        .expect("a local account completes");

    assert_eq!(outbox.hits(), 0, "no request left");
    assert_eq!(status_count(&pool).await, 0, "nothing is stored");
    outbox.stop();
}

#[tokio::test]
async fn unusable_args_and_a_missing_account_are_discarded() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = test_state(db.pool().clone());

    for args in [
        json!({}),
        json!({ "user_id": "not-a-uuid" }),
        json!({ "user_id": Uuid::now_v7().to_string() }),
    ] {
        let err = handle_outbox_backfill(state.clone(), args.clone())
            .await
            .expect_err("the args are refused");
        assert!(matches!(err, JobError::Discard(_)), "{args}: {err:?}");
    }
}

/// The live `federator.outbox_backfill` jobs, as `(unique_key, max_attempts)`.
async fn queued_jobs(pool: &PgPool) -> Vec<(Option<String>, i32)> {
    sqlx::query_as::<_, (Option<String>, i32)>(
        "SELECT unique_key, max_attempts FROM jobs WHERE kind = $1",
    )
    .bind(KIND_OUTBOX_BACKFILL)
    .fetch_all(pool)
    .await
    .expect("the job read")
}

#[tokio::test]
async fn a_view_queues_one_job_per_account_and_cooldown() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let state = test_state(pool.clone());
    let alice = alice_with_outbox(&pool, "http://peer.example").await;

    queue_outbox_backfill(&state, &alice)
        .await
        .expect("the first view");
    queue_outbox_backfill(&state, &alice)
        .await
        .expect("the second view");

    assert_eq!(
        queued_jobs(&pool).await,
        vec![(
            Some(outbox_backfill_key(alice.id)),
            OUTBOX_BACKFILL_MAX_ATTEMPTS
        )],
        "one job, keyed by the account, with the small budget"
    );
    assert_eq!(OUTBOX_BACKFILL_MAX_ATTEMPTS, 3, "three attempts");
    let drained = job::claim_next(&pool, &[crate::jobs::QUEUE_BACKGROUND])
        .await
        .expect("the claim runs");
    assert!(drained.is_some(), "the job sits on the background queue");
}

#[tokio::test]
async fn nothing_is_queued_when_the_setting_is_off_or_the_account_cannot_be_read() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let mut config = Config::for_tests();
    config.remote_outbox_backfill = Toggle::new(false);
    let off = state_with_config(pool.clone(), config);
    let on = test_state(pool.clone());
    let alice = alice_with_outbox(&pool, "http://peer.example").await;
    let local = local_user(&pool, "carol").await;

    queue_outbox_backfill(&off, &alice)
        .await
        .expect("setting off");
    queue_outbox_backfill(&on, &local)
        .await
        .expect("local account");

    assert_eq!(queued_jobs(&pool).await, Vec::new(), "nothing is queued");
    queue_outbox_backfill(&on, &alice)
        .await
        .expect("setting on");
    assert_eq!(
        queued_jobs(&pool).await.len(),
        1,
        "the refused views did not spend the cooldown"
    );
}

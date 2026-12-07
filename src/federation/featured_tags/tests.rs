//! Tests of the featured-tags collection: the document a local account
//! serves, the item reader, and the sync a remote actor refresh runs.

use axum::{Router, extract::State, http::StatusCode, response::IntoResponse as _, routing::get};
use reqwest::header::{CONTENT_TYPE, LOCATION};

use super::*;
use crate::{
    config::TEST_BASE_URL,
    federation::fetch_actor::get_or_fetch_by_ap_id,
    http_client::HttpClient,
    models::{
        featured_tag::{self, Entry},
        hashtag,
    },
    test_fixtures::{local_user, remote_user},
    test_server::{bind, origin, spawn},
};

/// The names of the tags `user_id` features.
async fn featured_names(pool: &PgPool, user_id: Uuid) -> Vec<String> {
    let entries: Vec<Entry> = featured_tag::list(pool, user_id).await.expect("reads");
    entries.into_iter().map(|entry| entry.name).collect()
}

#[tokio::test]
async fn a_local_account_serves_its_tags_as_hashtag_items() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    for name in ["rust", "fedlab"] {
        let tag = hashtag::find_or_create(&pool, name)
            .await
            .expect("upserts")
            .expect("usable");
        let featured = featured_tag::feature(&pool, alice.id, &tag)
            .await
            .expect("features");
        assert!(featured.entry().is_some(), "the tag fits");
    }

    let document = featured_tags_document(&pool, &Config::for_tests(), &alice)
        .await
        .expect("the document builds");

    assert_eq!(document["id"], format!("{}/collections/tags", alice.ap_id));
    assert_eq!(document["type"], "Collection");
    assert_eq!(document["totalItems"], 2);
    assert_eq!(
        document["items"],
        json!([
            {"type": "Hashtag", "href": format!("{TEST_BASE_URL}/tags/fedlab"), "name": "#fedlab"},
            {"type": "Hashtag", "href": format!("{TEST_BASE_URL}/tags/rust"), "name": "#rust"},
        ]),
        "every tag, by name, linked to this instance's tag page"
    );
}

#[tokio::test]
async fn an_account_with_no_tags_serves_an_empty_collection() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let document = featured_tags_document(&pool, &Config::for_tests(), &alice)
        .await
        .expect("the document builds");
    assert_eq!(document["totalItems"], 0);
    assert_eq!(document["items"], json!([]));
}

#[test]
fn names_come_from_the_item_name_or_the_href() {
    let collection = json!({
        "type": "Collection",
        "items": [
            {"type": "Hashtag", "href": "https://m.example/tags/one", "name": "#One"},
            {"type": "Hashtag", "href": "https://m.example/tags/two/"},
            "https://m.example/tags/skipped",
            {"type": "Hashtag"},
        ],
    });
    assert_eq!(hashtag_names(&collection), ["#One", "two"]);
    let ordered = json!({"orderedItems": [{"name": "#a"}]});
    assert_eq!(hashtag_names(&ordered), ["#a"], "orderedItems reads too");
    assert_eq!(
        hashtag_names(&json!({"type": "Collection"})),
        Vec::<String>::new(),
        "no items, no names"
    );
}

#[test]
fn a_hostile_collection_is_read_only_so_far() {
    let items: Vec<Value> = (0..200)
        .map(|n| json!({"name": format!("#t{n}x")}))
        .collect();
    let collection = json!({"items": items});
    assert_eq!(hashtag_names(&collection).len(), MAX_ITEMS);
}

/// What the peer's routes know: its origin and the tags it advertises.
#[derive(Clone)]
struct Peer {
    /// The `http://{addr}` origin.
    base: String,
    /// The names `/users/alice/collections/tags` lists.
    tags: Vec<&'static str>,
    /// Where the actor's `featuredTags` points, relative to the origin
    /// unless it is absolute; `None` leaves the property out.
    advertised: Option<String>,
    /// Whether the actor document says `"suspended": true`.
    suspended: bool,
    /// Whether the collection document leaves out its `id`, as Pleroma does
    /// on an empty page.
    id_less: bool,
    /// Where the collection route redirects to, when it does.
    redirect_to: Option<String>,
}

/// A body labelled as `ActivityPub` JSON.
fn activity(document: &Value) -> axum::response::Response {
    (
        [(CONTENT_TYPE, "application/activity+json")],
        document.to_string(),
    )
        .into_response()
}

/// The peer's actor document.
async fn actor(State(peer): State<Peer>) -> axum::response::Response {
    let id = format!("{}/users/alice", peer.base);
    let mut document = json!({
        "@context": "https://www.w3.org/ns/activitystreams",
        "type": "Person",
        "id": id,
        "preferredUsername": "alice",
        "inbox": format!("{id}/inbox"),
        "publicKey": {
            "id": format!("{id}#main-key"),
            "owner": id,
            "publicKeyPem": "-----BEGIN PUBLIC KEY-----\nPEM\n-----END PUBLIC KEY-----\n",
        },
    });
    if peer.suspended {
        document["suspended"] = json!(true);
    }
    if let Some(advertised) = &peer.advertised {
        let url = if advertised.starts_with("http") {
            advertised.clone()
        } else {
            format!("{}{advertised}", peer.base)
        };
        document["featuredTags"] = json!(url);
    }
    activity(&document)
}

/// The peer's collection, Mastodon's shape.
async fn collection(State(peer): State<Peer>) -> axum::response::Response {
    if let Some(location) = &peer.redirect_to {
        return (StatusCode::FOUND, [(LOCATION, location.clone())]).into_response();
    }
    let id = format!("{}/users/alice/collections/tags", peer.base);
    let items: Vec<Value> = peer
        .tags
        .iter()
        .map(|name| {
            json!({
                "type": "Hashtag",
                "href": format!("{}/tags/{name}", peer.base),
                "name": format!("#{name}"),
            })
        })
        .collect();
    let mut document = json!({"type": "Collection", "totalItems": items.len(), "items": items});
    if !peer.id_less {
        document["id"] = json!(id);
    }
    activity(&document)
}

/// The state under test: loopback-capable client over `pool`.
fn state(pool: PgPool) -> AppState {
    AppState {
        http_client: HttpClient::new_for_tests("Wired (https://test.example)"),
        ..AppState::for_tests(pool, Config::for_tests())
    }
}

/// Serves `peer` and fetches its actor, returning the mirror row and the
/// state, with the server still running until the caller aborts it.
async fn refresh(
    state: &AppState,
    advertised: Option<&str>,
    tags: Vec<&'static str>,
) -> (User, tokio::task::JoinHandle<()>) {
    refresh_as(state, advertised, tags, false).await
}

/// [`refresh`] against a peer whose actor document carries `suspended`.
async fn refresh_as(
    state: &AppState,
    advertised: Option<&str>,
    tags: Vec<&'static str>,
    suspended: bool,
) -> (User, tokio::task::JoinHandle<()>) {
    let peer = Peer {
        base: String::new(),
        tags,
        advertised: advertised.map(str::to_owned),
        suspended,
        id_less: false,
        redirect_to: None,
    };
    refresh_peer(state, peer).await
}

/// Serves `peer` on a fresh loopback origin and fetches its actor.
async fn refresh_peer(state: &AppState, mut peer: Peer) -> (User, tokio::task::JoinHandle<()>) {
    let listener = bind().await;
    let base = origin(&listener);
    peer.base.clone_from(&base);
    let server = spawn(
        listener,
        Router::new()
            .route("/users/alice", get(actor))
            .route("/users/alice/collections/tags", get(collection))
            .with_state(peer),
    );
    let user = get_or_fetch_by_ap_id(state, &format!("{base}/users/alice"))
        .await
        .expect("the actor mirrors");
    (user, server)
}

/// The args of every queued sync job.
async fn queued_syncs(pool: &PgPool) -> Vec<Value> {
    sqlx::query_scalar::<_, Value>("SELECT args FROM jobs WHERE kind = $1")
        .bind(KIND_SYNC)
        .fetch_all(pool)
        .await
        .expect("the job queue reads")
}

/// Runs every queued sync job, as the worker would.
async fn run_queued(state: &AppState) {
    for args in queued_syncs(&state.db).await {
        handle_sync(state.clone(), args)
            .await
            .expect("the job runs");
    }
}

#[tokio::test]
async fn a_refresh_stores_the_featured_tags_the_actor_advertises() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = state(db.pool().clone());

    let (user, server) = refresh(
        &state,
        Some("/users/alice/collections/tags"),
        vec!["fedlab", "Rust"],
    )
    .await;
    run_queued(&state).await;
    server.abort();

    assert_eq!(
        featured_names(&state.db, user.id).await,
        ["fedlab", "Rust"],
        "the collection's tags, with their casing"
    );
}

#[tokio::test]
async fn an_actor_fetch_queues_the_tags_sync_and_stores_nothing_inline() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = state(db.pool().clone());
    let (user, server) = refresh(
        &state,
        Some("/users/alice/collections/tags"),
        vec!["fedlab", "Rust"],
    )
    .await;

    let queued = queued_syncs(&state.db).await;
    assert_eq!(
        queued,
        [json!({
            "user_id": user.id.to_string(),
            "collection": format!("{}/collections/tags", user.ap_id),
        })],
        "one job naming the collection"
    );
    assert!(
        featured_names(&state.db, user.id).await.is_empty(),
        "the fetch itself stores nothing"
    );

    let args = queued.first().cloned().expect("the job was queued");
    handle_sync(state.clone(), args)
        .await
        .expect("the job runs");
    server.abort();

    assert_eq!(
        featured_names(&state.db, user.id).await,
        ["fedlab", "Rust"],
        "the job stores the tags"
    );
}

#[tokio::test]
async fn an_actor_without_featured_tags_clears_inline_and_queues_nothing() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = state(db.pool().clone());
    let (user, server) = refresh(&state, None, vec!["ignored"]).await;
    let tag = hashtag::find_or_create(&state.db, "old")
        .await
        .expect("upserts")
        .expect("usable");
    let kept = featured_tag::feature(&state.db, user.id, &tag)
        .await
        .expect("features");
    assert!(kept.entry().is_some());

    let document = json!({"id": user.ap_id});
    enqueue_sync(&state, &user, &document).await;
    server.abort();

    assert_eq!(
        featured_names(&state.db, user.id).await,
        Vec::<String>::new(),
        "the stored set is cleared"
    );
    assert!(queued_syncs(&state.db).await.is_empty(), "nothing queued");
}

#[tokio::test]
async fn an_inline_featured_tags_collection_is_applied_inline_and_queues_nothing() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = state(db.pool().clone());
    let remote = remote_user(&state.db, "bob").await;
    let document = json!({"featuredTags": {
        "type": "Collection",
        "items": [{"type": "Hashtag", "name": "#inline"}],
    }});

    enqueue_sync(&state, &remote, &document).await;

    assert_eq!(featured_names(&state.db, remote.id).await, ["inline"]);
    assert!(queued_syncs(&state.db).await.is_empty(), "nothing queued");
}

#[tokio::test]
async fn the_sync_is_queued_once_per_account_and_never_for_a_local_user() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = state(db.pool().clone());
    let bob = remote_user(&state.db, "bob").await;
    let local = local_user(&state.db, "carol").await;
    let url = "https://remote.example/users/bob/collections/tags";

    enqueue_sync(&state, &local, &json!({"featuredTags": url})).await;
    assert!(queued_syncs(&state.db).await.is_empty(), "never for local");

    enqueue_sync(&state, &bob, &json!({"featuredTags": url})).await;
    enqueue_sync(&state, &bob, &json!({"featuredTags": {"id": url}})).await;
    assert_eq!(
        queued_syncs(&state.db).await,
        [json!({"user_id": bob.id.to_string(), "collection": url})],
        "one live job per account"
    );
}

#[tokio::test]
async fn the_job_discards_unusable_args_and_skips_a_local_user() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = state(db.pool().clone());
    let collection = "https://remote.example/users/bob/collections/tags";

    let no_id = handle_sync(state.clone(), json!({})).await;
    assert!(matches!(no_id, Err(JobError::Discard(_))));
    let bad_id = handle_sync(state.clone(), json!({"user_id": "nope"})).await;
    assert!(matches!(bad_id, Err(JobError::Discard(_))));
    let bob = remote_user(&state.db, "bob").await;
    let no_collection = handle_sync(state.clone(), json!({"user_id": bob.id.to_string()})).await;
    assert!(matches!(no_collection, Err(JobError::Discard(_))));
    let gone = handle_sync(
        state.clone(),
        json!({"user_id": Uuid::now_v7().to_string(), "collection": collection}),
    )
    .await;
    assert!(matches!(gone, Err(JobError::Discard(_))));

    let local = local_user(&state.db, "dave").await;
    handle_sync(
        state,
        json!({"user_id": local.id.to_string(), "collection": collection}),
    )
    .await
    .expect("a local account is skipped quietly");
}

#[tokio::test]
async fn an_actor_without_featured_tags_has_none() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = state(db.pool().clone());
    let (user, server) = refresh(&state, None, vec!["ignored"]).await;
    server.abort();
    assert_eq!(
        featured_names(&state.db, user.id).await,
        Vec::<String>::new(),
        "no featuredTags, no tags"
    );

    let tag = hashtag::find_or_create(&state.db, "old")
        .await
        .expect("upserts")
        .expect("usable");
    let kept = featured_tag::feature(&state.db, user.id, &tag)
        .await
        .expect("features");
    assert!(kept.entry().is_some());
    let advert = json!({"id": user.ap_id});
    sync_remote(&state, &user, &advert, None).await;
    assert!(
        featured_names(&state.db, user.id).await.is_empty(),
        "an actor that stops advertising the collection loses its tags"
    );
}

#[tokio::test]
async fn an_unreadable_or_foreign_collection_keeps_the_stored_tags() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = state(db.pool().clone());
    let (remote, server) =
        refresh(&state, Some("/users/alice/collections/tags"), vec!["kept"]).await;
    run_queued(&state).await;

    let missing = json!({"featuredTags": format!("{}/collections/gone", remote.ap_id)});
    sync_remote(&state, &remote, &missing, None).await;
    let foreign = json!({"featuredTags": "https://elsewhere.example/tags"});
    sync_remote(&state, &remote, &foreign, None).await;
    server.abort();

    assert_eq!(
        featured_names(&state.db, remote.id).await,
        ["kept"],
        "a 404 and a collection on another origin changed nothing"
    );
}

#[tokio::test]
async fn an_id_less_collection_is_read() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = state(db.pool().clone());
    let peer = Peer {
        base: String::new(),
        tags: vec!["fedlab", "Rust"],
        advertised: Some("/users/alice/collections/tags".to_owned()),
        suspended: false,
        id_less: true,
        redirect_to: None,
    };

    let (user, server) = refresh_peer(&state, peer).await;
    run_queued(&state).await;
    server.abort();

    assert_eq!(
        featured_names(&state.db, user.id).await,
        ["fedlab", "Rust"],
        "a collection without an id is read"
    );
}

#[tokio::test]
async fn a_collection_redirected_to_another_host_is_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = state(db.pool().clone());
    let listener = bind().await;
    let attacker_base = origin(&listener);
    let attacker = spawn(
        listener,
        Router::new()
            .route("/users/alice/collections/tags", get(collection))
            .with_state(Peer {
                base: attacker_base.clone(),
                tags: vec!["evil"],
                advertised: None,
                suspended: false,
                id_less: true,
                redirect_to: None,
            }),
    );
    let peer = Peer {
        base: String::new(),
        tags: vec!["unused"],
        advertised: Some("/users/alice/collections/tags".to_owned()),
        suspended: false,
        id_less: true,
        redirect_to: Some(format!("{attacker_base}/users/alice/collections/tags")),
    };
    let (user, server) = refresh_peer(&state, peer).await;
    feature_named(&state.db, user.id, "kept").await;

    run_queued(&state).await;
    server.abort();
    attacker.abort();

    assert_eq!(
        featured_names(&state.db, user.id).await,
        ["kept"],
        "a body served from another host changed nothing"
    );
}

#[tokio::test]
async fn an_inline_collection_is_read_without_a_fetch() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = state(db.pool().clone());
    let remote = remote_user(&state.db, "bob").await;
    let advert = json!({"featuredTags": {
        "type": "Collection",
        "items": [{"type": "Hashtag", "name": "#inline"}],
    }});
    sync_remote(&state, &remote, &advert, None).await;
    assert_eq!(featured_names(&state.db, remote.id).await, ["inline"]);
}

#[tokio::test]
async fn the_collection_keeps_the_casing_and_the_href_stays_lowercase() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let tag = hashtag::find_or_create(&pool, "FedLabR4")
        .await
        .expect("upserts")
        .expect("usable");
    let shown = featured_tag::display_name("#FedLabR4", &tag);
    let featured = featured_tag::feature_as(&pool, alice.id, &tag, &shown)
        .await
        .expect("features");
    assert!(featured.entry().is_some(), "the tag fits");

    let document = featured_tags_document(&pool, &Config::for_tests(), &alice)
        .await
        .expect("the document builds");

    assert_eq!(
        document["items"],
        json!([{
            "type": "Hashtag",
            "href": format!("{TEST_BASE_URL}/tags/fedlabr4"),
            "name": "#FedLabR4",
        }]),
        "the name keeps the owner's casing, the href slug does not"
    );
}

#[tokio::test]
async fn a_refresh_follows_the_casing_the_peer_now_uses() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = state(db.pool().clone());
    let remote = remote_user(&state.db, "bob").await;
    let first = json!({"featuredTags": {"items": [{"type": "Hashtag", "name": "#fedlabr4"}]}});
    sync_remote(&state, &remote, &first, None).await;
    assert_eq!(featured_names(&state.db, remote.id).await, ["fedlabr4"]);

    let second = json!({"featuredTags": {"items": [{"type": "Hashtag", "name": "#FedLabR4"}]}});
    sync_remote(&state, &remote, &second, None).await;
    assert_eq!(
        featured_names(&state.db, remote.id).await,
        ["FedLabR4"],
        "the same tag, now in the peer's new casing, is still one row"
    );
}

/// Marks the mirror `user_id` as suspended by its origin and reads it back.
async fn suspend_remote(pool: &PgPool, user_id: Uuid) -> User {
    let marked = sqlx::query("UPDATE users SET remote_suspended = true WHERE id = $1")
        .bind(user_id)
        .execute(pool)
        .await
        .expect("the suspension stores")
        .rows_affected();
    assert_eq!(marked, 1, "one mirror suspended");
    crate::models::user::get_by_id(pool, user_id)
        .await
        .expect("the mirror reads")
        .expect("the mirror exists")
}

/// Features the tag `name` on `user_id`.
async fn feature_named(pool: &PgPool, user_id: Uuid, name: &str) {
    let tag = hashtag::find_or_create(pool, name)
        .await
        .expect("upserts")
        .expect("usable");
    let featured = featured_tag::feature(pool, user_id, &tag)
        .await
        .expect("features");
    assert!(featured.entry().is_some(), "the tag fits");
}

#[tokio::test]
async fn a_suspended_actor_fetch_queues_no_tags_sync() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = state(db.pool().clone());
    let (user, server) = refresh_as(
        &state,
        Some("/users/alice/collections/tags"),
        vec!["fedlab"],
        true,
    )
    .await;
    server.abort();

    assert!(user.is_suspended(), "the mirror stores the suspension");
    assert!(
        queued_syncs(&state.db).await.is_empty(),
        "a suspended actor's collection is not queued"
    );

    feature_named(&state.db, user.id, "kept").await;
    let suspended = suspend_remote(&state.db, user.id).await;
    enqueue_sync(&state, &suspended, &json!({"id": user.ap_id})).await;
    assert_eq!(
        featured_names(&state.db, user.id).await,
        ["kept"],
        "a suspended account's stored tags are not cleared"
    );
    assert!(queued_syncs(&state.db).await.is_empty(), "nothing queued");
}

#[tokio::test]
async fn the_tags_job_skips_a_suspended_account() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = state(db.pool().clone());
    let bob = remote_user(&state.db, "bob").await;
    feature_named(&state.db, bob.id, "kept").await;
    let _suspended = suspend_remote(&state.db, bob.id).await;

    handle_sync(
        state.clone(),
        json!({
            "user_id": bob.id.to_string(),
            "collection": "http://127.0.0.1:9/users/bob/collections/tags",
        }),
    )
    .await
    .expect("a suspended account is skipped quietly");

    assert_eq!(
        featured_names(&state.db, bob.id).await,
        ["kept"],
        "the stored set is unchanged"
    );
}

#[test]
fn a_collection_kind_names_its_collection() {
    assert_eq!(CollectionKind::FeaturedTags.label(), "featured tags");
    assert_eq!(CollectionKind::Featured.label(), "featured");
    assert_eq!(CollectionKind::Outbox.label(), "outbox");
}

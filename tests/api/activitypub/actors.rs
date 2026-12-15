//! The actor surface over HTTP: the JSON-LD schema document served at
//! `GET /schemas/litepub-0.1.jsonld` and the actor documents served at
//! `GET /users/{nickname}` — the whole Pleroma `user.json` document of a
//! provisioned account, its stable key set, the locked, bot and media
//! variations, the `Accept` negotiation between `ActivityPub` clients,
//! browsers and everyone else, and the 404 and 410 answers for accounts
//! this route does not serve.

use axum::{Router, http::StatusCode};
use serde_json::{Value, json};
use wired_be::{
    config::Toggle,
    models::{
        activitypub_actor::ActivityPubActorWrite,
        custom_emoji::{self, NewCustomEmoji},
        user::{Flag, NewUser},
    },
    util::time::mastodon_time,
};

use super::support::{
    ACTIVITY_JSON, ACTOR_KEYS, BASE, PUBLIC_PEM, fetch_activity_json, fetch_actor, keys_with,
};
use crate::common;

/// `GET /schemas/litepub-0.1.jsonld` — the JSON-LD context document the
/// `@context` of the `Note`/`Question` and activity documents names. It is
/// one fixed document served to anyone, no `Accept` negotiation and no
/// signature, holding the vocabulary terms those documents actually use.
#[tokio::test]
async fn the_litepub_schema_document_is_served() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let app = common::test_app(pool);
    let response = common::TestRequest::get("/schemas/litepub-0.1.jsonld")
        .send(&app)
        .await;
    assert_eq!(response.status, StatusCode::OK, "the schema is served");
    assert_eq!(
        response.header("content-type"),
        Some("application/json"),
        "as JSON, like Pleroma's static file"
    );
    let document = response.json_value();
    let context = document
        .get("@context")
        .and_then(Value::as_object)
        .expect("the document is a term map under @context");
    assert_eq!(
        context.get("conversation"),
        Some(&json!({"@id": "ostatus:conversation", "@type": "@id"})),
        "the ostatus conversation reference every note carries"
    );
    assert_eq!(
        context.get("EmojiReact"),
        Some(&json!("litepub:EmojiReact")),
        "the litepub terms"
    );
    assert_eq!(
        context.get("capabilities"),
        Some(&json!("litepub:capabilities")),
        "…all of them…"
    );
    assert_eq!(
        context.get("quoteUrl"),
        Some(&json!("as:quoteUrl")),
        "…the quote pair…"
    );
    assert_eq!(
        context.get("quoteUri"),
        Some(&json!("fedibird:quoteUri")),
        "…"
    );
    assert_eq!(
        context.get("votersCount"),
        Some(&json!("toot:votersCount")),
        "…the poll count…"
    );
    assert_eq!(
        context.get("sensitive"),
        Some(&json!("as:sensitive")),
        "…the content-warning flag…"
    );
    assert_eq!(
        context.get("Hashtag"),
        Some(&json!("as:Hashtag")),
        "…and the tag type…"
    );
    for (term, definition) in [
        ("blurhash", json!("toot:blurhash")),
        (
            "focalPoint",
            json!({"@container": "@list", "@id": "toot:focalPoint"}),
        ),
        ("formerType", json!("as:formerType")),
        (
            "_misskey_quote",
            json!("https://misskey-hub.net/ns#_misskey_quote"),
        ),
        ("ChatMessage", json!("litepub:ChatMessage")),
        ("discoverable", json!("toot:discoverable")),
        ("PropertyValue", json!("schema:PropertyValue")),
    ] {
        assert_eq!(
            context.get(term),
            Some(&definition),
            "…and the actor and media terms, the one map for every document: {term}"
        );
    }
}

/// The whole document a provisioned local account is served as: every key
/// and value of Pleroma's `user.json`, end to end over HTTP, with the
/// `@context` naming the one served schema instead of inlining terms.
#[tokio::test]
async fn a_local_user_is_served_as_its_actor_document() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let alice = common::create_local_user_with(&pool, "alice", |new| NewUser {
        name: "Alice".to_owned(),
        bio: "<p>hello</p>".to_owned(),
        raw_bio: "hello".to_owned(),
        discoverable: Flag::new(true),
        fields: json!([
            {"name": "site", "value": "<a href=\"https://alice.example\">alice.example</a>"}
        ]),
        ..new
    })
    .await;
    let _row = common::write_actor(
        &pool,
        &ActivityPubActorWrite {
            public_key: Some(PUBLIC_PEM.to_owned()),
            ..ActivityPubActorWrite::bare(alice.id)
        },
    )
    .await;

    let document = fetch_actor(&pool, &alice).await;
    assert_eq!(
        document,
        json!({
            "@context": [
                "https://www.w3.org/ns/activitystreams",
                "https://w3id.org/security/v1",
                format!("{BASE}/schemas/litepub-0.1.jsonld"),
                {"@language": "und"},
            ],
            "id": format!("{BASE}/users/alice"),
            "type": "Person",
            "preferredUsername": "alice",
            "name": "Alice",
            "summary": "<p>hello</p>",
            "url": format!("{BASE}/users/alice"),
            "inbox": format!("{BASE}/users/alice/inbox"),
            "outbox": format!("{BASE}/users/alice/outbox"),
            "followers": format!("{BASE}/users/alice/followers"),
            "following": format!("{BASE}/users/alice/following"),
            "featured": format!("{BASE}/users/alice/collections/featured"),
            "featuredTags": format!("{BASE}/users/alice/collections/tags"),
            "endpoints": {
                "sharedInbox": format!("{BASE}/inbox"),
                "oauthAuthorizationEndpoint": format!("{BASE}/oauth/authorize"),
                "oauthTokenEndpoint": format!("{BASE}/oauth/token"),
                "oauthRegistrationEndpoint": format!("{BASE}/api/v1/apps"),
            },
            "publicKey": {
                "id": format!("{BASE}/users/alice#main-key"),
                "owner": format!("{BASE}/users/alice"),
                "publicKeyPem": PUBLIC_PEM,
            },
            "manuallyApprovesFollowers": false,
            "discoverable": true,
            "attachment": [{
                "type": "PropertyValue",
                "name": "site",
                "value": "<a href=\"https://alice.example\">alice.example</a>",
            }],
            "published": mastodon_time(&alice.inserted_at),
            "tag": [],
            "alsoKnownAs": [],
            "capabilities": {"acceptsChatMessages": true},
        }),
        "the actor document of a provisioned local user"
    );
}

/// A user with nothing filled in still renders every documented key — and
/// neither `icon` nor `image`.
#[tokio::test]
async fn a_bare_user_has_the_documented_key_set() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let alice = common::create_local_user(&pool, "alice").await;
    let document = fetch_actor(&pool, &alice).await;
    assert_eq!(common::sorted_keys(&document), ACTOR_KEYS, "exact key set");
    assert_eq!(
        document["endpoints"],
        json!({
            "sharedInbox": format!("{BASE}/inbox"),
            "oauthAuthorizationEndpoint": format!("{BASE}/oauth/authorize"),
            "oauthTokenEndpoint": format!("{BASE}/oauth/token"),
            "oauthRegistrationEndpoint": format!("{BASE}/api/v1/apps"),
        }),
        "the endpoints are the instance's own"
    );
    assert_eq!(
        document["publicKey"],
        json!({
            "id": format!("{BASE}/users/alice#main-key"),
            "owner": format!("{BASE}/users/alice"),
            "publicKeyPem": Value::Null,
        }),
        "a row without key material keeps the key id and owner"
    );
    assert_eq!(
        document["published"],
        mastodon_time(&alice.inserted_at),
        "published is the insert time in the wire format"
    );
    assert_eq!(
        document["capabilities"],
        json!({"acceptsChatMessages": true}),
        "the litepub capabilities object"
    );
}

/// The `featured` address the actor document advertises is a served
/// collection: a peer matching a pin's `Add` target against it can read it.
#[tokio::test]
async fn the_advertised_featured_address_is_served() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let alice = common::create_local_user(&pool, "alice").await;
    let document = fetch_actor(&pool, &alice).await;
    let featured = document["featured"].as_str().expect("a featured address");
    assert_eq!(featured, format!("{BASE}/users/alice/collections/featured"));
    let path = featured
        .strip_prefix(BASE)
        .expect("the address is on this instance");
    let app = common::test_app(pool);

    let response = fetch_activity_json(&app, path).await;

    common::assert_answer(&response, StatusCode::OK, "the advertised featured address");
}

/// `locked` is what `manuallyApprovesFollowers` means; it changes no key.
#[tokio::test]
async fn a_locked_user_approves_followers_manually() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let alice = common::create_local_user_with(&pool, "alice", |new| NewUser {
        locked: Flag::new(true),
        ..new
    })
    .await;
    let document = fetch_actor(&pool, &alice).await;
    assert_eq!(
        document["manuallyApprovesFollowers"], true,
        "the stored flag is the ActivityPub field"
    );
    assert_eq!(
        common::sorted_keys(&document),
        ACTOR_KEYS,
        "the key set is stable"
    );
}

/// A bot federates as its `actor_type`: Pleroma emits no `bot` key, so the
/// type is what says it.
#[tokio::test]
async fn a_bot_is_federated_by_its_actor_type() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let alice = common::create_local_user_with(&pool, "alice", |new| NewUser {
        actor_type: "Service".to_owned(),
        bot: Flag::new(true),
        ..new
    })
    .await;
    let document = fetch_actor(&pool, &alice).await;
    assert_eq!(document["type"], "Service", "the stored actor type");
    assert_eq!(document["preferredUsername"], "alice", "still alice");
    assert!(
        document.get("bot").is_none(),
        "the bot flag itself is not federated"
    );
    assert_eq!(
        common::sorted_keys(&document),
        ACTOR_KEYS,
        "the key set is stable"
    );
}

/// An avatar becomes `icon` and a banner `image`, each an `Image` object;
/// an account with only an avatar gets only `icon`.
#[tokio::test]
async fn an_avatar_user_carries_icon_and_image() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let alice = common::create_local_user_with(&pool, "alice", |new| NewUser {
        avatar_url: Some(format!("{BASE}/avatar.png")),
        banner_url: Some(format!("{BASE}/banner.png")),
        ..new
    })
    .await;
    let document = fetch_actor(&pool, &alice).await;
    assert_eq!(
        document["icon"],
        json!({"type": "Image", "url": format!("{BASE}/avatar.png")}),
        "the avatar is an Image"
    );
    assert_eq!(
        document["image"],
        json!({"type": "Image", "url": format!("{BASE}/banner.png")}),
        "the banner is an Image"
    );
    assert_eq!(
        common::sorted_keys(&document),
        keys_with(&["icon", "image"]),
        "media adds its keys"
    );

    let carol = common::create_local_user_with(&pool, "carol", |new| NewUser {
        avatar_url: Some(format!("{BASE}/avatar.png")),
        ..new
    })
    .await;
    let carol_document = fetch_actor(&pool, &carol).await;
    assert_eq!(
        common::sorted_keys(&carol_document),
        keys_with(&["icon"]),
        "an avatar alone adds only icon"
    );
}

/// `application/ld+json` with the `ActivityStreams` profile is an
/// `ActivityPub` client, and so is an `Accept` that names it among others.
#[tokio::test]
async fn ld_json_clients_get_the_actor_too() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let alice = common::create_local_user(&pool, "alice").await;
    let app = common::test_app(pool.clone());
    for accept in [
        "application/ld+json; profile=\"https://www.w3.org/ns/activitystreams\"",
        "application/ld+json",
        "text/html, application/activity+json;q=0.9",
    ] {
        let response = common::TestRequest::get(&format!("/users/{}", alice.nickname))
            .header("accept", accept)
            .send(&app)
            .await;
        assert_eq!(
            response.status,
            StatusCode::OK,
            "{accept} names an ActivityPub media type"
        );
        assert_eq!(
            response.header("content-type"),
            Some(ACTIVITY_JSON),
            "{accept} gets the ActivityPub media type"
        );
        assert_eq!(
            response.header("vary"),
            Some("Accept"),
            "{accept} sees the negotiation"
        );
        assert_eq!(
            response.json_value()["id"],
            format!("{BASE}/users/alice"),
            "{accept} gets alice's document"
        );
    }
}

/// Asserts `response` is the 302 to alice's frontend profile page, varying on `Accept`.
fn assert_profile_redirect(response: &common::TestResponse, what: &str) {
    assert_eq!(
        response.status,
        StatusCode::FOUND,
        "{what} is redirected, not served a document"
    );
    assert_eq!(
        response.header("location"),
        Some("https://test.example/users/alice"),
        "{what} is sent to the frontend profile URL"
    );
    assert_eq!(
        response.header("vary"),
        Some("Accept"),
        "the redirect for {what} says it varies on Accept"
    );
}

/// A browser or link-preview fetcher is not an `ActivityPub` client.
///
/// `text/html`, `*/*`, `text/*` and a blank `Accept` get Pleroma's redirect
/// to the frontend profile page, 302 with
/// `Location: {FRONTEND_BASE_URL}/users/{nickname}`, as Pleroma's
/// `:accepts_html_xml_json` pipeline serves them HTML. A client that names
/// another format (`application/json`, `text/plain`) still gets the
/// router-level 404 (this backend is API-only and serves no HTML, decision
/// 1).
#[tokio::test]
async fn a_browser_is_redirected_to_the_frontend() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let alice = common::create_local_user(&pool, "alice").await;
    let app = common::test_app(pool.clone());
    for accept in [
        "text/html",
        "text/html,application/xhtml+xml",
        "*/*",
        "text/*",
        "image/webp,*/*",
        "",
    ] {
        let response = common::TestRequest::get(&format!("/users/{}", alice.nickname))
            .header("accept", accept)
            .send(&app)
            .await;
        assert_profile_redirect(&response, &format!("Accept {accept:?}"));
    }
    for accept in [
        "application/json",
        "application/activity+xml",
        "text/plain",
        "application/xml",
    ] {
        let response = common::TestRequest::get(&format!("/users/{}", alice.nickname))
            .header("accept", accept)
            .send(&app)
            .await;
        assert_eq!(
            response.status,
            StatusCode::NOT_FOUND,
            "{accept} is neither an ActivityPub client nor a browser"
        );
        assert_eq!(
            response.header("content-type"),
            Some("application/json"),
            "the 404 for {accept} is JSON"
        );
        assert_eq!(
            response.header("vary"),
            Some("Accept"),
            "the 404 for {accept} says it varies on Accept"
        );
        assert_eq!(
            response.json_value(),
            json!({"error": "Not found"}),
            "the fallback wording for {accept}"
        );
    }
}

/// A `GET /users/{nickname}` with no `Accept` at all, as crawlers send, is a page ask.
#[tokio::test]
async fn a_request_without_accept_is_sent_to_the_profile_page() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let _alice = common::create_local_user(&pool, "alice").await;
    let app = common::test_app(pool);
    let response = common::TestRequest::get("/users/alice").send(&app).await;
    assert_profile_redirect(&response, "a request with no Accept");
}

/// The production regression: a `HEAD` probe with `Accept: */*` gets the 302, not the 404.
#[tokio::test]
async fn a_head_probe_with_wildcard_accept_is_redirected() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let _alice = common::create_local_user(&pool, "alice").await;
    let app = common::test_app(pool);
    let response = common::TestRequest::head("/users/alice")
        .header("accept", "*/*")
        .send(&app)
        .await;
    assert_profile_redirect(&response, "a wildcard HEAD");
}

/// Under `AUTHORIZED_FETCH`, an unsigned wildcard or Accept-less ask still gets the 302.
///
/// The negotiation answers before the signature gate, as it does for a
/// browser's `text/html`, so no 401 is demanded.
#[tokio::test]
async fn unsigned_wildcard_asks_are_redirected_under_authorized_fetch() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let mut config = common::test_config();
    config.fetch.authorized_fetch = Toggle::new(true);
    let _alice = common::create_local_user(&pool, "alice").await;
    let app = common::test_app_with_config(pool, config);
    let wildcard = common::TestRequest::get("/users/alice")
        .header("accept", "*/*")
        .send(&app)
        .await;
    assert_profile_redirect(&wildcard, "an unsigned wildcard GET");
    let bare = common::TestRequest::get("/users/alice").send(&app).await;
    assert_profile_redirect(&bare, "an unsigned Accept-less GET");
}

/// An unknown nickname and a remote mirror are both 404s: this route serves
/// this instance's actors only (decision 7).
#[tokio::test]
async fn unknown_and_remote_users_are_not_found() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let bob = common::create_remote_user(&pool, "bob", "remote.example").await;
    let app = common::test_app(pool.clone());
    for path in ["/users/nobody", &format!("/users/{}", bob.nickname)] {
        let response = fetch_activity_json(&app, path).await;
        assert_eq!(
            response.status,
            StatusCode::NOT_FOUND,
            "{path} is not local"
        );
        assert_eq!(
            response.header("vary"),
            Some("Accept"),
            "{path} says it varies on Accept"
        );
        assert_eq!(
            response.json_value(),
            json!({"error": "Not found"}),
            "{path} keeps the fallback body"
        );
    }
}

/// Stamps `suspended_at` on account `id`, the mark of a suspension.
async fn stamp_suspension(pool: &sqlx::PgPool, id: uuid::Uuid) {
    let stamped = sqlx::query("UPDATE users SET suspended_at = now() WHERE id = $1")
        .bind(id)
        .execute(pool)
        .await
        .expect("the suspension stamps")
        .rows_affected();
    assert_eq!(stamped, 1, "one account is suspended");
}

/// A disabled local account still resolves, as itself: the full profile and
/// no `suspended` flag, until a suspension stamps it.
#[tokio::test]
async fn a_disabled_user_resolves_with_its_profile_until_suspended() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let alice = common::create_local_user_with(&pool, "alice", |new| NewUser {
        is_active: Flag::new(false),
        ..new
    })
    .await;
    let app = common::test_app(pool.clone());
    let path = format!("/users/{}", alice.nickname);
    let disabled = fetch_activity_json(&app, &path).await;
    assert_eq!(
        disabled.status,
        StatusCode::OK,
        "a disabled account resolves"
    );
    assert!(
        disabled.json_value().get("suspended").is_none(),
        "a plain disable is no suspension: the full profile, no flag"
    );
    stamp_suspension(&pool, alice.id).await;
    let suspended = fetch_activity_json(&app, &path).await;
    assert_eq!(
        suspended.json_value()["suspended"],
        true,
        "the stamp makes it say suspended"
    );
}

/// A deactivated or suspended local account still answers 200, with the
/// minimal document saying `"suspended": true` — a 410 would make a peer
/// delete the account, which enabling it again cannot undo. A deleted account
/// is the 410, and a browser still gets the frontend redirect.
#[tokio::test]
async fn a_deactivated_user_resolves_as_suspended_and_a_deleted_one_is_gone() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let alice = common::create_local_user_with(&pool, "alice", |new| NewUser {
        is_active: Flag::new(false),
        ..new
    })
    .await;
    stamp_suspension(&pool, alice.id).await;
    let app = common::test_app(pool.clone());
    let response = fetch_activity_json(&app, &format!("/users/{}", alice.nickname)).await;
    assert_eq!(
        response.status,
        StatusCode::OK,
        "a suspended local account still resolves"
    );
    assert_eq!(
        response.header("vary"),
        Some("Accept"),
        "the answer says it varies on Accept"
    );
    let document = response.json_value();
    assert_eq!(document["suspended"], true, "and says it is suspended");
    assert_eq!(document["id"], alice.ap_id, "under its own id");
    assert_eq!(
        document["publicKey"]["owner"], alice.ap_id,
        "with the key object peers verify its signatures with"
    );
    assert!(document["inbox"].is_string(), "and its inbox");
    for stripped in ["name", "summary", "icon", "image", "attachment", "tag"] {
        assert!(
            document.get(stripped).is_none(),
            "{stripped} is stripped from the suspended document"
        );
    }

    let doomed = common::create_local_user(&pool, "doomed").await;
    let stamped =
        sqlx::query("UPDATE users SET is_active = false, deleted_at = now() WHERE id = $1")
            .bind(doomed.id)
            .execute(&pool)
            .await
            .expect("the deletion stamps")
            .rows_affected();
    assert_eq!(stamped, 1, "one account is being deleted");
    let gone = fetch_activity_json(&app, &format!("/users/{}", doomed.nickname)).await;
    assert_eq!(
        gone.status,
        StatusCode::GONE,
        "an account whose deletion started is gone"
    );
    assert_eq!(
        gone.header("content-type"),
        Some("application/json"),
        "the 410 is JSON like every error"
    );
    assert_eq!(
        gone.header("vary"),
        Some("Accept"),
        "the 410 says it varies on Accept"
    );
    assert_eq!(
        gone.json_value(),
        json!({"error": "Gone"}),
        "the 410 body follows decision 8"
    );

    let browser = common::TestRequest::get(&format!("/users/{}", alice.nickname))
        .header("accept", "text/html")
        .send(&app)
        .await;
    assert_eq!(
        browser.status,
        StatusCode::FOUND,
        "a browser is redirected to the frontend, gone or not — the \
         frontend decides what to show there"
    );
    assert_eq!(
        browser.header("location"),
        Some("https://test.example/users/alice"),
        "the redirect is the ordinary frontend profile URL"
    );
}

/// The Atom/RSS account feed addresses are not served: the account feed in
/// its three spellings falls through to the app-wide JSON 404 (marked
/// `x-wired-fallback: 1`), whatever `Accept` says, for a user that exists.
/// (`/tags/{name}` is a page redirect to the frontend since WBE-1231.)
#[tokio::test]
async fn the_feed_addresses_fall_through_to_the_fallback() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let _alice = common::create_local_user(&pool, "alice").await;
    let app = common::test_app(pool.clone());
    for path in [
        "/users/alice/feed.atom",
        "/users/alice/feed.rss",
        "/users/alice/feed",
    ] {
        let response = common::TestRequest::get(path).send(&app).await;
        assert_eq!(
            response.status,
            StatusCode::NOT_FOUND,
            "{path} is no route of an API-only backend"
        );
        assert_eq!(
            response.header("x-wired-fallback"),
            Some("1"),
            "{path} is answered by the router fallback, not a handler"
        );
    }
}

/// With the feed subpaths gone the actor address itself still negotiates:
/// `Accept: application/activity+json` on `/users/alice` is the actor
/// document.
#[tokio::test]
async fn the_actor_address_still_serves_activity_json() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let _alice = common::create_local_user(&pool, "alice").await;
    let app = common::test_app(pool.clone());
    let response = common::TestRequest::get("/users/alice")
        .header("accept", "application/activity+json")
        .send(&app)
        .await;
    assert_eq!(response.status, StatusCode::OK, "the actor is served");
    assert_eq!(
        response.header("content-type"),
        Some(ACTIVITY_JSON),
        "as ActivityPub JSON"
    );
    assert_eq!(
        response.json_value()["id"],
        format!("{BASE}/users/alice"),
        "alice's own document"
    );
}

/// A frontend on its own origin: a browser on `/users/alice` is sent to
/// `FRONTEND_BASE_URL`, not `BASE_URL`, while an `ActivityPub` client still
/// gets the JSON document, and both answers vary on `Accept`.
#[tokio::test]
async fn the_actor_redirect_follows_the_frontend_origin() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let _alice = common::create_local_user(&pool, "alice").await;
    let mut config = common::test_config();
    config.frontend_base_url = "https://fe.example".to_owned();
    let app = common::test_app_with_config(pool, config);

    let browser = common::TestRequest::get("/users/alice")
        .header("accept", "text/html")
        .send(&app)
        .await;
    assert_eq!(browser.status, StatusCode::FOUND, "a browser redirects");
    assert_eq!(
        browser.header("location"),
        Some("https://fe.example/users/alice"),
        "to the frontend origin, not the base URL"
    );
    assert_eq!(
        browser.header("vary"),
        Some("Accept"),
        "the redirect varies on Accept"
    );

    let federating = fetch_activity_json(&app, "/users/alice").await;
    assert_eq!(
        federating.status,
        StatusCode::OK,
        "an ActivityPub client still gets the document"
    );
    assert_eq!(
        federating.header("vary"),
        Some("Accept"),
        "the document varies on Accept"
    );
    assert_eq!(
        federating.json_value()["id"],
        format!("{BASE}/users/alice"),
        "whose id stays on the base URL"
    );
}

/// The profile's custom emoji ride the served actor's `tag` as `Emoji`
/// tags: one per local emoji used in the name, bio or a field; a shortcode
/// with no emoji row adds none.
#[tokio::test]
async fn profile_custom_emoji_are_tagged_on_the_served_actor() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let url = format!("{BASE}/emoji/wiredcat.png");
    let _stored = custom_emoji::upsert(&pool, &NewCustomEmoji::local("wiredcat", &url))
        .await
        .expect("the emoji stores");
    let alice = common::create_local_user_with(&pool, "alice", |new| NewUser {
        name: "Alice :wiredcat: A".to_owned(),
        raw_bio: "bio :wiredcat: :nosuch:".to_owned(),
        fields: json!([{"name": "emoji :wiredcat:", "value": ":wiredcat:"}]),
        ..new
    })
    .await;

    let document = fetch_actor(&pool, &alice).await;
    assert_eq!(
        document["tag"],
        json!([{
            "type": "Emoji",
            "id": url,
            "name": ":wiredcat:",
            "icon": {"type": "Image", "url": url},
        }]),
        "one tag for the known emoji, however often it is used"
    );
}

/// The served document's `publicKey` and `inbox` are the account's
/// `activitypub_actors` row's: the served JSON follows that table alone.
#[tokio::test]
async fn the_actor_document_takes_its_key_and_inbox_from_activitypub_actors() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let alice = common::create_local_user(&pool, "alice").await;
    let row_pem = "-----BEGIN PUBLIC KEY-----\nMIIB-ACTOR-ROW\n-----END PUBLIC KEY-----\n";
    let row_inbox = format!("{BASE}/inboxes/alice");
    let _row = common::write_actor(
        &pool,
        &ActivityPubActorWrite {
            public_key: Some(row_pem.to_owned()),
            inbox: Some(row_inbox.clone()),
            ..ActivityPubActorWrite::bare(alice.id)
        },
    )
    .await;

    let document = fetch_actor(&pool, &alice).await;
    assert_eq!(
        document["publicKey"]["publicKeyPem"],
        json!(row_pem),
        "the key is the row's"
    );
    assert_eq!(
        document["inbox"],
        json!(row_inbox),
        "the inbox is the row's, not the built address"
    );
    assert_eq!(
        document["publicKey"]["id"],
        json!(format!("{BASE}/users/alice#main-key")),
        "the key id stays the actor id with the fragment"
    );
}

/// Every route behind the actor gates sends a browser to the frontend's
/// `/users/{nickname}` page on `FRONTEND_BASE_URL`, not to the sub-path it
/// asked for and not to the base URL.
#[tokio::test]
async fn every_actor_gated_route_redirects_browsers_to_the_users_page() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let _alice = common::create_local_user(&pool, "alice").await;
    let mut config = common::test_config();
    config.frontend_base_url = "https://fe.example".to_owned();
    let app = common::test_app_with_config(pool, config);

    for path in [
        "/users/alice",
        "/users/alice/outbox",
        "/users/alice/followers",
        "/users/alice/following",
        "/users/alice/collections/featured",
        "/users/alice/collections/tags",
    ] {
        let response = common::TestRequest::get(path)
            .header("accept", "text/html")
            .send(&app)
            .await;
        assert_eq!(
            response.status,
            StatusCode::FOUND,
            "{path} redirects a browser"
        );
        assert_eq!(
            response.header("location"),
            Some("https://fe.example/users/alice"),
            "{path} is sent to the frontend users page"
        );
    }
}

/// A nickname that cannot ride a `Location` header names no page: the
/// browser gets the plain 404 on every actor-gated route.
#[tokio::test]
async fn a_nickname_no_location_header_can_carry_is_the_plain_404() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let app = common::test_app(pool);

    for path in [
        "/users/bad%0Anickname",
        "/users/bad%0Anickname/outbox",
        "/users/bad%0Anickname/followers",
        "/users/bad%0Anickname/following",
        "/users/bad%0Anickname/collections/featured",
        "/users/bad%0Anickname/collections/tags",
    ] {
        let response = common::TestRequest::get(path)
            .header("accept", "text/html")
            .send(&app)
            .await;
        assert_eq!(response.status, StatusCode::NOT_FOUND, "{path} is a 404");
        assert_eq!(
            response.json_value(),
            json!({"error": "Not found"}),
            "{path} keeps the fallback body"
        );
    }
}

/// The five collection paths of `alice`.
const COLLECTION_PATHS: [&str; 5] = [
    "/users/alice/outbox",
    "/users/alice/followers",
    "/users/alice/following",
    "/users/alice/collections/featured",
    "/users/alice/collections/tags",
];

/// `GET`s `path` with `accept` as its `Accept`, or with none when `accept` is `None`.
async fn get_collection(app: &Router, path: &str, accept: Option<&str>) -> common::TestResponse {
    let request = common::TestRequest::get(path);
    match accept {
        Some(value) => request.header("accept", value).send(app).await,
        None => request.send(app).await,
    }
}

/// `application/json`, wildcard, blank and absent asks get every collection as JSON.
///
/// Pleroma's `accepts ["activity+json", "json"]` picks JSON for these, so
/// the collection is the same document an `ActivityPub` `Accept` gets.
#[tokio::test]
async fn json_and_wildcard_asks_get_every_actor_collection() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let _alice = common::create_local_user(&pool, "alice").await;
    let app = common::test_app(pool);

    let accepts = [
        Some("application/json"),
        Some("*/*"),
        Some("application/*"),
        Some("application/json, */*;q=0.8"),
        Some(""),
        None,
    ];
    for path in COLLECTION_PATHS {
        for accept in accepts {
            let response = get_collection(&app, path, accept).await;
            assert_eq!(
                response.status,
                StatusCode::OK,
                "{path} with {accept:?} is served"
            );
            assert_eq!(
                response.header("content-type"),
                Some("application/activity+json; charset=utf-8"),
                "{path} with {accept:?} is ActivityPub JSON"
            );
            assert_eq!(
                response.header("vary"),
                Some("Accept"),
                "{path} with {accept:?} varies"
            );
            assert_eq!(
                response.header("location"),
                None,
                "{path} with {accept:?} does not redirect"
            );
            let id = response.json_value()["id"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            assert!(id.ends_with(path), "{path} with {accept:?} has id {id}");
        }
    }
}

/// Other non-`ActivityPub` asks keep the 404 on the collections, with no redirect.
#[tokio::test]
async fn other_non_activitypub_asks_stay_404_on_collections() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let _alice = common::create_local_user(&pool, "alice").await;
    let app = common::test_app(pool);

    for path in COLLECTION_PATHS {
        for accept in ["text/plain", "application/xml", "text/*"] {
            let response = get_collection(&app, path, Some(accept)).await;
            assert_eq!(
                response.status,
                StatusCode::NOT_FOUND,
                "{path} with {accept} is a 404"
            );
            assert_eq!(
                response.header("location"),
                None,
                "{path} with {accept} does not redirect"
            );
            assert_eq!(
                response.json_value(),
                json!({"error": "Not found"}),
                "{path} with {accept} keeps the fallback body"
            );
        }
    }
}

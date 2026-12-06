//! Tests of what a refresh records about hidden follow collections: the
//! `hide_*` flags and the counts that are withheld.

use super::*;
use crate::{
    entities::account::Account,
    federation::remote_counts::collection::{Collection, Shown, decide},
    models::user::Hidden,
};

/// A Pleroma collection document with a `first` page and the given `totalItems`.
fn collection_with_first(name: &str, total: Option<u64>) -> Reply {
    let mut body = json!({
        "id": format!("{{origin}}/users/bob/{name}"),
        "type": "OrderedCollection",
        "first": format!("{{origin}}/users/bob/{name}?page=1"),
    });
    if let (Some(count), Some(object)) = (total, body.as_object_mut()) {
        let _previous = object.insert("totalItems".to_owned(), json!(count));
    }
    (StatusCode::OK, body)
}

/// A collection page that answers.
fn page_ok() -> Reply {
    (
        StatusCode::OK,
        json!({"type": "OrderedCollectionPage", "orderedItems": []}),
    )
}

/// A collection page that is refused.
fn page_forbidden() -> Reply {
    (StatusCode::FORBIDDEN, json!({"error": "forbidden"}))
}

/// The four flags of the stored account: followers list and count, then
/// follows list and count.
fn flags(user: &User) -> [bool; 4] {
    [
        user.hide_followers.get(),
        user.hide_followers_count.get(),
        user.hide_follows.get(),
        user.hide_follows_count.get(),
    ]
}

/// Runs a refresh against `replies` and returns the account as stored with the peer.
async fn refreshed(replies: Vec<(&'static str, Reply)>) -> (User, Peer) {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let fixture = Fixture::start(db.pool(), replies).await;
    refresh(&fixture.state, fixture.user.id)
        .await
        .expect("the refresh runs");
    let stored = fixture.stored().await;
    (stored, fixture.finish())
}

#[tokio::test]
async fn a_pleroma_account_that_hides_everything_is_recorded_and_rendered_as_hidden() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let fixture = Fixture::start(
        db.pool(),
        vec![
            ("followers", collection_with_first("followers", None)),
            ("followers?page=1", page_forbidden()),
            ("following", collection_with_first("following", Some(0))),
            ("following?page=1", page_forbidden()),
            ("outbox", total(5)),
        ],
    )
    .await;
    fixture
        .change("UPDATE users SET followers_count = 1 WHERE id = $1")
        .await;

    refresh(&fixture.state, fixture.user.id)
        .await
        .expect("the refresh runs");

    let stored = fixture.stored().await;
    let peer = fixture.finish();
    assert_eq!(stored.remote_followers_count, None, "no count is stored");
    assert_eq!(stored.remote_following_count, None, "the 0 is not a count");
    assert_eq!(
        stored.remote_statuses_count,
        Some(5),
        "the outbox is as before"
    );
    assert_eq!(flags(&stored), [true; 4], "all four flags are set");
    assert_eq!(peer.hit_count(), 5, "three collections and two first pages");
    assert_eq!(peer.signed.load(Ordering::SeqCst), 5, "each one signed");

    let rendered = serde_json::to_value(Account::from_user_for(
        None,
        &stored,
        &Config::for_tests(),
        None,
    ))
    .expect("the account renders");
    assert_eq!(rendered["followers_count"], json!(0), "not the local 1");
    assert_eq!(rendered["following_count"], json!(0), "hidden");
    for key in [
        "hide_followers",
        "hide_follows",
        "hide_followers_count",
        "hide_follows_count",
    ] {
        assert_eq!(rendered["pleroma"][key], json!(true), "{key}");
    }
}

#[tokio::test]
async fn a_mastodon_account_with_everything_visible_stores_the_counts_and_no_flags() {
    let (stored, peer) = refreshed(vec![
        ("followers", collection_with_first("followers", Some(357))),
        ("followers?page=1", page_ok()),
        ("following", collection_with_first("following", Some(329))),
        ("following?page=1", page_ok()),
        ("outbox", total(30993)),
    ])
    .await;

    assert_eq!(stored.remote_followers_count, Some(357), "followers");
    assert_eq!(stored.remote_following_count, Some(329), "following");
    assert_eq!(flags(&stored), [false; 4], "nothing is hidden");
    assert_eq!(peer.hit_count(), 5, "only the first page is probed");
}

#[tokio::test]
async fn a_hidden_count_with_a_visible_list_sets_only_the_count_flags() {
    let (stored, _peer) = refreshed(vec![
        ("followers", collection_with_first("followers", None)),
        ("followers?page=1", page_ok()),
        ("following", collection_with_first("following", None)),
        ("following?page=1", page_ok()),
        ("outbox", total(1)),
    ])
    .await;

    assert_eq!(stored.remote_followers_count, None, "no followers count");
    assert_eq!(stored.remote_following_count, None, "no following count");
    assert_eq!(
        flags(&stored),
        [false, true, false, true],
        "the counts are hidden, the lists are not"
    );
}

#[tokio::test]
async fn a_hidden_list_with_a_shown_count_keeps_the_count() {
    let (stored, _peer) = refreshed(vec![
        ("followers", collection_with_first("followers", Some(12))),
        ("followers?page=1", page_forbidden()),
        ("following", collection_with_first("following", Some(7))),
        ("following?page=1", page_forbidden()),
        ("outbox", total(1)),
    ])
    .await;

    assert_eq!(stored.remote_followers_count, Some(12), "the count is kept");
    assert_eq!(stored.remote_following_count, Some(7), "so is this one");
    assert_eq!(
        flags(&stored),
        [true, false, true, false],
        "the lists are hidden, the counts are not"
    );
}

#[tokio::test]
async fn a_real_zero_with_a_readable_page_hides_nothing() {
    let (stored, _peer) = refreshed(vec![
        ("followers", collection_with_first("followers", Some(0))),
        ("followers?page=1", page_ok()),
        ("following", collection_with_first("following", Some(0))),
        ("following?page=1", (StatusCode::NOT_FOUND, json!({}))),
        ("outbox", total(1)),
    ])
    .await;

    assert_eq!(stored.remote_followers_count, Some(0), "a real zero");
    assert_eq!(
        stored.remote_following_count,
        Some(0),
        "a 404 page is no refusal"
    );
    assert_eq!(flags(&stored), [false; 4], "nothing is hidden");
}

#[tokio::test]
async fn a_refused_collection_is_hidden_without_asking_for_a_page() {
    let (stored, peer) = refreshed(vec![
        ("followers", (StatusCode::FORBIDDEN, json!({}))),
        ("following", (StatusCode::UNAUTHORIZED, json!({}))),
        ("outbox", total(1)),
    ])
    .await;

    assert_eq!(stored.remote_followers_count, None, "no followers count");
    assert_eq!(stored.remote_following_count, None, "no following count");
    assert_eq!(flags(&stored), [true; 4], "both are hidden");
    assert_eq!(peer.hit_count(), 3, "no page was asked for");
}

#[tokio::test]
async fn an_absent_or_gone_collection_is_not_called_hidden() {
    let (stored, _peer) = refreshed(vec![
        ("following", (StatusCode::GONE, json!({}))),
        ("outbox", total(1)),
    ])
    .await;

    assert_eq!(flags(&stored), [false; 4], "unknown is not hidden");
}

#[tokio::test]
async fn a_first_page_that_is_embedded_or_elsewhere_is_not_asked_for() {
    let (stored, peer) = refreshed(vec![
        (
            "followers",
            (
                StatusCode::OK,
                json!({"totalItems": 3, "first": {"type": "OrderedCollectionPage"}}),
            ),
        ),
        (
            "following",
            (
                StatusCode::OK,
                json!({"first": "https://elsewhere.example/following?page=1"}),
            ),
        ),
        ("outbox", total(1)),
    ])
    .await;

    assert_eq!(
        stored.remote_followers_count,
        Some(3),
        "an embedded page is visible"
    );
    assert_eq!(stored.remote_following_count, None, "no count was given");
    assert_eq!(
        flags(&stored),
        [false, false, false, true],
        "only the missing count is hidden"
    );
    assert_eq!(peer.hit_count(), 3, "no first page was fetched");
}

#[tokio::test]
async fn a_flag_set_earlier_is_cleared_when_the_collection_is_visible_again() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let fixture = Fixture::start(
        db.pool(),
        vec![
            ("followers", collection_with_first("followers", Some(4))),
            ("followers?page=1", page_ok()),
            ("following", collection_with_first("following", Some(9))),
            ("following?page=1", page_ok()),
            ("outbox", total(1)),
        ],
    )
    .await;
    fixture
        .change(
            "UPDATE users SET hide_followers = true, hide_followers_count = true, \
             hide_follows = true, hide_follows_count = true WHERE id = $1",
        )
        .await;

    refresh(&fixture.state, fixture.user.id)
        .await
        .expect("the refresh runs");

    let stored = fixture.stored().await;
    let _peer = fixture.finish();
    assert_eq!(flags(&stored), [false; 4], "the flags follow the origin");
    assert_eq!(stored.remote_followers_count, Some(4), "and the counts");
}

#[tokio::test]
async fn a_server_error_on_the_first_page_fails_the_refresh_and_writes_nothing() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let fixture = Fixture::start(
        db.pool(),
        vec![
            ("followers", collection_with_first("followers", Some(1))),
            (
                "followers?page=1",
                (StatusCode::INTERNAL_SERVER_ERROR, json!({})),
            ),
            ("following", total(2)),
            ("outbox", total(3)),
        ],
    )
    .await;
    let earlier = with_earlier_counts(&fixture).await;

    let outcome = refresh(&fixture.state, fixture.user.id).await;

    assert!(
        matches!(&outcome, Err(AppError::BadGateway(_))),
        "a 500 on the page is an error: {outcome:?}"
    );
    assert_kept(&fixture, &earlier).await;
    assert_eq!(
        flags(&fixture.stored().await),
        [false; 4],
        "no flag was written"
    );
    let _peer = fixture.finish();
}

#[tokio::test]
async fn a_local_accounts_flags_are_never_written() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let fixture = Fixture::start(
        db.pool(),
        vec![
            ("followers", (StatusCode::FORBIDDEN, json!({}))),
            ("following", (StatusCode::FORBIDDEN, json!({}))),
            ("outbox", total(1)),
        ],
    )
    .await;
    fixture
        .change("UPDATE users SET local = true WHERE id = $1")
        .await;

    refresh(&fixture.state, fixture.user.id)
        .await
        .expect("the refresh runs");

    let stored = fixture.stored().await;
    let peer = fixture.finish();
    assert_eq!(flags(&stored), [false; 4], "a local user keeps its flags");
    assert_eq!(peer.hit_count(), 0, "nothing was fetched");
}

#[test]
fn the_decision_follows_the_document_and_the_first_page() {
    let shown = |count, list, hidden_count| Shown {
        count,
        hidden: Hidden {
            list,
            count: hidden_count,
        },
    };
    for (kind, first_refused, expected) in [
        (Collection::Count(5), false, shown(Some(5), false, false)),
        (Collection::Count(5), true, shown(Some(5), true, false)),
        (Collection::Count(0), false, shown(Some(0), false, false)),
        (Collection::Count(0), true, shown(None, true, true)),
        (Collection::CountHidden, false, shown(None, false, true)),
        (Collection::CountHidden, true, shown(None, true, true)),
        (Collection::Refused, false, shown(None, true, true)),
        (Collection::Unknown, false, shown(None, false, false)),
    ] {
        assert_eq!(
            decide(kind, first_refused),
            expected,
            "{kind:?} {first_refused}"
        );
    }
}

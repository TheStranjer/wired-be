//! Tests of how a direct activity picks inboxes: recipients that share a
//! shared inbox are delivered to once, a lone recipient keeps their
//! personal inbox, and `bto`/`bcc` recipients always get their personal
//! inbox.

use super::test_support::*;
use super::*;

/// The shared inbox of the first test host.
const SHARED_A: &str = "https://a.example/inbox";
/// The shared inbox of the second test host.
const SHARED_B: &str = "https://b.example/inbox";

/// Two users on host A plus one on host B: A's shared inbox once, and B's
/// lone user at their personal inbox.
#[tokio::test]
async fn a_direct_message_collapses_only_where_recipients_share_an_inbox() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = alice(&pool).await;
    let bob = mirror(
        &pool,
        "bob",
        "a.example",
        "https://a.example/users/bob/inbox",
        Some(SHARED_A),
    )
    .await;
    let carol = mirror(
        &pool,
        "carol",
        "a.example",
        "https://a.example/users/carol/inbox",
        Some(SHARED_A),
    )
    .await;
    let dave = mirror(
        &pool,
        "dave",
        "b.example",
        "https://b.example/users/dave/inbox",
        Some(SHARED_B),
    )
    .await;
    let state = app_state(&pool);
    let activity = json!({
        "id": ACTIVITY_ID,
        "type": "Create",
        "actor": alice.ap_id,
        "to": [bob.ap_id, carol.ap_id, dave.ap_id],
    });

    let count = publish_default(&state, &alice, &activity).await;

    assert_eq!(count, 2, "one delivery per host");
    assert_eq!(
        delivered_inboxes(&pool).await,
        vec![SHARED_A, "https://b.example/users/dave/inbox"],
        "host A's shared inbox, and the lone user on host B at their personal inbox"
    );
}

/// Two users on a host that publishes no shared inbox each get their
/// personal inbox.
#[tokio::test]
async fn a_direct_message_to_a_host_without_a_shared_inbox_goes_to_each_personal_inbox() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = alice(&pool).await;
    let bob = mirror(
        &pool,
        "bob",
        "a.example",
        "https://a.example/users/bob/inbox",
        None,
    )
    .await;
    let carol = mirror(
        &pool,
        "carol",
        "a.example",
        "https://a.example/users/carol/inbox",
        None,
    )
    .await;
    let state = app_state(&pool);
    let activity = json!({
        "id": ACTIVITY_ID,
        "type": "Create",
        "actor": alice.ap_id,
        "to": [bob.ap_id, carol.ap_id],
    });

    let count = publish_default(&state, &alice, &activity).await;

    assert_eq!(count, 2, "no shared inbox, so one delivery each");
    assert_eq!(
        delivered_inboxes(&pool).await,
        vec![
            "https://a.example/users/bob/inbox",
            "https://a.example/users/carol/inbox",
        ],
        "both personal inboxes"
    );
}

/// The same user named in `to` and again in `cc` is still one recipient, so
/// they do not make a shared inbox of their own.
#[tokio::test]
async fn a_recipient_named_twice_is_still_alone_on_their_shared_inbox() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = alice(&pool).await;
    let bob = mirror(
        &pool,
        "bob",
        "a.example",
        "https://a.example/users/bob/inbox",
        Some(SHARED_A),
    )
    .await;
    let state = app_state(&pool);
    let activity = json!({
        "id": ACTIVITY_ID,
        "type": "Create",
        "actor": alice.ap_id,
        "to": [bob.ap_id],
        "cc": [bob.ap_id],
    });

    let count = publish_default(&state, &alice, &activity).await;

    assert_eq!(count, 1, "one recipient, one delivery");
    assert_eq!(
        delivered_inboxes(&pool).await,
        vec!["https://a.example/users/bob/inbox"],
        "a lone recipient keeps their personal inbox"
    );
}

/// One user in `to` and another in `bcc` on a shared-inbox host: each gets a
/// personal inbox, the `to` user because they are now alone on the shared
/// inbox.
#[tokio::test]
async fn a_bcc_recipient_never_shares_an_inbox_with_a_to_recipient() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = alice(&pool).await;
    let bob = mirror(
        &pool,
        "bob",
        "a.example",
        "https://a.example/users/bob/inbox",
        Some(SHARED_A),
    )
    .await;
    let carol = mirror(
        &pool,
        "carol",
        "a.example",
        "https://a.example/users/carol/inbox",
        Some(SHARED_A),
    )
    .await;
    let state = app_state(&pool);
    let activity = json!({
        "id": ACTIVITY_ID,
        "type": "Create",
        "actor": alice.ap_id,
        "to": [bob.ap_id],
        "bcc": [carol.ap_id],
    });

    let count = publish_default(&state, &alice, &activity).await;

    assert_eq!(count, 2, "two personal inboxes");
    assert_eq!(
        delivered_inboxes(&pool).await,
        vec![
            "https://a.example/users/bob/inbox",
            "https://a.example/users/carol/inbox",
        ],
        "the shared inbox is not used"
    );
}

/// A user named in both `to` and `bcc` is an open recipient: they share the
/// inbox with the other `to` user.
#[tokio::test]
async fn a_user_in_both_to_and_bcc_counts_as_open() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = alice(&pool).await;
    let bob = mirror(
        &pool,
        "bob",
        "a.example",
        "https://a.example/users/bob/inbox",
        Some(SHARED_A),
    )
    .await;
    let carol = mirror(
        &pool,
        "carol",
        "a.example",
        "https://a.example/users/carol/inbox",
        Some(SHARED_A),
    )
    .await;
    let state = app_state(&pool);
    let activity = json!({
        "id": ACTIVITY_ID,
        "type": "Create",
        "actor": alice.ap_id,
        "to": [bob.ap_id, carol.ap_id],
        "bcc": [carol.ap_id],
    });

    let count = publish_default(&state, &alice, &activity).await;

    assert_eq!(count, 1, "both are open recipients on one shared inbox");
    assert_eq!(
        delivered_inboxes(&pool).await,
        vec![SHARED_A],
        "the shared inbox, once"
    );
}

/// A public activity with a `bcc` recipient: that recipient at their
/// personal inbox, while followers still collapse onto the shared inbox.
#[tokio::test]
async fn a_public_activity_still_sends_its_bcc_recipient_to_their_personal_inbox() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = alice(&pool).await;
    let carol = mirror(
        &pool,
        "carol",
        "a.example",
        "https://a.example/users/carol/inbox",
        Some(SHARED_A),
    )
    .await;
    let dave = mirror(
        &pool,
        "dave",
        "a.example",
        "https://a.example/users/dave/inbox",
        Some(SHARED_A),
    )
    .await;
    let erin = mirror(
        &pool,
        "erin",
        "b.example",
        "https://b.example/users/erin/inbox",
        Some(SHARED_B),
    )
    .await;
    followed(&pool, &carol, &alice).await;
    followed(&pool, &dave, &alice).await;
    let state = app_state(&pool);
    let mut activity = public_activity(&alice);
    activity["bcc"] = json!([erin.ap_id]);

    let count = publish_default(&state, &alice, &activity).await;

    assert_eq!(count, 2, "the followers' host, and the bcc recipient");
    assert_eq!(
        delivered_inboxes(&pool).await,
        vec![SHARED_A, "https://b.example/users/erin/inbox"],
        "followers collapse; the bcc recipient keeps their personal inbox"
    );
}

/// A `Follow` narrowed with `only_to` goes to the followee's personal
/// inbox, as before.
#[tokio::test]
async fn a_follow_via_only_to_goes_to_the_personal_inbox() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = alice(&pool).await;
    let bob = mirror(
        &pool,
        "bob",
        "a.example",
        "https://a.example/users/bob/inbox",
        Some(SHARED_A),
    )
    .await;
    let state = app_state(&pool);
    let activity = json!({
        "id": ACTIVITY_ID,
        "type": "Follow",
        "actor": alice.ap_id,
        "object": bob.ap_id,
        "to": [bob.ap_id],
    });
    let opts = PublishOpts {
        extra_inboxes: Vec::new(),
        only_to: Some(vec![bob.ap_id.clone()]),
    };

    let count = publish_ok(&state, &alice, &activity, opts).await;

    assert_eq!(count, 1, "the followee is the only target");
    assert_eq!(
        delivered_inboxes(&pool).await,
        vec!["https://a.example/users/bob/inbox"],
        "a lone recipient keeps their personal inbox"
    );
}

/// The addresses named only through `bto` or `bcc` are the hidden ones.
#[test]
fn hidden_addresses_exclude_anything_named_openly() {
    let activity = json!({
        "to": ["https://a.example/users/bob"],
        "cc": ["https://a.example/users/carol"],
        "bto": ["https://a.example/users/bob", "https://a.example/users/dave"],
        "bcc": [{"id": "https://a.example/users/carol"}, "https://a.example/users/erin"],
    });

    let hidden = hidden_addresses(&activity);

    assert_eq!(
        hidden,
        vec![
            "https://a.example/users/dave".to_owned(),
            "https://a.example/users/erin".to_owned(),
        ],
        "only dave and erin are named in `bto`/`bcc` alone"
    );
    assert!(
        hidden_addresses(&json!({"to": ["https://a.example/users/bob"]})).is_empty(),
        "an activity without `bto` or `bcc` hides nobody"
    );
}

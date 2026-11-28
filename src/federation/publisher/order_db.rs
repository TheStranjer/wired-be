//! Tests of the order a publish queues its deliveries in, read back from
//! the `jobs` table.

use sqlx::PgPool;

use super::test_support::*;
use super::*;
use crate::federation::delivery::KIND_DELIVER;

/// The queued deliveries' inboxes in the order the workers claim them:
/// `run_at`, then id.
async fn claim_order(pool: &PgPool) -> Vec<String> {
    let rows = sqlx::query_as::<_, (String,)>(
        "SELECT args->>'inbox' FROM jobs WHERE kind = $1 ORDER BY run_at, id",
    )
    .bind(KIND_DELIVER)
    .fetch_all(pool)
    .await
    .unwrap();
    rows.into_iter().map(|(inbox,)| inbox).collect()
}

/// A remote account `nickname` on `host` that publishes the host's shared
/// inbox.
async fn shared_mirror(pool: &PgPool, nickname: &str, host: &str) -> User {
    let personal = format!("https://{host}/users/{nickname}/inbox");
    let shared = format!("https://{host}/inbox");
    mirror(pool, nickname, host, &personal, Some(&shared)).await
}

/// Gives `target` one follower per name in `nicknames`, all on `host`.
async fn followers_on(pool: &PgPool, target: &User, host: &str, nicknames: &[&str]) {
    for nickname in nicknames {
        let follower = shared_mirror(pool, nickname, host).await;
        followed(pool, &follower, target).await;
    }
}

/// Three followers on A, one on B, two on C, and a mention of another user
/// on B: B (named) first, then A (3), then C (2).
#[tokio::test]
async fn a_mentioned_host_is_queued_before_bigger_follower_hosts() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = alice(&pool).await;
    followers_on(&pool, &alice, "a.example", &["a1", "a2", "a3"]).await;
    followers_on(&pool, &alice, "b.example", &["b1"]).await;
    followers_on(&pool, &alice, "c.example", &["c1", "c2"]).await;
    let mentioned = shared_mirror(&pool, "bob", "b.example").await;
    let state = app_state(&pool);
    let mut activity = public_activity(&alice);
    activity["cc"] = json!([followers_of(&alice), mentioned.ap_id]);

    let count = publish_default(&state, &alice, &activity).await;

    assert_eq!(count, 3, "one delivery per host");
    assert_eq!(
        claim_order(&pool).await,
        vec![
            "https://b.example/inbox",
            "https://a.example/inbox",
            "https://c.example/inbox"
        ],
        "the mentioned host first, then the hosts by follower count"
    );
}

/// Without a mention the hosts go by follower count alone, and equal counts
/// by URL.
#[tokio::test]
async fn follower_hosts_are_queued_biggest_first() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = alice(&pool).await;
    followers_on(&pool, &alice, "a.example", &["a1"]).await;
    followers_on(&pool, &alice, "b.example", &["b1", "b2"]).await;
    followers_on(&pool, &alice, "c.example", &["c1", "c2"]).await;
    let state = app_state(&pool);

    let count = publish_default(&state, &alice, &public_activity(&alice)).await;

    assert_eq!(count, 3, "one delivery per host");
    assert_eq!(
        claim_order(&pool).await,
        vec![
            "https://b.example/inbox",
            "https://c.example/inbox",
            "https://a.example/inbox"
        ],
        "b and c tie at two and go by URL, then a with one"
    );
}

/// A direct message to two users on one host and one on another weighs the
/// shared inbox by its two recipients.
#[tokio::test]
async fn a_direct_message_queues_the_shared_inbox_before_the_lone_recipient() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = alice(&pool).await;
    let first = shared_mirror(&pool, "first", "z.example").await;
    let second = shared_mirror(&pool, "second", "z.example").await;
    let lone = shared_mirror(&pool, "lone", "a.example").await;
    let state = app_state(&pool);
    let activity = json!({
        "id": ACTIVITY_ID,
        "type": "Create",
        "actor": alice.ap_id,
        "to": [lone.ap_id, first.ap_id, second.ap_id],
    });

    let count = publish_default(&state, &alice, &activity).await;

    assert_eq!(count, 2, "two hosts");
    assert_eq!(
        claim_order(&pool).await,
        vec![
            "https://z.example/inbox",
            "https://a.example/users/lone/inbox"
        ],
        "the shared inbox two recipients use outweighs the lone personal inbox"
    );
}

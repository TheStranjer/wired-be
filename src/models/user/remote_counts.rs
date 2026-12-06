//! The counts a remote account's own server reports: [`RemoteCounts`] and
//! the [`set_remote_counts`] write that stores them.
//!
//! They live apart from `followers_count`, `following_count` and
//! `statuses_count`, which keep meaning "what this instance has seen". The
//! write also records which of the follow collections the account hides
//! ([`Hidden`]), in the same `hide_*` columns a local account sets.

use sqlx::PgPool;
use uuid::Uuid;

use crate::error::AppResult;

/// The `UPDATE` behind [`set_remote_counts`]: the three counts, the four
/// `hide_*` flags and the read time, in one statement.
const SET_REMOTE_COUNTS_SQL: &str = "UPDATE users
   SET remote_followers_count = $2,
       remote_following_count = $3,
       remote_statuses_count = $4,
       hide_followers = $5,
       hide_followers_count = $6,
       hide_follows = $7,
       hide_follows_count = $8,
       remote_counts_fetched_at = now()
 WHERE id = $1";

/// What a remote account hides of one follow collection.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Hidden {
    /// The list of accounts is refused to anyone but the owner.
    pub list: bool,
    /// The number of accounts is not stated.
    pub count: bool,
}

/// What an account's own server reports for its three collections; `None`
/// is a count that is unknown or hidden, not zero.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RemoteCounts {
    /// `totalItems` of the `followers` collection.
    pub followers: Option<i32>,
    /// `totalItems` of the `following` collection.
    pub following: Option<i32>,
    /// `totalItems` of the `outbox` collection.
    pub statuses: Option<i32>,
    /// What the account hides of its `followers` collection.
    pub followers_hidden: Hidden,
    /// What the account hides of its `following` collection.
    pub following_hidden: Hidden,
}

/// Stores `counts` as account `id`'s remote counts and stamps
/// `remote_counts_fetched_at` with the current time, in one statement.
///
/// A `None` count is stored as NULL, which overwrites an earlier value: the
/// origin no longer says. The four `hide_*` flags are overwritten too, so a
/// flag set earlier is cleared once the collection is visible again. The
/// account's own counters are left alone.
///
/// # Errors
///
/// Any database failure (connection, encoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn set_remote_counts(pool: &PgPool, id: Uuid, counts: RemoteCounts) -> AppResult<()> {
    let _written = sqlx::query(SET_REMOTE_COUNTS_SQL)
        .bind(id)
        .bind(counts.followers)
        .bind(counts.following)
        .bind(counts.statuses)
        .bind(counts.followers_hidden.list)
        .bind(counts.followers_hidden.count)
        .bind(counts.following_hidden.list)
        .bind(counts.following_hidden.count)
        .execute(pool)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::user::{Flag, NewUser, get_by_id, insert};

    #[tokio::test]
    async fn the_counts_and_their_stamp_are_written_without_touching_the_counters() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let remote = insert(
            &pool,
            &NewUser {
                nickname: "alice@peer.example".to_owned(),
                ap_id: "https://peer.example/users/alice".to_owned(),
                local: Flag::new(false),
                domain: Some("peer.example".to_owned()),
                followers_count: 2,
                ..NewUser::default()
            },
        )
        .await
        .unwrap();
        assert!(
            remote.remote_counts_fetched_at.is_none() && remote.remote_followers_count.is_none(),
            "a fresh row has read nothing"
        );

        let counts = RemoteCounts {
            followers: Some(357),
            following: None,
            statuses: Some(30993),
            followers_hidden: Hidden::default(),
            following_hidden: Hidden {
                list: true,
                count: true,
            },
        };
        set_remote_counts(&pool, remote.id, counts).await.unwrap();

        let stored = get_by_id(&pool, remote.id).await.unwrap().unwrap();
        assert_eq!(stored.remote_followers_count, Some(357), "followers");
        assert_eq!(stored.remote_following_count, None, "a None stays NULL");
        assert_eq!(stored.remote_statuses_count, Some(30993), "statuses");
        assert_eq!(
            (
                stored.hide_followers.get(),
                stored.hide_followers_count.get(),
                stored.hide_follows.get(),
                stored.hide_follows_count.get()
            ),
            (false, false, true, true),
            "the hide flags are written with the counts"
        );
        assert!(
            stored.remote_counts_fetched_at.is_some(),
            "the read is stamped"
        );
        assert_eq!(stored.followers_count, 2, "what this instance saw is kept");

        set_remote_counts(&pool, remote.id, RemoteCounts::default())
            .await
            .unwrap();
        let cleared = get_by_id(&pool, remote.id).await.unwrap().unwrap();
        assert_eq!(
            cleared.remote_followers_count, None,
            "a later None overwrites the earlier count"
        );
        assert!(
            !cleared.hide_follows.get() && !cleared.hide_follows_count.get(),
            "a later visible collection clears the flags"
        );
    }
}

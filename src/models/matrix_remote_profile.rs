//! The `matrix_remote_profiles` table: cached profiles of users of other servers.
//!
//! [`get`] reads the cached profile of a remote user, [`upsert`] stores one
//! (with the time it was fetched, so callers can age it out), and
//! [`latest_member_profile`] reads the profile out of the most recent member
//! event held for a user, the fallback when the user's server cannot be asked.

use chrono::{DateTime, Utc};
use sqlx::{Executor, Postgres};

use crate::error::AppResult;

/// [`get`]: the cached profile of one user.
const GET_SQL: &str =
    "SELECT displayname, avatar_url, fetched_at FROM matrix_remote_profiles WHERE user_id = $1";

/// [`upsert`]: stores the profile, replacing any earlier one.
const UPSERT_SQL: &str =
    "INSERT INTO matrix_remote_profiles (user_id, displayname, avatar_url, fetched_at)
     VALUES ($1, $2, $3, $4)
ON CONFLICT (user_id) DO UPDATE
   SET displayname = EXCLUDED.displayname,
       avatar_url = EXCLUDED.avatar_url,
       fetched_at = EXCLUDED.fetched_at";

/// [`latest_member_profile`]: the newest member event of the user that names a profile.
const MEMBER_SQL: &str =
    "SELECT display_name AS displayname, avatar_url, NULL::timestamptz AS fetched_at
 FROM matrix_memberships
WHERE user_id = $1 AND (display_name IS NOT NULL OR avatar_url IS NOT NULL)
ORDER BY stream_ordering DESC
LIMIT 1";

/// A remote user's profile.
#[derive(Clone, Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct RemoteProfile {
    /// The display name, if the user has one.
    pub displayname: Option<String>,
    /// The `mxc://` avatar, if the user has one.
    pub avatar_url: Option<String>,
    /// When the profile was fetched; `None` for one read from a member event.
    pub fetched_at: Option<DateTime<Utc>>,
}

/// The cached profile of `user_id`, or `None` when none was stored.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn get<'e, E>(executor: E, user_id: &str) -> AppResult<Option<RemoteProfile>>
where
    E: Executor<'e, Database = Postgres>,
{
    let row = sqlx::query_as::<_, RemoteProfile>(GET_SQL)
        .bind(user_id)
        .fetch_optional(executor)
        .await?;
    Ok(row)
}

/// Stores `profile` as the cached profile of `user_id`, fetched at `fetched_at`.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn upsert<'e, E>(
    executor: E,
    user_id: &str,
    profile: &RemoteProfile,
    fetched_at: DateTime<Utc>,
) -> AppResult<()>
where
    E: Executor<'e, Database = Postgres>,
{
    sqlx::query(UPSERT_SQL)
        .bind(user_id)
        .bind(profile.displayname.as_deref())
        .bind(profile.avatar_url.as_deref())
        .bind(fetched_at)
        .execute(executor)
        .await
        .map(drop)?;
    Ok(())
}

/// The profile in the most recent member event held for `user_id`.
///
/// Only events that carry a display name or an avatar count, so a bare
/// `leave` does not hide an earlier `join`. `None` when there is none.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn latest_member_profile<'e, E>(
    executor: E,
    user_id: &str,
) -> AppResult<Option<RemoteProfile>>
where
    E: Executor<'e, Database = Postgres>,
{
    let row = sqlx::query_as::<_, RemoteProfile>(MEMBER_SQL)
        .bind(user_id)
        .fetch_optional(executor)
        .await?;
    Ok(row)
}

#[cfg(test)]
mod tests {
    use chrono::{Duration, SubsecRound as _};

    use super::*;

    /// A profile with both fields.
    fn profile(name: &str, avatar: &str) -> RemoteProfile {
        RemoteProfile {
            displayname: Some(name.to_owned()),
            avatar_url: Some(avatar.to_owned()),
            fetched_at: None,
        }
    }

    /// Inserts a membership row of `user_id` in `room_id`.
    async fn member(
        pool: &sqlx::PgPool,
        room_id: &str,
        user_id: &str,
        ordering: i64,
        names: (Option<&str>, Option<&str>),
    ) {
        let done = sqlx::query(
            "INSERT INTO matrix_memberships
                 (room_id, user_id, membership, event_id, stream_ordering, sender,
                  display_name, avatar_url)
             VALUES ($1, $2, 'join', $3, $4, $2, $5, $6)",
        )
        .bind(room_id)
        .bind(user_id)
        .bind(format!("$event{ordering}:remote.example"))
        .bind(ordering)
        .bind(names.0)
        .bind(names.1)
        .execute(pool)
        .await
        .expect("the membership is inserted");
        assert_eq!(done.rows_affected(), 1, "one row");
    }

    /// A stored profile reads back, and storing again replaces it.
    #[tokio::test]
    async fn upsert_stores_and_replaces() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool();
        let first = Utc::now().trunc_subsecs(6) - Duration::hours(1);
        let second = Utc::now().trunc_subsecs(6);
        assert_eq!(get(pool, "@a:r.example").await.expect("read"), None);

        upsert(
            pool,
            "@a:r.example",
            &profile("A", "mxc://r.example/1"),
            first,
        )
        .await
        .expect("store");
        let stored = get(pool, "@a:r.example").await.expect("read").expect("row");
        assert_eq!(stored.displayname.as_deref(), Some("A"), "the name");
        assert_eq!(stored.fetched_at, Some(first), "the time");

        let cleared = RemoteProfile {
            displayname: Some("B".to_owned()),
            avatar_url: None,
            fetched_at: None,
        };
        upsert(pool, "@a:r.example", &cleared, second)
            .await
            .expect("replace");
        let replaced = get(pool, "@a:r.example").await.expect("read").expect("row");
        assert_eq!(replaced.displayname.as_deref(), Some("B"), "the new name");
        assert_eq!(replaced.avatar_url, None, "the avatar cleared");
        assert_eq!(replaced.fetched_at, Some(second), "the new time");
    }

    /// The newest member event with a profile wins, and a bare one is skipped.
    #[tokio::test]
    async fn latest_member_profile_takes_the_newest_with_a_profile() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool();
        let user = "@a:r.example";
        assert_eq!(
            latest_member_profile(pool, user).await.expect("read"),
            None,
            "no events"
        );
        member(pool, "!one:r.example", user, 1, (Some("Old"), None)).await;
        member(
            pool,
            "!two:r.example",
            user,
            2,
            (Some("New"), Some("mxc://r.example/a")),
        )
        .await;
        member(pool, "!three:r.example", user, 3, (None, None)).await;
        member(
            pool,
            "!four:r.example",
            "@other:r.example",
            4,
            (Some("Other"), None),
        )
        .await;

        let found = latest_member_profile(pool, user)
            .await
            .expect("read")
            .expect("a profile");
        assert_eq!(found.displayname.as_deref(), Some("New"), "the newest");
        assert_eq!(found.avatar_url.as_deref(), Some("mxc://r.example/a"));
        assert_eq!(found.fetched_at, None, "not a fetched profile");
    }
}

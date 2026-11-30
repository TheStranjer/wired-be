//! The `matrix_lazy_members_sent` table: which members a device already got in `/sync`.
//!
//! With lazy loading of members, `/sync` sends the member events of a room's
//! timeline senders. A device that has one does not need it again, so `/sync`
//! records what it sent with [`record`], asks [`sent_among`] which of some
//! members the device has, and starts over with [`clear_device`] (initial and
//! `full_state` syncs) or [`clear_room`] (a room sent whole). The table is
//! UNLOGGED: a crash only makes members be sent again.

use std::collections::HashSet;

use sqlx::PgExecutor;

use crate::error::AppResult;

/// [`record`]: stores the members in `$4`; those already stored stay.
const RECORD_SQL: &str =
    "INSERT INTO matrix_lazy_members_sent (user_id, device_id, room_id, member_id)
     SELECT $1, $2, $3, member FROM unnest($4::text[]) AS member
ON CONFLICT DO NOTHING";

/// [`sent_among`]: which of the members in `$4` the device has.
const SENT_AMONG_SQL: &str = "SELECT member_id FROM matrix_lazy_members_sent
  WHERE user_id = $1 AND device_id = $2 AND room_id = $3 AND member_id = ANY($4)";

/// [`clear_room`]: forgets what the device has of one room.
const CLEAR_ROOM_SQL: &str = "DELETE FROM matrix_lazy_members_sent
  WHERE user_id = $1 AND device_id = $2 AND room_id = $3";

/// [`clear_device`]: forgets what the device has of every room.
const CLEAR_DEVICE_SQL: &str = "DELETE FROM matrix_lazy_members_sent
  WHERE user_id = $1 AND device_id = $2";

/// One device's copy of one room.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SentKey<'a> {
    /// The full Matrix user ID.
    pub user: &'a str,
    /// The device.
    pub device: &'a str,
    /// The room.
    pub room: &'a str,
}

/// Records that the device was sent the member events of `members`.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn record<'e, E: PgExecutor<'e>>(
    executor: E,
    key: &SentKey<'_>,
    members: &[String],
) -> AppResult<()> {
    sqlx::query(RECORD_SQL)
        .bind(key.user)
        .bind(key.device)
        .bind(key.room)
        .bind(members)
        .execute(executor)
        .await
        .map(drop)?;
    Ok(())
}

/// The members of `members` the device was already sent.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn sent_among<'e, E: PgExecutor<'e>>(
    executor: E,
    key: &SentKey<'_>,
    members: &[String],
) -> AppResult<HashSet<String>> {
    let found = sqlx::query_scalar::<_, String>(SENT_AMONG_SQL)
        .bind(key.user)
        .bind(key.device)
        .bind(key.room)
        .bind(members)
        .fetch_all(executor)
        .await?;
    Ok(found.into_iter().collect())
}

/// Forgets what the device was sent of one room, and returns how many rows went.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn clear_room<'e, E: PgExecutor<'e>>(executor: E, key: &SentKey<'_>) -> AppResult<u64> {
    let removed = sqlx::query(CLEAR_ROOM_SQL)
        .bind(key.user)
        .bind(key.device)
        .bind(key.room)
        .execute(executor)
        .await?
        .rows_affected();
    Ok(removed)
}

/// Forgets what the device was sent of every room, and returns how many rows went.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn clear_device<'e, E: PgExecutor<'e>>(
    executor: E,
    user_id: &str,
    device_id: &str,
) -> AppResult<u64> {
    let removed = sqlx::query(CLEAR_DEVICE_SQL)
        .bind(user_id)
        .bind(device_id)
        .execute(executor)
        .await?
        .rows_affected();
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The user every test is about.
    const USER: &str = "@a:example.test";

    /// The key of `room_id` for `device_id`.
    const fn key<'a>(device_id: &'a str, room_id: &'a str) -> SentKey<'a> {
        SentKey {
            user: USER,
            device: device_id,
            room: room_id,
        }
    }

    /// Owned names from literals.
    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|name| (*name).to_owned()).collect()
    }

    #[tokio::test]
    async fn records_and_finds_members_per_device_and_room() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool();
        record(pool, &key("D1", "!r:x"), &names(&["@b:x", "@c:x"]))
            .await
            .expect("records");
        record(pool, &key("D1", "!r:x"), &names(&["@b:x"]))
            .await
            .expect("recording again is fine");

        let asked = names(&["@b:x", "@d:x"]);
        let here = sent_among(pool, &key("D1", "!r:x"), &asked)
            .await
            .expect("reads");
        assert_eq!(here, HashSet::from(["@b:x".to_owned()]), "only b is known");
        let other_device = sent_among(pool, &key("D2", "!r:x"), &asked)
            .await
            .expect("reads");
        assert!(other_device.is_empty(), "another device has nothing");
        let other_room = sent_among(pool, &key("D1", "!s:x"), &asked)
            .await
            .expect("reads");
        assert!(other_room.is_empty(), "another room has nothing");
    }

    #[tokio::test]
    async fn clears_a_room_or_a_device() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool();
        let asked = names(&["@b:x"]);
        for room in ["!r:x", "!s:x"] {
            record(pool, &key("D1", room), &asked)
                .await
                .expect("records");
        }

        let from_room = clear_room(pool, &key("D1", "!r:x")).await.expect("clears");
        assert_eq!(from_room, 1, "one row went");
        let kept = sent_among(pool, &key("D1", "!s:x"), &asked)
            .await
            .expect("reads");
        assert_eq!(kept.len(), 1, "the other room is kept");

        let from_device = clear_device(pool, USER, "D1").await.expect("clears");
        assert_eq!(from_device, 1, "the rest went");
        let none = sent_among(pool, &key("D1", "!s:x"), &asked)
            .await
            .expect("reads");
        assert!(none.is_empty(), "nothing is left");
    }
}

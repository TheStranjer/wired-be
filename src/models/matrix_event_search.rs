//! The `matrix_event_search` table: full-text search of messages, room names and topics.
//!
//! Triggers on `matrix_events` keep the table: an event of type
//! `m.room.message`, `m.room.name` or `m.room.topic` that clients may see has
//! one row per text (`content.body`, `content.name`, `content.topic`), and an
//! event that is redacted, rejected, soft-failed or an outlier has none.
//! Encrypted events are never indexed. Shape follows Synapse's `event_search`.
//!
//! [`hits`] reads the matching events of some rooms, best first or newest
//! first, a page at a time after a [`Cursor`]; [`count`] counts all of them.
//! Which rooms a user may search is [`searchable_rooms`]; what the user may
//! see of them is up to the caller.

use sqlx::{FromRow, PgExecutor};

use super::matrix_event::MatrixEvent;
use crate::error::AppResult;

/// [`searchable_rooms`]: rooms the user is in, or left after joining and did not forget.
const SEARCHABLE_ROOMS_SQL: &str = "SELECT member.room_id FROM matrix_memberships member
     WHERE member.user_id = $1
       AND NOT member.forgotten
       AND (member.membership = 'join'
            OR (member.membership IN ('leave', 'ban')
                AND EXISTS (
                    SELECT 1 FROM matrix_events joined
                     WHERE joined.room_id = member.room_id
                       AND joined.\"type\" = 'm.room.member'
                       AND joined.state_key = member.user_id
                       AND joined.json -> 'content' ->> 'membership' = 'join'
                       AND NOT joined.outlier
                       AND joined.rejected_reason IS NULL)))
  ORDER BY member.room_id";

/// [`hits`]: the matching events after a cursor, best first.
///
/// `$1` rooms, `$2` keys, `$3` the tsquery, `$4`/`$5` the cursor's rank and
/// stream ordering (NULL for none), `$6` whether to rank (else every rank is
/// 0 and the order is the stream ordering), `$7` the page size.
const HITS_SQL: &str = "SELECT * FROM (
    SELECT event.*,
           CASE WHEN $6 THEN ts_rank(hit.vector, wanted.query)::float8
                ELSE 0::float8 END AS rank
      FROM matrix_event_search hit
      JOIN matrix_events event ON event.event_id = hit.event_id
     CROSS JOIN (SELECT to_tsquery('english', $3) AS query) wanted
     WHERE hit.room_id = ANY($1)
       AND hit.key = ANY($2)
       AND hit.vector @@ wanted.query
       AND NOT event.outlier AND NOT event.soft_failed
       AND event.rejected_reason IS NULL AND event.redacted_by IS NULL
) ranked
WHERE $4::float8 IS NULL OR (rank, stream_ordering) < ($4, $5)
ORDER BY rank DESC, stream_ordering DESC
LIMIT $7";

/// [`count`]: how many events match.
const COUNT_SQL: &str = "SELECT count(*) FROM matrix_event_search hit
      JOIN matrix_events event ON event.event_id = hit.event_id
     WHERE hit.room_id = ANY($1)
       AND hit.key = ANY($2)
       AND hit.vector @@ to_tsquery('english', $3)
       AND NOT event.outlier AND NOT event.soft_failed
       AND event.rejected_reason IS NULL AND event.redacted_by IS NULL";

/// What to look for and where.
#[derive(Clone, Copy, Debug)]
pub struct Search<'a> {
    /// The rooms to search.
    pub rooms: &'a [String],
    /// The keys to search: `content.body`, `content.name` and `content.topic`.
    pub keys: &'a [String],
    /// A `tsquery` in `to_tsquery` syntax, for the `english` configuration.
    pub query: &'a str,
}

/// The order of hits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ranking {
    /// The best match first, the newest of equal ones first.
    Rank,
    /// The newest event first.
    Recent,
}

/// The place after the last hit of a page, to read the next page from.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Cursor {
    /// The hit's rank; 0 for [`Ranking::Recent`].
    pub rank: f64,
    /// The hit's `stream_ordering`.
    pub stream: i64,
}

/// Which page of the hits to read.
#[derive(Clone, Copy, Debug)]
pub struct Page {
    /// The order of the hits.
    pub ranking: Ranking,
    /// Where the page starts; the start of the hits when `None`.
    pub after: Option<Cursor>,
    /// The most hits to return.
    pub limit: i64,
}

/// A matching event and how well it matches.
#[derive(Clone, Debug, PartialEq)]
pub struct Hit {
    /// The stored event.
    pub event: MatrixEvent,
    /// `ts_rank` of the match; 0 when ordered by recency.
    pub rank: f64,
}

/// A row of [`HITS_SQL`].
#[derive(Debug, FromRow)]
struct HitRow {
    /// The event's columns.
    #[sqlx(flatten)]
    event: MatrixEvent,
    /// The rank.
    rank: f64,
}

impl Hit {
    /// The cursor that reads the hits after this one.
    #[must_use]
    pub const fn cursor(&self) -> Cursor {
        Cursor {
            rank: self.rank,
            stream: self.event.stream_ordering,
        }
    }
}

/// The IDs of the rooms `user_id` may search, sorted.
///
/// A room the user is joined to, or left or was banned from after joining and
/// has not forgotten. What of the room's history the user may read is a
/// separate question, answered per event by history visibility.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn searchable_rooms<'e, E: PgExecutor<'e>>(
    executor: E,
    user_id: &str,
) -> AppResult<Vec<String>> {
    let rooms = sqlx::query_scalar::<_, String>(SEARCHABLE_ROOMS_SQL)
        .bind(user_id)
        .fetch_all(executor)
        .await?;
    Ok(rooms)
}

/// The events matching `search` on `page`.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn hits<'e, E: PgExecutor<'e>>(
    executor: E,
    search: &Search<'_>,
    page: &Page,
) -> AppResult<Vec<Hit>> {
    let rows = sqlx::query_as::<_, HitRow>(HITS_SQL)
        .bind(search.rooms)
        .bind(search.keys)
        .bind(search.query)
        .bind(page.after.map(|cursor| cursor.rank))
        .bind(page.after.map(|cursor| cursor.stream))
        .bind(page.ranking == Ranking::Rank)
        .bind(page.limit)
        .fetch_all(executor)
        .await?;
    Ok(rows
        .into_iter()
        .map(|row| Hit {
            event: row.event,
            rank: row.rank,
        })
        .collect())
}

/// How many events match `search`.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn count<'e, E: PgExecutor<'e>>(executor: E, search: &Search<'_>) -> AppResult<i64> {
    let total = sqlx::query_scalar::<_, i64>(COUNT_SQL)
        .bind(search.rooms)
        .bind(search.keys)
        .bind(search.query)
        .fetch_one(executor)
        .await?;
    Ok(total)
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use sqlx::PgPool;

    use super::*;
    use crate::models::{
        matrix_event::{self, NewMatrixEvent},
        matrix_redaction,
    };

    /// The room the tests search.
    const ROOM: &str = "!search:example.test";

    /// The keys of a search over everything.
    fn all_keys() -> Vec<String> {
        ["content.body", "content.name", "content.topic"]
            .map(str::to_owned)
            .to_vec()
    }

    /// Stores an event `id` of type `kind` with `content` in [`ROOM`].
    async fn put(pool: &PgPool, id: &str, kind: &str, content: &serde_json::Value) {
        let pdu = json!({"type": kind, "content": content});
        let new = NewMatrixEvent {
            event_id: id,
            room_id: ROOM,
            kind,
            state_key: None,
            sender: "@a:example.test",
            origin_server_ts: 1,
            depth: 1,
            topological_ordering: 1,
            json: &pdu,
            outlier: false,
            rejected_reason: None,
            soft_failed: false,
            prev_events: &[],
            auth_events: &[],
        };
        let mut conn = pool.acquire().await.expect("a connection");
        let _row = matrix_event::insert(&mut conn, &new)
            .await
            .expect("the event inserts")
            .expect("the event is new");
    }

    /// The IDs of the hits of `query` over every key of [`ROOM`], newest first.
    async fn found(pool: &PgPool, query: &str) -> Vec<String> {
        let rooms = [ROOM.to_owned()];
        let keys = all_keys();
        let search = Search {
            rooms: &rooms,
            keys: &keys,
            query,
        };
        let page = Page {
            ranking: Ranking::Recent,
            after: None,
            limit: 50,
        };
        hits(pool, &search, &page)
            .await
            .expect("the search runs")
            .into_iter()
            .map(|hit| hit.event.event_id)
            .collect()
    }

    #[tokio::test]
    async fn messages_names_and_topics_are_indexed() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        put(db.pool(), "$m", "m.room.message", &json!({"body": "alpha"})).await;
        put(
            db.pool(),
            "$n",
            "m.room.name",
            &json!({"name": "alpha room"}),
        )
        .await;
        put(
            db.pool(),
            "$t",
            "m.room.topic",
            &json!({"topic": "about alpha"}),
        )
        .await;

        assert_eq!(found(db.pool(), "alpha:*").await, ["$t", "$n", "$m"]);
    }

    #[tokio::test]
    async fn other_types_and_non_text_are_not_indexed() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        put(
            db.pool(),
            "$e",
            "m.room.encrypted",
            &json!({"body": "alpha"}),
        )
        .await;
        put(db.pool(), "$r", "m.reaction", &json!({"body": "alpha"})).await;
        put(db.pool(), "$num", "m.room.message", &json!({"body": 5})).await;
        put(db.pool(), "$empty", "m.room.message", &json!({"body": ""})).await;
        put(db.pool(), "$none", "m.room.message", &json!({})).await;

        let rows = sqlx::query_scalar::<_, i64>("SELECT count(*) FROM matrix_event_search")
            .fetch_one(db.pool())
            .await
            .expect("the count runs");
        assert_eq!(rows, 0, "nothing of them is indexed");
    }

    #[tokio::test]
    async fn a_redaction_removes_the_event_from_the_index() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        put(
            db.pool(),
            "$keep",
            "m.room.message",
            &json!({"body": "alpha"}),
        )
        .await;
        put(
            db.pool(),
            "$gone",
            "m.room.message",
            &json!({"body": "alpha"}),
        )
        .await;

        let marked = matrix_redaction::set_redacted_by(db.pool(), "$gone", "$redaction")
            .await
            .expect("the redaction applies");

        assert!(marked, "the event was marked");
        assert_eq!(found(db.pool(), "alpha:*").await, ["$keep"]);
    }

    #[tokio::test]
    async fn promoting_an_outlier_indexes_it() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pdu = json!({"type": "m.room.message", "content": {"body": "alpha"}});
        let new = NewMatrixEvent {
            event_id: "$outlier",
            room_id: ROOM,
            kind: "m.room.message",
            state_key: None,
            sender: "@a:example.test",
            origin_server_ts: 1,
            depth: 1,
            topological_ordering: 1,
            json: &pdu,
            outlier: true,
            rejected_reason: None,
            soft_failed: false,
            prev_events: &[],
            auth_events: &[],
        };
        let mut conn = db.pool().acquire().await.expect("a connection");
        let _row = matrix_event::insert(&mut conn, &new)
            .await
            .expect("the outlier inserts");
        assert!(
            found(db.pool(), "alpha:*").await.is_empty(),
            "an outlier is not found"
        );

        let promotion = matrix_event::Promotion {
            event_id: "$outlier",
            rejected_reason: None,
            soft_failed: false,
            topological_ordering: 1,
            backfilled: false,
        };
        let promoted = matrix_event::promote_outlier(&mut conn, &promotion)
            .await
            .expect("the promotion runs");

        assert!(promoted.is_some(), "the outlier was promoted");
        assert_eq!(found(db.pool(), "alpha:*").await, ["$outlier"]);
    }

    #[tokio::test]
    async fn pages_follow_the_cursor() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        for number in 1..=5 {
            let body = json!({"body": format!("alpha {number}")});
            put(db.pool(), &format!("$m{number}"), "m.room.message", &body).await;
        }
        let rooms = [ROOM.to_owned()];
        let keys = all_keys();
        let search = Search {
            rooms: &rooms,
            keys: &keys,
            query: "alpha:*",
        };
        let first_page = Page {
            ranking: Ranking::Rank,
            after: None,
            limit: 2,
        };
        let first = hits(db.pool(), &search, &first_page)
            .await
            .expect("the first page");
        let cursor = first.last().expect("a hit").cursor();
        let second_page = Page {
            after: Some(cursor),
            ..first_page
        };
        let second = hits(db.pool(), &search, &second_page)
            .await
            .expect("the second page");

        let ids = |list: &[Hit]| -> Vec<String> {
            list.iter().map(|hit| hit.event.event_id.clone()).collect()
        };
        assert_eq!(ids(&first), ["$m5", "$m4"], "equal ranks: newest first");
        assert_eq!(ids(&second), ["$m3", "$m2"], "the next two");
        assert_eq!(count(db.pool(), &search).await.expect("a count"), 5);
    }

    #[tokio::test]
    async fn searchable_rooms_are_those_joined_or_left_after_joining() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        for (room, membership) in [
            ("!joined:x", "join"),
            ("!left:x", "leave"),
            ("!invited:x", "invite"),
            ("!never:x", "leave"),
        ] {
            sqlx::query(
                "INSERT INTO matrix_memberships
                    (room_id, user_id, membership, event_id, stream_ordering, sender)
                 VALUES ($1, '@u:x', $2, '$e', 1, '@u:x')",
            )
            .bind(room)
            .bind(membership)
            .execute(db.pool())
            .await
            .map(drop)
            .expect("the membership inserts");
        }
        let join = json!({"type": "m.room.member", "content": {"membership": "join"}});
        let new = NewMatrixEvent {
            event_id: "$join",
            room_id: "!left:x",
            kind: "m.room.member",
            state_key: Some("@u:x"),
            sender: "@u:x",
            origin_server_ts: 1,
            depth: 1,
            topological_ordering: 1,
            json: &join,
            outlier: false,
            rejected_reason: None,
            soft_failed: false,
            prev_events: &[],
            auth_events: &[],
        };
        let mut conn = db.pool().acquire().await.expect("a connection");
        let _row = matrix_event::insert(&mut conn, &new)
            .await
            .expect("the join inserts");

        let rooms = searchable_rooms(db.pool(), "@u:x").await.expect("rooms");

        assert_eq!(rooms, ["!joined:x", "!left:x"]);
    }
}

//! Stream tokens for `/sync` and `/messages`.
//!
//! They are the `since` and `next_batch` of `/sync` and the paging tokens of
//! `/messages`.
//!
//! A [`StreamToken`] records, for each stream of changes, the position a
//! client has seen. It is written as `s<rooms>_<account_data>_<receipts>_
//! <typing>_<presence>_<to_device>_<device_lists>_<push_rules>_<invites>`,
//! URL-safe and opaque to clients; a token with fewer positions reads the
//! missing trailing ones as 0. A [`TopologicalToken`] is the `/messages`
//! position `t<topological_ordering>-<stream_ordering>`. [`StreamPositions`]
//! reads the current maximum of every stream from the database.
//!
//! As in Synapse, both name a place *between* events. A topological token sits
//! just after the event at its `(topological, stream)` position; a stream
//! token passed to `/messages` bounds `stream_ordering` alone. An incremental
//! `/sync` timeline's `prev_batch` is the stream token just before its first
//! event; that of a room seen for the first time, whose timeline is in
//! topological order, is the topological token just before its first event.

use std::{fmt, str::FromStr};

use sqlx::{PgConnection, PgPool};

use crate::{
    matrix::error::MatrixError,
    models::{
        matrix_event::{MatrixEvent, TimelinePosition},
        matrix_typing,
    },
};

/// How many streams a [`StreamToken`] carries.
const STREAM_COUNT: usize = 9;

/// The position a client has seen in each stream of changes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct StreamToken {
    /// Room events: `matrix_events.stream_ordering`.
    pub rooms: u64,
    /// Global and per-room account data.
    pub account_data: u64,
    /// Read receipts.
    pub receipts: u64,
    /// Typing notifications.
    pub typing: u64,
    /// Presence.
    pub presence: u64,
    /// To-device messages.
    pub to_device: u64,
    /// Device-list changes.
    pub device_lists: u64,
    /// Push rule changes.
    pub push_rules: u64,
    /// Room invites.
    pub invites: u64,
}

impl StreamToken {
    /// The positions in token order.
    const fn positions(&self) -> [u64; STREAM_COUNT] {
        [
            self.rooms,
            self.account_data,
            self.receipts,
            self.typing,
            self.presence,
            self.to_device,
            self.device_lists,
            self.push_rules,
            self.invites,
        ]
    }

    /// A token from positions given in token order.
    const fn from_positions(positions: [u64; STREAM_COUNT]) -> Self {
        let [
            rooms,
            account_data,
            receipts,
            typing,
            presence,
            to_device,
            device_lists,
            push_rules,
            invites,
        ] = positions;
        Self {
            rooms,
            account_data,
            receipts,
            typing,
            presence,
            to_device,
            device_lists,
            push_rules,
            invites,
        }
    }

    /// The token whose every position is the larger of the two tokens'.
    #[must_use]
    pub fn max(self, other: Self) -> Self {
        let mut merged = self.positions();
        for (mine, theirs) in merged.iter_mut().zip(other.positions()) {
            *mine = (*mine).max(theirs);
        }
        Self::from_positions(merged)
    }

    /// The `prev_batch` of a `/sync` timeline that begins with `first`.
    ///
    /// As Synapse, it is this token (the response's `next_batch`) with the
    /// rooms position just before `first`, so `/messages` paging back from it
    /// gets the events persisted before `first`, in topological order. A
    /// backfilled `first` (a stream ordering of 0 or below, which a stream
    /// token cannot hold) gets the topological token just below it instead,
    /// `(topological, stream - 1)`.
    #[must_use]
    pub fn prev_batch(self, first: &MatrixEvent) -> String {
        if first.stream_ordering > 0 {
            Self {
                rooms: u64::try_from(first.stream_ordering.saturating_sub(1)).unwrap_or(0),
                ..self
            }
            .to_string()
        } else {
            TopologicalToken::before(first).to_string()
        }
    }
}

impl fmt::Display for StreamToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("s")?;
        for (index, position) in self.positions().iter().enumerate() {
            if index > 0 {
                f.write_str("_")?;
            }
            write!(f, "{position}")?;
        }
        Ok(())
    }
}

impl FromStr for StreamToken {
    type Err = MatrixError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let invalid = || invalid_token("stream", text);
        let body = text.strip_prefix('s').ok_or_else(invalid)?;
        if body.split('_').count() > STREAM_COUNT {
            return Err(invalid());
        }
        let mut positions = [0; STREAM_COUNT];
        for (slot, part) in positions.iter_mut().zip(body.split('_')) {
            *slot = parse_position(part).ok_or_else(invalid)?;
        }
        Ok(Self::from_positions(positions))
    }
}

/// A `/messages` position: `t<topological_ordering>-<stream_ordering>`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct TopologicalToken {
    /// The event's depth in the room's event graph.
    pub topological: u64,
    /// The event's `matrix_events.stream_ordering`, which breaks depth ties.
    ///
    /// A backfilled event's is negative and is held as its two's complement.
    pub stream: u64,
}

impl TopologicalToken {
    /// The token just before `event`: `(topological, stream - 1)`.
    ///
    /// It is the `prev_batch` of a topologically ordered `/sync` timeline
    /// that begins with `event`: `/messages` paging back from it starts with
    /// the event before `event` in topological order, and never with `event`.
    #[must_use]
    pub fn before(event: &MatrixEvent) -> Self {
        Self::from(TimelinePosition {
            topological_ordering: event.topological_ordering,
            stream_ordering: event.stream_ordering.saturating_sub(1),
        })
    }
}

impl From<TimelinePosition> for TopologicalToken {
    /// The token naming `position` exactly, a negative stream ordering included.
    fn from(position: TimelinePosition) -> Self {
        Self {
            topological: u64::try_from(position.topological_ordering).unwrap_or(0),
            stream: u64::from_ne_bytes(position.stream_ordering.to_ne_bytes()),
        }
    }
}

impl From<TopologicalToken> for TimelinePosition {
    /// The position `token` names.
    fn from(token: TopologicalToken) -> Self {
        Self {
            topological_ordering: i64::try_from(token.topological).unwrap_or(i64::MAX),
            stream_ordering: i64::from_ne_bytes(token.stream.to_ne_bytes()),
        }
    }
}

impl fmt::Display for TopologicalToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "t{}-{}", self.topological, self.stream)
    }
}

impl FromStr for TopologicalToken {
    type Err = MatrixError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let invalid = || invalid_token("topological", text);
        let body = text.strip_prefix('t').ok_or_else(invalid)?;
        let (topological, stream) = body.split_once('-').ok_or_else(invalid)?;
        Ok(Self {
            topological: parse_position(topological).ok_or_else(invalid)?,
            stream: parse_position(stream).ok_or_else(invalid)?,
        })
    }
}

/// One position: ASCII digits only (no sign, no space) that fit a `u64`.
fn parse_position(part: &str) -> Option<u64> {
    if part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    part.parse().ok()
}

/// The `M_INVALID_PARAM` answer for an unreadable token of the given kind.
fn invalid_token(kind: &str, text: &str) -> MatrixError {
    MatrixError::invalid_param(&format!("Invalid {kind} token '{text}'"))
}

/// Where a stream's position is stored: a table and the query for its maximum.
#[derive(Debug, Clone, Copy)]
struct Source {
    /// The table the position is read from.
    table: &'static str,
    /// A query returning the table's highest position as a `bigint`, 0 if empty.
    max_sql: &'static str,
}

/// The rooms stream: the highest `matrix_events.stream_ordering` or partial-state completion.
///
/// A completion takes its position from the events' sequence without storing
/// an event, so it counts here for a sync to reach it.
const ROOMS_SOURCE: Source = Source {
    table: "matrix_events",
    max_sql: "SELECT GREATEST(
        (SELECT COALESCE(MAX(stream_ordering), 0) FROM matrix_events),
        (SELECT COALESCE(MAX(stream_ordering), 0) FROM matrix_partial_state_completed)
    )::bigint",
};

/// The typing stream: the highest `matrix_typing.stream_id`.
///
/// The table and query are those of [`crate::models::matrix_typing`], which
/// [`crate::matrix::ephemeral::typing`] reads from.
const TYPING_SOURCE: Source = Source {
    table: matrix_typing::POSITION_TABLE,
    max_sql: matrix_typing::POSITION_SQL,
};

/// The account data stream: the highest `matrix_account_data.stream_id`.
const ACCOUNT_DATA_SOURCE: Source = Source {
    table: "matrix_account_data",
    max_sql: "SELECT COALESCE(MAX(stream_id), 0)::bigint FROM matrix_account_data",
};

/// The presence stream: the highest `matrix_presence.stream_id`.
const PRESENCE_SOURCE: Source = Source {
    table: "matrix_presence",
    max_sql: "SELECT COALESCE(MAX(stream_id), 0)::bigint FROM matrix_presence",
};

/// The to-device stream: the last `matrix_device_inbox.stream_id` handed out.
///
/// It reads the table's sequence, not `MAX(stream_id)`, so the position never
/// goes back when `/sync` deletes delivered messages.
const TO_DEVICE_SOURCE: Source = Source {
    table: "matrix_device_inbox",
    max_sql: "SELECT CASE WHEN is_called THEN last_value ELSE 0 END::bigint
        FROM matrix_device_inbox_stream_id_seq",
};

/// The push-rules stream: the highest `stream_id` of any user's rule or override row.
const PUSH_RULES_SOURCE: Source = Source {
    table: "matrix_push_rule_overrides",
    max_sql: "SELECT GREATEST(
        (SELECT COALESCE(MAX(stream_id), 0) FROM matrix_push_rules),
        (SELECT COALESCE(MAX(stream_id), 0) FROM matrix_push_rule_overrides)
    )::bigint",
};

/// The receipts stream: the highest `matrix_receipts.stream_id`.
const RECEIPTS_SOURCE: Source = Source {
    table: "matrix_receipts",
    max_sql: "SELECT COALESCE(MAX(stream_id), 0)::bigint FROM matrix_receipts",
};

/// The device-lists stream: the highest `matrix_device_list_stream.stream_id`.
const DEVICE_LISTS_SOURCE: Source = Source {
    table: "matrix_device_list_stream",
    max_sql: "SELECT COALESCE(MAX(stream_id), 0)::bigint FROM matrix_device_list_stream",
};

/// The highest position in `source`.
///
/// It is 0 without a source, or before the source's table exists.
async fn max_position(conn: &mut PgConnection, source: Option<Source>) -> Result<u64, sqlx::Error> {
    let Some(source) = source else {
        return Ok(0);
    };
    let exists: bool = sqlx::query_scalar("SELECT to_regclass($1) IS NOT NULL")
        .bind(source.table)
        .fetch_one(&mut *conn)
        .await?;
    if !exists {
        return Ok(0);
    }
    let highest: i64 = sqlx::query_scalar(source.max_sql).fetch_one(conn).await?;
    Ok(u64::try_from(highest).unwrap_or(0))
}

/// The current maximum position of every stream.
///
/// One small function per stream, so a ticket that adds a stream's storage
/// changes only that stream's function.
#[derive(Debug, Clone, Copy)]
pub struct StreamPositions;

impl StreamPositions {
    /// The token naming the newest position of every stream.
    ///
    /// # Errors
    ///
    /// Returns the database error if a connection or a query fails.
    pub async fn current(db: &PgPool) -> Result<StreamToken, sqlx::Error> {
        let mut conn = db.acquire().await?;
        Self::current_on(&mut conn).await
    }

    /// [`Self::current`] on one connection.
    ///
    /// A caller can use it to read the positions inside its own transaction.
    ///
    /// # Errors
    ///
    /// Returns the database error if a query fails.
    pub async fn current_on(conn: &mut PgConnection) -> Result<StreamToken, sqlx::Error> {
        Ok(StreamToken {
            rooms: Self::rooms(conn).await?,
            account_data: Self::account_data(conn).await?,
            receipts: Self::receipts(conn).await?,
            typing: Self::typing(conn).await?,
            presence: Self::presence(conn).await?,
            to_device: Self::to_device(conn).await?,
            device_lists: Self::device_lists(conn).await?,
            push_rules: Self::push_rules(conn).await?,
            invites: Self::invites(conn).await?,
        })
    }

    /// The highest position of the rooms stream; 0 before the events table exists.
    async fn rooms(conn: &mut PgConnection) -> Result<u64, sqlx::Error> {
        max_position(conn, Some(ROOMS_SOURCE)).await
    }

    /// The highest `matrix_account_data.stream_id`; 0 before any account data.
    async fn account_data(conn: &mut PgConnection) -> Result<u64, sqlx::Error> {
        max_position(conn, Some(ACCOUNT_DATA_SOURCE)).await
    }

    /// The highest `matrix_receipts.stream_id`; 0 before that table exists.
    async fn receipts(conn: &mut PgConnection) -> Result<u64, sqlx::Error> {
        max_position(conn, Some(RECEIPTS_SOURCE)).await
    }

    /// Typing: the highest `matrix_typing.stream_id`.
    async fn typing(conn: &mut PgConnection) -> Result<u64, sqlx::Error> {
        max_position(conn, Some(TYPING_SOURCE)).await
    }

    /// The highest `matrix_presence.stream_id`; 0 before that table exists.
    async fn presence(conn: &mut PgConnection) -> Result<u64, sqlx::Error> {
        max_position(conn, Some(PRESENCE_SOURCE)).await
    }

    /// The last `matrix_device_inbox.stream_id` handed out; 0 before any.
    async fn to_device(conn: &mut PgConnection) -> Result<u64, sqlx::Error> {
        max_position(conn, Some(TO_DEVICE_SOURCE)).await
    }

    /// The highest device-list `stream_id`; 0 before any device list change.
    async fn device_lists(conn: &mut PgConnection) -> Result<u64, sqlx::Error> {
        max_position(conn, Some(DEVICE_LISTS_SOURCE)).await
    }

    /// The highest push-rules `stream_id`; 0 before those tables exist.
    async fn push_rules(conn: &mut PgConnection) -> Result<u64, sqlx::Error> {
        max_position(conn, Some(PUSH_RULES_SOURCE)).await
    }

    /// Invites: no source yet, so 0.
    async fn invites(conn: &mut PgConnection) -> Result<u64, sqlx::Error> {
        max_position(conn, None).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A token with a distinct position per stream.
    const fn sample() -> StreamToken {
        StreamToken {
            rooms: 1,
            account_data: 2,
            receipts: 3,
            typing: 4,
            presence: 5,
            to_device: 6,
            device_lists: 7,
            push_rules: 8,
            invites: 9,
        }
    }

    /// Parsing `text` must fail with a 400 `M_INVALID_PARAM`.
    fn assert_stream_invalid(text: &str) {
        let error = text.parse::<StreamToken>().unwrap_err();
        assert_eq!(error.errcode(), "M_INVALID_PARAM", "errcode of '{text}'");
        assert_eq!(
            error.status(),
            axum::http::StatusCode::BAD_REQUEST,
            "status of '{text}'"
        );
    }

    #[test]
    fn displays_every_position_in_order() {
        assert_eq!(sample().to_string(), "s1_2_3_4_5_6_7_8_9", "sample");
        assert_eq!(
            StreamToken::default().to_string(),
            "s0_0_0_0_0_0_0_0_0",
            "default"
        );
    }

    #[test]
    fn stream_token_round_trips() {
        let token = StreamToken {
            rooms: u64::MAX,
            invites: 12_345,
            ..sample()
        };
        assert_eq!(
            token.to_string().parse::<StreamToken>().unwrap(),
            token,
            "extremes"
        );
        assert_eq!(
            sample().to_string().parse::<StreamToken>().unwrap(),
            sample(),
            "sample"
        );
    }

    #[test]
    fn a_short_token_reads_missing_positions_as_zero() {
        let one = "s42".parse::<StreamToken>().unwrap();
        assert_eq!(
            one,
            StreamToken {
                rooms: 42,
                ..StreamToken::default()
            },
            "one position"
        );
        let three = "s7_8_9".parse::<StreamToken>().unwrap();
        assert_eq!(
            (
                three.rooms,
                three.account_data,
                three.receipts,
                three.typing
            ),
            (7, 8, 9, 0),
            "three positions"
        );
        assert_eq!(three.invites, 0, "the last position defaults to 0");
    }

    #[test]
    fn garbage_is_an_invalid_param() {
        for text in [
            "",
            "s",
            "x1_2",
            "1_2_3",
            "s_",
            "s1__2",
            "s1_",
            "s-1",
            "s+1",
            "s1_a",
            "s 1",
            "s1_2_3_4_5_6_7_8_9_10",
            "s99999999999999999999",
            "t1-2",
            "garbage",
        ] {
            assert_stream_invalid(text);
        }
    }

    #[test]
    fn the_error_body_names_the_token() {
        let error = "nope".parse::<StreamToken>().unwrap_err();
        assert!(error.to_string().contains("nope"), "message: {error}");
    }

    #[test]
    fn max_is_taken_field_by_field() {
        let left = StreamToken {
            rooms: 10,
            account_data: 1,
            receipts: 5,
            ..StreamToken::default()
        };
        let right = StreamToken {
            rooms: 3,
            account_data: 4,
            receipts: 5,
            invites: 2,
            ..StreamToken::default()
        };
        let merged = left.max(right);
        assert_eq!(
            merged,
            StreamToken {
                rooms: 10,
                account_data: 4,
                receipts: 5,
                invites: 2,
                ..StreamToken::default()
            },
            "field by field"
        );
        assert_eq!(merged, right.max(left), "max is symmetric");
        assert_eq!(
            sample().max(StreamToken::default()),
            sample(),
            "max with zeros"
        );
    }

    #[test]
    fn topological_token_round_trips() {
        let token = TopologicalToken {
            topological: 17,
            stream: 4096,
        };
        assert_eq!(token.to_string(), "t17-4096", "display");
        assert_eq!(
            "t17-4096".parse::<TopologicalToken>().unwrap(),
            token,
            "parse"
        );
        let largest = TopologicalToken {
            topological: u64::MAX,
            stream: 0,
        };
        assert_eq!(
            largest.to_string().parse::<TopologicalToken>().unwrap(),
            largest,
            "extremes"
        );
    }

    #[test]
    fn a_negative_stream_ordering_survives_the_token() {
        let position = TimelinePosition {
            topological_ordering: 7,
            stream_ordering: -39,
        };
        let token = TopologicalToken::from(position);
        assert_eq!(token.stream, u64::MAX - 38, "two's complement");
        let parsed = token.to_string().parse::<TopologicalToken>().unwrap();
        assert_eq!(TimelinePosition::from(parsed), position, "and back");
    }

    /// A stored event at `(topological, stream)`, for [`StreamToken::prev_batch`].
    fn event_at(topological: i64, stream: i64) -> MatrixEvent {
        MatrixEvent {
            event_id: "$first".to_owned(),
            room_id: "!room:example.test".to_owned(),
            kind: "m.room.message".to_owned(),
            state_key: None,
            sender: "@alice:example.test".to_owned(),
            origin_server_ts: 0,
            depth: topological,
            stream_ordering: stream,
            topological_ordering: topological,
            json: serde_json::Value::Null,
            outlier: false,
            rejected_reason: None,
            soft_failed: false,
            redacted_by: None,
            inserted_at: chrono::Utc::now(),
        }
    }

    #[test]
    fn prev_batch_is_next_batch_just_before_the_first_event() {
        let prev = sample().prev_batch(&event_at(2000, 12));
        let parsed = prev.parse::<StreamToken>().unwrap();

        assert_eq!(
            parsed,
            StreamToken {
                rooms: 11,
                ..sample()
            },
            "the rooms position is one below the event's, the rest is next_batch"
        );
        let at_one = sample().prev_batch(&event_at(3, 1));
        assert_eq!(
            at_one.parse::<StreamToken>().unwrap().rooms,
            0,
            "the first stream position gives 0"
        );
    }

    #[test]
    fn prev_batch_of_a_backfilled_event_is_topological() {
        let backfilled = sample().prev_batch(&event_at(7, -2));
        let at_zero = sample().prev_batch(&event_at(7, 0));

        assert_eq!(
            backfilled,
            TopologicalToken::from(TimelinePosition {
                topological_ordering: 7,
                stream_ordering: -3,
            })
            .to_string(),
            "just below the event, two's complement"
        );
        assert_eq!(at_zero, "t7-18446744073709551615", "0 - 1 is -1");
    }

    #[test]
    fn the_topological_token_before_an_event_is_one_stream_step_below_it() {
        let live = TopologicalToken::before(&event_at(9, 12));
        let backfilled = TopologicalToken::before(&event_at(4, -1));

        assert_eq!(live.to_string(), "t9-11", "the event's depth, stream - 1");
        assert_eq!(
            TimelinePosition::from(backfilled),
            TimelinePosition {
                topological_ordering: 4,
                stream_ordering: -2,
            },
            "a negative stream ordering goes further down"
        );
    }

    #[test]
    fn bad_topological_tokens_are_invalid_params() {
        for text in [
            "",
            "t",
            "t1",
            "t1-",
            "t-1",
            "t1-2-3",
            "t1_2",
            "s1-2",
            "t+1-2",
            "t1-x",
            "t1- 2",
            "t99999999999999999999-1",
        ] {
            let error = text.parse::<TopologicalToken>().unwrap_err();
            assert_eq!(error.errcode(), "M_INVALID_PARAM", "errcode of '{text}'");
        }
    }

    #[tokio::test]
    async fn current_is_all_zero_before_any_stream_has_a_source() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let token = StreamPositions::current(db.pool()).await.unwrap();
        assert_eq!(token, StreamToken::default(), "every stream at 0");
    }

    #[tokio::test]
    async fn to_device_follows_the_inbox_sequence_and_survives_deletes() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool();
        let user = crate::test_fixtures::local_user(pool, "token_to_device").await;
        let device = crate::models::matrix_device::upsert(pool, user.id, "DEV", None)
            .await
            .unwrap();
        let before = StreamPositions::current(pool).await.unwrap();
        assert_eq!(before.to_device, 0, "no message yet");

        let inserted = sqlx::query(
            "INSERT INTO matrix_device_inbox (user_id, device_id, message_json)
             VALUES ($1, $2, '{}'), ($1, $2, '{}')",
        )
        .bind(device.user_id)
        .bind(&device.device_id)
        .execute(pool)
        .await
        .unwrap()
        .rows_affected();
        assert_eq!(inserted, 2, "two messages stored");
        let after = StreamPositions::current(pool).await.unwrap();
        assert_eq!(after.to_device, 2, "the last stream id");

        let deleted = sqlx::query("DELETE FROM matrix_device_inbox")
            .execute(pool)
            .await
            .unwrap()
            .rows_affected();
        assert_eq!(deleted, 2, "both rows deleted");
        let kept = StreamPositions::current(pool).await.unwrap();
        assert_eq!(
            kept.to_device, 2,
            "deleting does not move the position back"
        );
    }

    #[tokio::test]
    async fn device_lists_follow_the_device_list_stream() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool();
        let before = StreamPositions::current(pool).await.unwrap();
        assert_eq!(before.device_lists, 0, "no change yet");

        let inserted = sqlx::query(
            "INSERT INTO matrix_device_list_stream (user_id) VALUES ('@a:test'), ('@b:test')",
        )
        .execute(pool)
        .await
        .unwrap()
        .rows_affected();
        assert_eq!(inserted, 2, "two changes stored");
        let after = StreamPositions::current(pool).await.unwrap();
        assert_eq!(after.device_lists, 2, "the last stream id");
        assert_eq!(
            StreamToken {
                device_lists: 0,
                ..after
            },
            StreamToken::default(),
            "other streams are still 0"
        );
    }

    #[tokio::test]
    async fn rooms_counts_a_partial_state_completion() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool();
        crate::models::matrix_partial_state::record_completion(pool, "!room:test")
            .await
            .unwrap();

        let token = StreamPositions::current(pool).await.unwrap();

        assert!(token.rooms > 0, "the completion's position, with no event");
    }

    #[tokio::test]
    async fn rooms_reads_the_highest_stream_ordering() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let mut conn = db.pool().acquire().await.unwrap();
        let created = sqlx::query("CREATE TEMP TABLE matrix_events (stream_ordering bigint)")
            .execute(&mut *conn)
            .await
            .unwrap()
            .rows_affected();
        assert_eq!(created, 0, "a table creation affects no rows");
        let empty = StreamPositions::current_on(&mut conn).await.unwrap();
        assert_eq!(empty.rooms, 0, "an empty table is position 0");

        let inserted = sqlx::query("INSERT INTO matrix_events VALUES (3), (9), (5)")
            .execute(&mut *conn)
            .await
            .unwrap()
            .rows_affected();
        assert_eq!(inserted, 3, "rows inserted");
        let token = StreamPositions::current_on(&mut conn).await.unwrap();
        assert_eq!(token.rooms, 9, "the highest stream ordering");
        assert_eq!(
            StreamToken { rooms: 0, ..token },
            StreamToken::default(),
            "other streams are still 0"
        );
    }
}

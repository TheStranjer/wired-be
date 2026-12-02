//! The public room directory: the rooms published in `matrix_rooms.is_public`, as clients list them.
//!
//! Application services publish rooms under networks of their own in
//! `matrix_appservice_room_list` ([`set_listed`]); [`Networks`] picks which of
//! the two [`list`] reads.
//!
//! [`list`] reads each published room's name, topic, canonical alias, avatar,
//! history visibility, guest access, join rule and type from its current
//! state, and counts the joined members. A room nobody is joined to is not
//! listed. Rooms come most joined members first, then by room ID.
//!
//! A search term matches the name, topic or canonical alias, case-insensitively,
//! anywhere in the text; [`escape_like`] makes its `%`, `_` and `\` literal.

use serde::Serialize;
use sqlx::{FromRow, PgExecutor};

use crate::{error::AppResult, models::matrix_user_directory::escape_like};

/// [`list`]: the published rooms matching `$1` and `$2`, one page.
///
/// `$1` is the escaped search pattern or NULL, `$2` the wanted room types
/// (`''` for a room with none) or NULL, `$3` the row limit and `$4` the offset.
/// `$5` takes the main directory, `$6` every application service list, and
/// `$7` and `$8` otherwise name the one list wanted (NULL for none).
const LIST_SQL: &str = "WITH rooms AS (
    SELECT r.room_id,
           (SELECT count(*) FROM matrix_memberships m
             WHERE m.room_id = r.room_id AND m.membership = 'join') AS joined,
           (SELECT jsonb_object_agg(c.\"type\",
                       CASE WHEN e.redacted_by IS NULL
                            THEN e.json -> 'content' ELSE '{}'::jsonb END)
              FROM matrix_current_state c
              JOIN matrix_events e ON e.event_id = c.event_id
             WHERE c.room_id = r.room_id
               AND c.state_key = ''
               AND c.\"type\" IN ('m.room.name', 'm.room.topic', 'm.room.canonical_alias',
                                'm.room.avatar', 'm.room.history_visibility',
                                'm.room.guest_access', 'm.room.join_rules',
                                'm.room.create')) AS s
      FROM matrix_rooms r
     WHERE ($5::boolean AND r.is_public)
        OR r.room_id IN (SELECT a.room_id FROM matrix_appservice_room_list a
                          WHERE $6::boolean
                             OR (a.appservice_id = $7::text AND a.network_id = $8::text))
), listed AS (
    SELECT room_id,
           joined AS num_joined_members,
           s -> 'm.room.name' ->> 'name' AS name,
           s -> 'm.room.topic' ->> 'topic' AS topic,
           s -> 'm.room.canonical_alias' ->> 'alias' AS canonical_alias,
           s -> 'm.room.avatar' ->> 'url' AS avatar_url,
           COALESCE(s -> 'm.room.history_visibility' ->> 'history_visibility'
                    = 'world_readable', false) AS world_readable,
           COALESCE(s -> 'm.room.guest_access' ->> 'guest_access' = 'can_join', false)
               AS guest_can_join,
           COALESCE(s -> 'm.room.join_rules' ->> 'join_rule', 'invite') AS join_rule,
           s -> 'm.room.create' ->> 'type' AS room_type
      FROM rooms
     WHERE joined > 0
)
SELECT room_id, num_joined_members, name, topic, canonical_alias, avatar_url,
       world_readable, guest_can_join, join_rule, room_type,
       count(*) OVER () AS total
  FROM listed
 WHERE ($1::text IS NULL OR name ILIKE $1 OR topic ILIKE $1 OR canonical_alias ILIKE $1)
   AND ($2::text[] IS NULL OR COALESCE(room_type, '') = ANY($2))
 ORDER BY num_joined_members DESC, room_id COLLATE \"C\"
 LIMIT $3 OFFSET $4";

/// [`set_listed`]: publishes a room under a network.
const LIST_ROOM_SQL: &str = "INSERT INTO matrix_appservice_room_list
     (appservice_id, network_id, room_id) VALUES ($1, $2, $3)
     ON CONFLICT (appservice_id, network_id, room_id) DO NOTHING";

/// [`set_listed`]: takes a room off a network's list.
const UNLIST_ROOM_SQL: &str = "DELETE FROM matrix_appservice_room_list
     WHERE appservice_id = $1 AND network_id = $2 AND room_id = $3";

/// A room's place in the list of one application service network.
#[derive(Clone, Copy, Debug)]
pub struct Listing<'a> {
    /// The application service that owns the list.
    pub appservice: &'a str,
    /// Its network.
    pub network: &'a str,
    /// The room.
    pub room: &'a str,
}

/// Which directories [`list`] reads.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Networks<'a> {
    /// The server's own directory.
    #[default]
    Main,
    /// The server's own directory and every application service list.
    All,
    /// The list of one network of one application service.
    Of {
        /// The application service.
        appservice_id: &'a str,
        /// Its network.
        network_id: &'a str,
    },
}

/// One room of the directory, as a chunk of `/publicRooms` reads.
///
/// A field the room has no value for is left out of the JSON.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, FromRow)]
pub struct PublicRoom {
    /// The room ID.
    pub room_id: String,
    /// How many users are joined.
    pub num_joined_members: i64,
    /// The `m.room.name`, if set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The `m.room.topic`, if set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub topic: Option<String>,
    /// The main alias of the `m.room.canonical_alias`, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub canonical_alias: Option<String>,
    /// The `mxc://` URI of the room's avatar, if set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avatar_url: Option<String>,
    /// Whether anyone may read the history without joining.
    pub world_readable: bool,
    /// Whether guests may join.
    pub guest_can_join: bool,
    /// The join rule; `invite` when the room sets none.
    pub join_rule: String,
    /// The `type` of the `m.room.create` event, for a room that has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub room_type: Option<String>,
}

/// What [`list`] looks for.
#[derive(Clone, Copy, Debug)]
pub struct Search<'a> {
    /// Text the name, topic or canonical alias contains; `None` for every room.
    pub term: Option<&'a str>,
    /// The room types wanted, with `None` for a room that has no type; `None` for any.
    pub room_types: Option<&'a [Option<String>]>,
    /// The most rooms to return.
    pub limit: i64,
    /// The rooms to skip.
    pub offset: i64,
    /// The directories to read.
    pub networks: Networks<'a>,
}

/// One page of the directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Page {
    /// The rooms of the page.
    pub rooms: Vec<PublicRoom>,
    /// How many rooms match the search in all; 0 when the page is empty.
    pub total: i64,
}

/// A room and the number of rooms that matched the search.
#[derive(Debug, FromRow)]
struct Row {
    /// The room.
    #[sqlx(flatten)]
    room: PublicRoom,
    /// The size of the whole result.
    total: i64,
}

/// Lists the published rooms that match `search`.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn list<'e, E: PgExecutor<'e>>(executor: E, search: &Search<'_>) -> AppResult<Page> {
    let pattern = search
        .term
        .map(str::trim)
        .filter(|term| !term.is_empty())
        .map(|term| format!("%{}%", escape_like(term)));
    let types: Option<Vec<String>> =
        search
            .room_types
            .filter(|wanted| !wanted.is_empty())
            .map(|wanted| {
                wanted
                    .iter()
                    .map(|each| each.clone().unwrap_or_default())
                    .collect()
            });
    let (appservice_id, network_id) = match search.networks {
        Networks::Of {
            appservice_id,
            network_id,
        } => (Some(appservice_id), Some(network_id)),
        Networks::Main | Networks::All => (None, None),
    };
    let rows = sqlx::query_as::<_, Row>(LIST_SQL)
        .bind(pattern)
        .bind(types)
        .bind(search.limit)
        .bind(search.offset)
        .bind(matches!(search.networks, Networks::Main | Networks::All))
        .bind(search.networks == Networks::All)
        .bind(appservice_id)
        .bind(network_id)
        .fetch_all(executor)
        .await?;
    let total = rows.first().map_or(0, |row| row.total);
    Ok(Page {
        rooms: rows.into_iter().map(|row| row.room).collect(),
        total,
    })
}

/// Publishes `listing` when `public`, else takes it off the list.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn set_listed<'e, E: PgExecutor<'e>>(
    executor: E,
    listing: &Listing<'_>,
    public: bool,
) -> AppResult<()> {
    let sql = if public {
        LIST_ROOM_SQL
    } else {
        UNLIST_ROOM_SQL
    };
    sqlx::query(sql)
        .bind(listing.appservice)
        .bind(listing.network)
        .bind(listing.room)
        .execute(executor)
        .await
        .map(drop)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::matrix_room::{self, NewMatrixRoom};

    /// Records a published room with `joined` joined members.
    async fn publish(pool: &sqlx::PgPool, room_id: &str, is_public: bool, joined: usize) {
        matrix_room::insert(
            pool,
            &NewMatrixRoom {
                room_id,
                room_version: "11",
                creator: "@a:example.test",
                is_public,
            },
        )
        .await
        .expect("the room inserts");
        for index in 0..joined {
            sqlx::query(
                "INSERT INTO matrix_memberships (room_id, user_id, membership, event_id, \
                 stream_ordering, sender) VALUES ($1, $2, 'join', $3, $4, $2)",
            )
            .bind(room_id)
            .bind(format!("@u{index}:example.test"))
            .bind(format!("$e{index}{room_id}"))
            .bind(i64::try_from(index).expect("small"))
            .execute(pool)
            .await
            .map(drop)
            .expect("the member inserts");
        }
    }

    /// A search for everything, `limit` rooms at a time.
    const fn all(limit: i64) -> Search<'static> {
        Search {
            term: None,
            room_types: None,
            limit,
            offset: 0,
            networks: Networks::Main,
        }
    }

    #[tokio::test]
    async fn network_lists_are_read_apart_from_the_main_directory() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        publish(db.pool(), "!main:example.test", true, 1).await;
        publish(db.pool(), "!irc:example.test", false, 1).await;
        publish(db.pool(), "!other:example.test", false, 1).await;
        let irc = Listing {
            appservice: "bridge",
            network: "irc",
            room: "!irc:example.test",
        };
        let other = Listing {
            network: "xmpp",
            room: "!other:example.test",
            ..irc
        };
        for listing in [irc, irc, other] {
            set_listed(db.pool(), &listing, true).await.expect("lists");
        }
        let of_irc = Networks::Of {
            appservice_id: "bridge",
            network_id: "irc",
        };
        for (networks, want) in [
            (Networks::Main, vec!["!main:example.test"]),
            (
                Networks::All,
                vec![
                    "!irc:example.test",
                    "!main:example.test",
                    "!other:example.test",
                ],
            ),
            (of_irc, vec!["!irc:example.test"]),
        ] {
            let search = Search {
                networks,
                ..all(10)
            };
            let page = list(db.pool(), &search).await.expect("reads");
            let ids: Vec<&str> = page
                .rooms
                .iter()
                .map(|room| room.room_id.as_str())
                .collect();
            assert_eq!(ids, want, "{networks:?}");
        }
        set_listed(db.pool(), &irc, false).await.expect("unlists");
        let search = Search {
            networks: of_irc,
            ..all(10)
        };
        let page = list(db.pool(), &search).await.expect("reads");
        assert!(page.rooms.is_empty(), "taken off the list");
    }

    #[tokio::test]
    async fn rooms_come_most_joined_first_then_by_id() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        publish(db.pool(), "!b:example.test", true, 2).await;
        publish(db.pool(), "!a:example.test", true, 2).await;
        publish(db.pool(), "!big:example.test", true, 3).await;
        publish(db.pool(), "!hidden:example.test", false, 5).await;
        publish(db.pool(), "!empty:example.test", true, 0).await;

        let page = list(db.pool(), &all(10)).await.expect("lists");

        let ids: Vec<&str> = page
            .rooms
            .iter()
            .map(|room| room.room_id.as_str())
            .collect();
        assert_eq!(
            ids,
            ["!big:example.test", "!a:example.test", "!b:example.test"],
            "unpublished and empty rooms are left out"
        );
        assert_eq!(page.total, 3, "the whole result");
        let first = page.rooms.first().expect("a room");
        assert_eq!(first.num_joined_members, 3, "members counted");
        assert_eq!(first.join_rule, "invite", "the default join rule");
    }

    #[tokio::test]
    async fn an_offset_past_the_end_is_empty() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        publish(db.pool(), "!a:example.test", true, 1).await;
        let search = Search {
            offset: 5,
            ..all(10)
        };

        let page = list(db.pool(), &search).await.expect("lists");

        assert!(page.rooms.is_empty(), "nothing left");
        assert_eq!(page.total, 0, "no total for an empty page");
    }

    #[test]
    fn wildcards_in_a_term_are_literal() {
        assert_eq!(escape_like("50%_\\"), "50\\%\\_\\\\", "escaped");
    }
}

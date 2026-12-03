//! The Matrix user directory: who a user can find by name.
//!
//! [`search`] looks through two kinds of user. Local ones are live accounts
//! with a Matrix identity (`matrix_accounts` joined to `users` for the display
//! name and to `matrix_profiles` for the `mxc://` avatar); deactivated and
//! suspended accounts are left out, and so is the server-notices account.
//! Remote ones are members of rooms (`matrix_memberships`, which carries their
//! `display_name` and `avatar_url`).
//!
//! A user is visible to the searcher when joined to a room the searcher has
//! joined, or to an open room: one whose join rule is `public` or whose history
//! is `world_readable`, and which a local user is still joined to (the stored
//! state of a room this server has left is stale). As in Synapse, searchers do
//! not share a room with themselves, so they find themselves only through an
//! open room. Remote users are found only when visible; so are local ones
//! unless [`Search::all_local_users`] is set. Local users come first, then
//! everyone by display name.
//!
//! A search term is split on whitespace and every word has to match: as a
//! prefix of a word of the display name, as a prefix of the localpart, or as a
//! substring of the full user ID. Matching is case-insensitive `ILIKE`;
//! [`escape_like`] makes `%`, `_` and `\` in a word literal.

use serde::Serialize;
use sqlx::PgExecutor;

use crate::error::AppResult;

/// The most words of a search term that are matched; later ones are ignored.
pub const MAX_WORDS: usize = 8;

/// [`search`]: the visible candidates, filtered by every word, local users first.
///
/// `$1` is this server's name, `$2` the searcher's user ID, `$3` the escaped
/// words, `$4` the row limit and `$5` whether every local user is a candidate.
/// `shared_rooms` are the searcher's joined rooms and `open_rooms` the public or
/// world-readable ones.
const SEARCH_SQL: &str = "WITH shared_rooms AS MATERIALIZED (
    SELECT mine.room_id
      FROM matrix_memberships mine
     WHERE mine.user_id = $2::text
       AND mine.membership = 'join'
), open_rooms AS MATERIALIZED (
    SELECT r.room_id
      FROM matrix_rooms r
      JOIN matrix_current_state s
        ON s.room_id = r.room_id
       AND s.\"type\" IN ('m.room.join_rules', 'm.room.history_visibility')
       AND s.state_key = ''
      JOIN matrix_events e ON e.event_id = s.event_id
     WHERE ((s.\"type\" = 'm.room.join_rules'
             AND e.json -> 'content' ->> 'join_rule' = 'public')
         OR (s.\"type\" = 'm.room.history_visibility'
             AND e.json -> 'content' ->> 'history_visibility' = 'world_readable'))
       AND EXISTS (
           SELECT 1 FROM matrix_memberships here
            WHERE here.room_id = r.room_id
              AND here.membership = 'join'
              AND lower(substr(here.user_id, strpos(here.user_id, ':') + 1))
                  = lower($1::text))
), candidates AS (
    SELECT '@' || a.localpart || ':' || $1::text AS user_id,
           a.localpart AS localpart,
           COALESCE(NULLIF(u.name, ''), a.localpart) AS display_name,
           p.avatar_mxc AS avatar_url,
           0 AS local_first
      FROM matrix_accounts a
      JOIN users u ON u.id = a.user_id
      LEFT JOIN matrix_profiles p ON p.user_id = a.user_id
     WHERE a.status = 'active'
       AND a.deactivated_at IS NULL
       AND NOT u.local_deactivated
       AND u.suspended_at IS NULL
       AND u.nickname <> 'internal.notices'
       AND ($5::boolean OR EXISTS (
           SELECT 1 FROM matrix_memberships seen
            WHERE seen.user_id = '@' || a.localpart || ':' || $1::text
              AND seen.membership = 'join'
              AND (seen.room_id IN (SELECT room_id FROM open_rooms)
                OR (seen.user_id <> $2::text
                    AND seen.room_id IN (SELECT room_id FROM shared_rooms)))))
    UNION ALL
    (SELECT DISTINCT ON (m.user_id)
            m.user_id AS user_id,
            substr(split_part(m.user_id, ':', 1), 2) AS localpart,
            m.display_name AS display_name,
            m.avatar_url AS avatar_url,
            1 AS local_first
       FROM matrix_memberships m
      WHERE m.membership = 'join'
        AND lower(substr(m.user_id, strpos(m.user_id, ':') + 1)) <> lower($1::text)
        AND (m.room_id IN (SELECT room_id FROM shared_rooms)
          OR m.room_id IN (SELECT room_id FROM open_rooms))
      ORDER BY m.user_id, m.stream_ordering DESC)
)
SELECT c.user_id, c.display_name, c.avatar_url
  FROM candidates c
 WHERE NOT EXISTS (
       SELECT 1 FROM unnest($3::text[]) AS w(word)
        WHERE NOT (COALESCE(c.display_name, '') ILIKE w.word || '%'
                OR COALESCE(c.display_name, '') ILIKE '% ' || w.word || '%'
                OR c.localpart ILIKE w.word || '%'
                OR c.user_id ILIKE '%' || w.word || '%'))
 ORDER BY c.local_first, lower(c.display_name) NULLS LAST, c.user_id
 LIMIT $4";

/// One user the directory found.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct DirectoryUser {
    /// The full Matrix user ID, `@localpart:server`.
    pub user_id: String,
    /// The display name, when the user has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// The `mxc://` avatar, when the user has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avatar_url: Option<String>,
}

/// What [`search`] looks for.
#[derive(Clone, Copy, Debug)]
pub struct Search<'a> {
    /// This server's name, the server part of local user IDs.
    pub server_name: &'a str,
    /// The Matrix user ID of the searcher, whose rooms decide who is visible.
    pub searcher: &'a str,
    /// The search term; users matching every word of it are found.
    pub term: &'a str,
    /// The most users to return.
    pub limit: i64,
    /// Whether every local user is searched, visible to the searcher or not.
    pub all_local_users: bool,
}

/// `word` with the `ILIKE` wildcards (`%`, `_`) and the escape character (`\`) made literal.
#[must_use]
pub fn escape_like(word: &str) -> String {
    let mut escaped = String::with_capacity(word.len());
    for ch in word.chars() {
        if matches!(ch, '%' | '_' | '\\') {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    escaped
}

/// The users matching `query`, local ones first, then by display name.
///
/// A term with no words finds nobody.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn search<'e, E>(executor: E, query: &Search<'_>) -> AppResult<Vec<DirectoryUser>>
where
    E: PgExecutor<'e>,
{
    let words: Vec<String> = query
        .term
        .split_whitespace()
        .take(MAX_WORDS)
        .map(escape_like)
        .collect();
    if words.is_empty() {
        return Ok(Vec::new());
    }
    let users = sqlx::query_as::<_, DirectoryUser>(SEARCH_SQL)
        .bind(query.server_name)
        .bind(query.searcher)
        .bind(words)
        .bind(query.limit)
        .bind(query.all_local_users)
        .fetch_all(executor)
        .await?;
    Ok(users)
}

#[cfg(test)]
mod tests;

//! The Connected feed's candidate pool and the viewer's signals for it.
//!
//! [`load`] takes the hottest recent posts plus the recent posts of followed
//! accounts from `post_rank_base`, then reads each signal for the whole pool
//! with one `= ANY($2)` query, so a request costs a fixed number of queries
//! however many posts there are. Text and image similarity are added by
//! [`similarity`]. A post the viewer read within [`SEEN_WINDOW_HOURS`] of
//! being served it is left out, and one only served is marked as seen.
//! Ordering is [`score`](super::score)'s job.
//!
//! The pool leaves out the viewer's own posts, blocked, muted and rejected
//! authors, posts shown less, and posts the viewer already favourited, reacted
//! to, bookmarked, boosted, replied to, quoted or voted in, since acting on a
//! post means it was read.

use std::collections::{BTreeSet, HashMap, HashSet};

use chrono::{DateTime, Utc};
use sqlx::PgPool;
use tracing::debug;
use uuid::Uuid;

use super::{
    score::{Candidate, Reach},
    similarity,
};
use crate::{
    error::AppResult,
    models::{
        connected_preferences::{self, effective_languages},
        status_embedding::EmbeddingKind,
        user::User,
    },
};

/// How many hot posts the pool takes.
pub const HOT_POOL: i64 = 500;
/// How many recent posts of followed accounts the pool adds.
pub const FOLLOWED_POOL: i64 = 200;
/// Followers below which an author counts as new.
pub const NEW_AUTHOR_FOLLOWERS: i32 = 25;
/// Tag points a followed hashtag adds.
pub const FOLLOWED_TAG_POINTS: f64 = 5.0;
/// How many hours after a post was first served it counts as seen.
pub const SEEN_WINDOW_HOURS: i32 = 24;
/// The dwell time from which a served post counts as read, in milliseconds.
pub const READ_DWELL_MS: i32 = 4000;

/// The pool: hot and followed posts the viewer `$1` may see.
///
/// `$2` and `$3` are the sizes of the hot and followed halves. `$4` is the
/// primary language subtags to keep, `NULL` to keep every language; a post
/// with no language is always kept.
const POOL_SQL: &str = "WITH hot AS (
    SELECT r.status_id FROM post_rank_base r
     WHERE r.posted_at > now() - interval '48 hours'
     ORDER BY (r.base + r.peer_boost * 10)
              / power(EXTRACT(EPOCH FROM now() - r.posted_at) / 3600 + 2, 1.5) DESC
     LIMIT $2
), followed AS (
    SELECT r.status_id FROM post_rank_base r
     WHERE r.posted_at > now() - interval '48 hours'
       AND r.author_id IN (SELECT followee_id FROM follows
                            WHERE follower_id = $1 AND state = 'accepted')
     ORDER BY r.posted_at DESC
     LIMIT $3
)
SELECT r.status_id, r.author_id, r.posted_at, r.likes, r.reactions, r.boosts,
       r.talk, r.peer_boost, r.peer_domain
  FROM post_rank_base r
  JOIN statuses s ON s.id = r.status_id AND s.deleted_at IS NULL
  JOIN users u ON u.id = r.author_id AND u.is_active
 WHERE r.status_id IN (SELECT status_id FROM hot UNION SELECT status_id FROM followed)
   AND r.author_id <> $1
   AND ($4::text[] IS NULL
        OR s.language IS NULL
        OR lower(split_part(s.language, '-', 1)) = ANY($4::text[]))
   AND NOT EXISTS (SELECT 1 FROM blocks b
                    WHERE (b.blocker_id = $1 AND b.blocked_id = r.author_id)
                       OR (b.blocker_id = r.author_id AND b.blocked_id = $1))
   AND NOT EXISTS (SELECT 1 FROM mutes m
                    WHERE m.muter_id = $1 AND m.muted_id = r.author_id
                      AND (m.expires_at IS NULL OR m.expires_at > now()))
   AND NOT EXISTS (SELECT 1 FROM user_domain_blocks d
                    WHERE d.user_id = $1 AND d.domain = r.domain)
   AND NOT EXISTS (SELECT 1 FROM instance_policy_domains p
                    WHERE p.domain = r.domain AND p.action = 'reject')
   AND NOT EXISTS (SELECT 1 FROM connected_show_less x
                    WHERE x.viewer_id = $1 AND x.status_id = r.status_id)
   AND NOT EXISTS (SELECT 1 FROM favourites f
                    WHERE f.user_id = $1 AND f.status_id = r.status_id)
   AND NOT EXISTS (SELECT 1 FROM emoji_reactions e
                    WHERE e.user_id = $1 AND e.status_id = r.status_id)
   AND NOT EXISTS (SELECT 1 FROM bookmarks k
                    WHERE k.user_id = $1 AND k.status_id = r.status_id)
   AND NOT EXISTS (SELECT 1 FROM statuses b
                    WHERE b.reblog_of_id = r.status_id AND b.user_id = $1
                      AND b.deleted_at IS NULL)
   AND NOT EXISTS (SELECT 1 FROM statuses p
                    WHERE p.in_reply_to_id = r.status_id AND p.user_id = $1
                      AND p.deleted_at IS NULL)
   AND NOT EXISTS (SELECT 1 FROM statuses q
                    WHERE q.quote_of_id = r.status_id AND q.user_id = $1
                      AND q.deleted_at IS NULL)
   AND NOT EXISTS (SELECT 1 FROM polls o JOIN poll_votes v ON v.poll_id = o.id
                    WHERE o.status_id = r.status_id AND v.user_id = $1)";

/// The viewer's points per author over the affinity window.
const AFFINITY_SQL: &str = "SELECT author_id, sum(points)::float8 FROM viewer_author_affinity
 WHERE viewer_id = $1 AND author_id = ANY($2) AND day > current_date - 90
 GROUP BY author_id";

/// How many followed accounts favourited, reblogged or reacted to each post.
const SOCIAL_PROOF_SQL: &str = "SELECT x.status_id, count(DISTINCT x.user_id)::int
  FROM (SELECT user_id, status_id FROM favourites WHERE status_id = ANY($2)
        UNION ALL
        SELECT user_id, reblog_of_id FROM statuses
         WHERE reblog_of_id = ANY($2) AND deleted_at IS NULL
        UNION ALL
        SELECT user_id, status_id FROM emoji_reactions WHERE status_id = ANY($2)) x
  JOIN follows f ON f.follower_id = $1 AND f.followee_id = x.user_id AND f.state = 'accepted'
 GROUP BY x.status_id";

/// The viewer's points for each hashtag of each post (`$3` is the followed bonus).
const TAGS_SQL: &str = "SELECT sh.status_id, h.name,
       (COALESCE(a.points, 0) + CASE WHEN hf.user_id IS NULL THEN 0 ELSE $3 END)::float8
  FROM status_hashtags sh
  JOIN hashtags h ON h.id = sh.hashtag_id
  LEFT JOIN (SELECT hashtag_id, sum(points) AS points FROM viewer_tag_affinity
              WHERE viewer_id = $1 AND day > current_date - 90
              GROUP BY hashtag_id) a ON a.hashtag_id = sh.hashtag_id
  LEFT JOIN hashtag_follows hf ON hf.user_id = $1 AND hf.hashtag_id = sh.hashtag_id
 WHERE sh.status_id = ANY($2)";

/// Which of the authors the viewer follows.
const FOLLOWED_SQL: &str = "SELECT followee_id FROM follows \
     WHERE follower_id = $1 AND state = 'accepted' AND followee_id = ANY($2)";

/// Which of the authors an account the viewer follows follows.
const TWO_HOP_SQL: &str = "SELECT DISTINCT f2.followee_id
  FROM follows f1
  JOIN follows f2 ON f2.follower_id = f1.followee_id AND f2.state = 'accepted'
 WHERE f1.follower_id = $1 AND f1.state = 'accepted' AND f2.followee_id = ANY($2)";

/// Which of the authors have fewer than `$3` followers.
const NEW_AUTHORS_SQL: &str = "SELECT id FROM users \
     WHERE id = ANY($2) AND COALESCE(remote_followers_count, followers_count) < $3";

/// Which posts the viewer was served lately, and whether each was read.
///
/// `$3` is the dwell time that counts as reading and `$4` the window in hours.
const SEEN_SQL: &str = "SELECT status_id,
       (COALESCE(dwell_ms, 0) >= $3
        OR opened_thread OR opened_media OR opened_profile OR opened_link) AS read
  FROM connected_served
 WHERE user_id = $1 AND status_id = ANY($2)
   AND served_at > now() - make_interval(hours => $4)";

/// One post of the pool, before the viewer's signals.
#[derive(Debug, sqlx::FromRow)]
struct PoolRow {
    /// The post.
    status_id: Uuid,
    /// Its author.
    author_id: Uuid,
    /// When it was posted.
    posted_at: DateTime<Utc>,
    /// Its favourites.
    likes: i32,
    /// Its emoji reactions.
    reactions: i32,
    /// Its reblogs.
    boosts: i32,
    /// Its replies and quotes.
    talk: i32,
    /// Its normalized peer trend strength.
    peer_boost: f64,
    /// The peer that strength came from.
    peer_domain: Option<String>,
}

/// The viewer's hashtag signal for one post.
#[derive(Debug, Default)]
struct TagSignal {
    /// The points of all the post's hashtags.
    affinity: f64,
    /// The hashtag with the most points, if any has points above zero.
    best: Option<(f64, String)>,
}

impl TagSignal {
    /// Counts one hashtag of the post; equal points go to the first name.
    fn add(&mut self, name: String, points: f64) {
        self.affinity += points;
        let better = points > 0.0
            && self.best.as_ref().is_none_or(|(most, first)| {
                points
                    .total_cmp(most)
                    .then_with(|| first.cmp(&name))
                    .is_gt()
            });
        if better {
            self.best = Some((points, name));
        }
    }
}

/// The viewer's signals for the whole pool, keyed by post or author id.
#[derive(Debug)]
struct Signals {
    /// Affinity points by author.
    affinity: HashMap<Uuid, f64>,
    /// Engaging followed accounts by post.
    social_proof: HashMap<Uuid, i32>,
    /// Hashtag signal by post.
    tags: HashMap<Uuid, TagSignal>,
    /// Authors the viewer follows.
    followed: HashSet<Uuid>,
    /// Authors followed by someone the viewer follows.
    two_hop: HashSet<Uuid>,
    /// Authors with few followers.
    new_authors: HashSet<Uuid>,
    /// Posts the viewer was served lately.
    seen: HashSet<Uuid>,
}

impl Signals {
    /// The scorer's candidate for one pool row.
    fn candidate(&self, row: PoolRow) -> Candidate {
        let reach = if self.followed.contains(&row.author_id) {
            Reach::Followed
        } else if self.two_hop.contains(&row.author_id) {
            Reach::TwoHop
        } else {
            Reach::Outside
        };
        let tags = self.tags.get(&row.status_id);
        Candidate {
            status_id: row.status_id,
            author_id: row.author_id,
            posted_at: row.posted_at,
            likes: row.likes,
            reactions: row.reactions,
            boosts: row.boosts,
            talk: row.talk,
            peer_boost: row.peer_boost,
            peer_domain: row.peer_domain,
            reach,
            author_affinity: self
                .affinity
                .get(&row.author_id)
                .copied()
                .unwrap_or_default(),
            social_proof: self
                .social_proof
                .get(&row.status_id)
                .copied()
                .unwrap_or_default(),
            tag_affinity: tags.map_or(0.0, |signal| signal.affinity),
            best_tag: tags.and_then(|signal| signal.best.as_ref().map(|(_, name)| name.clone())),
            is_new_author: self.new_authors.contains(&row.author_id),
            is_seen: self.seen.contains(&row.status_id),
            text_similarity: None,
            image_similarity: None,
        }
    }
}

/// The scorer's candidates for `viewer`, signals attached.
///
/// Posts the viewer has read lately are not among them. They come in pool
/// order, which means nothing: ranking them is the scorer's job.
///
/// # Errors
///
/// Any database failure (connection, encoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn load(pool: &PgPool, viewer: &User) -> AppResult<Vec<Candidate>> {
    let languages = kept_languages(pool, viewer).await?;
    let mut rows = pool_rows(
        pool,
        viewer.id,
        HOT_POOL,
        FOLLOWED_POOL,
        languages.as_deref(),
    )
    .await?;
    let pool_ids: Vec<Uuid> = rows.iter().map(|row| row.status_id).collect();
    let served = served_posts(pool, viewer.id, &pool_ids).await?;
    rows.retain(|row| served.get(&row.status_id) != Some(&true));
    let status_ids: Vec<Uuid> = rows.iter().map(|row| row.status_id).collect();
    let author_ids: Vec<Uuid> = rows
        .iter()
        .map(|row| row.author_id)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let signals = Signals {
        affinity: author_affinity(pool, viewer.id, &author_ids).await?,
        social_proof: social_proof(pool, viewer.id, &status_ids).await?,
        tags: tag_signals(pool, viewer.id, &status_ids).await?,
        followed: followed_authors(pool, viewer.id, &author_ids).await?,
        two_hop: two_hop_authors(pool, viewer.id, &author_ids).await?,
        new_authors: new_authors(pool, viewer.id, &author_ids).await?,
        // The read ones are gone from `rows`, so the rest are merely seen.
        seen: served.into_keys().collect(),
    };
    let mut candidates: Vec<Candidate> =
        rows.into_iter().map(|row| signals.candidate(row)).collect();
    for kind in [EmbeddingKind::Text, EmbeddingKind::Image] {
        similarity::attach(pool, viewer.id, kind, &mut candidates).await?;
    }
    Ok(candidates)
}

/// The languages the pool keeps for `viewer`, `None` when their filter is off.
async fn kept_languages(pool: &PgPool, viewer: &User) -> AppResult<Option<Vec<String>>> {
    let prefs = connected_preferences::get(pool, viewer.id).await?;
    let languages: Option<Vec<String>> = prefs
        .language_filter
        .then(|| effective_languages(&prefs, viewer));
    let kept = languages
        .as_ref()
        .map_or_else(|| "filter off".to_owned(), |list| list.len().to_string());
    debug!(languages = %kept, "connected language filter");
    Ok(languages)
}

/// The visible posts among the `hot` hottest and the `followed` newest followed ones.
///
/// `languages` keeps only posts in those languages (or in none); `None` keeps all.
async fn pool_rows(
    pool: &PgPool,
    viewer_id: Uuid,
    hot: i64,
    followed: i64,
    languages: Option<&[String]>,
) -> AppResult<Vec<PoolRow>> {
    let rows = sqlx::query_as::<_, PoolRow>(POOL_SQL)
        .bind(viewer_id)
        .bind(hot)
        .bind(followed)
        .bind(languages)
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

/// Whether the viewer read each post they were served lately, by post.
async fn served_posts(
    pool: &PgPool,
    viewer_id: Uuid,
    status_ids: &[Uuid],
) -> AppResult<HashMap<Uuid, bool>> {
    let rows: Vec<(Uuid, bool)> = sqlx::query_as(SEEN_SQL)
        .bind(viewer_id)
        .bind(status_ids)
        .bind(READ_DWELL_MS)
        .bind(SEEN_WINDOW_HOURS)
        .fetch_all(pool)
        .await?;
    Ok(rows.into_iter().collect())
}

/// The viewer's affinity points by author.
async fn author_affinity(
    pool: &PgPool,
    viewer_id: Uuid,
    author_ids: &[Uuid],
) -> AppResult<HashMap<Uuid, f64>> {
    let rows: Vec<(Uuid, f64)> = sqlx::query_as(AFFINITY_SQL)
        .bind(viewer_id)
        .bind(author_ids)
        .fetch_all(pool)
        .await?;
    Ok(rows.into_iter().collect())
}

/// The number of followed accounts that engaged, by post.
async fn social_proof(
    pool: &PgPool,
    viewer_id: Uuid,
    status_ids: &[Uuid],
) -> AppResult<HashMap<Uuid, i32>> {
    let rows: Vec<(Uuid, i32)> = sqlx::query_as(SOCIAL_PROOF_SQL)
        .bind(viewer_id)
        .bind(status_ids)
        .fetch_all(pool)
        .await?;
    Ok(rows.into_iter().collect())
}

/// The viewer's hashtag signal by post.
async fn tag_signals(
    pool: &PgPool,
    viewer_id: Uuid,
    status_ids: &[Uuid],
) -> AppResult<HashMap<Uuid, TagSignal>> {
    let rows: Vec<(Uuid, String, f64)> = sqlx::query_as(TAGS_SQL)
        .bind(viewer_id)
        .bind(status_ids)
        .bind(FOLLOWED_TAG_POINTS)
        .fetch_all(pool)
        .await?;
    let mut signals: HashMap<Uuid, TagSignal> = HashMap::new();
    for (status_id, name, points) in rows {
        signals.entry(status_id).or_default().add(name, points);
    }
    Ok(signals)
}

/// The authors the viewer follows.
async fn followed_authors(
    pool: &PgPool,
    viewer_id: Uuid,
    author_ids: &[Uuid],
) -> AppResult<HashSet<Uuid>> {
    let ids: Vec<Uuid> = sqlx::query_scalar(FOLLOWED_SQL)
        .bind(viewer_id)
        .bind(author_ids)
        .fetch_all(pool)
        .await?;
    Ok(ids.into_iter().collect())
}

/// The authors followed by someone the viewer follows.
async fn two_hop_authors(
    pool: &PgPool,
    viewer_id: Uuid,
    author_ids: &[Uuid],
) -> AppResult<HashSet<Uuid>> {
    let ids: Vec<Uuid> = sqlx::query_scalar(TWO_HOP_SQL)
        .bind(viewer_id)
        .bind(author_ids)
        .fetch_all(pool)
        .await?;
    Ok(ids.into_iter().collect())
}

/// The authors with fewer than [`NEW_AUTHOR_FOLLOWERS`] followers.
async fn new_authors(
    pool: &PgPool,
    viewer_id: Uuid,
    author_ids: &[Uuid],
) -> AppResult<HashSet<Uuid>> {
    let ids: Vec<Uuid> = sqlx::query_scalar(NEW_AUTHORS_SQL)
        .bind(viewer_id)
        .bind(author_ids)
        .bind(NEW_AUTHOR_FOLLOWERS)
        .fetch_all(pool)
        .await?;
    Ok(ids.into_iter().collect())
}

#[cfg(test)]
mod tests;

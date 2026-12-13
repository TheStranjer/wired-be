//! `GET /api/v1/trends/statuses` and `GET /api/v1/trends/tags`, ranked from
//! the [`post_rank`](crate::models::post_rank) table.
//!
//! Both read the posts of the last 48 hours. Statuses are ordered by their
//! memoized engagement (plus any peer boost) divided by an age decay; tags
//! by how many distinct authors used them, then by engagement. `/api/v1/trends`
//! is Mastodon's older spelling of the tag listing. Authentication is optional.
//! Trending links are not computed: [`crate::api::tags`] answers them empty.
//!
//! Both page by `offset` and `limit`. The `Link` header follows the ranked
//! rows read, so a status the viewer may not see or has filtered away never
//! moves a cursor.

use std::collections::HashMap;

use axum::{
    Json, Router,
    extract::{OriginalUri, State},
    http::HeaderMap,
    routing::get,
};
use sqlx::PgPool;
use uuid::Uuid;

use crate::{
    api::{
        helpers::{QueryPairs, retain_open_to_viewer},
        tags::render_tag,
    },
    auth::MaybeAuthUser,
    entities::{status::Status as StatusEntity, tag::Tag},
    error::{AppError, AppResult},
    models::{hashtag, hashtag_follow, status, status_visibility::filter_visible},
    oauth::scopes::{READ, READ_STATUSES},
    pagination::set_link_header,
    services::{
        filter::{self, FilterContext},
        render_status::{ViewerMode, render_statuses},
        runtime_config::connected_settings,
    },
    state::AppState,
};

/// The ids of one page of trending statuses, best first (`$1` offset, `$2` limit).
const STATUSES_SQL: &str = "SELECT r.status_id
  FROM post_rank_base r
  JOIN statuses s ON s.id = r.status_id AND s.deleted_at IS NULL
  JOIN users u ON u.id = r.author_id AND u.is_active
 WHERE r.posted_at > now() - interval '48 hours'
   AND r.base + r.peer_boost * 10 > 0
   AND NOT EXISTS (SELECT 1 FROM instance_policy_domains p
                    WHERE p.domain = r.domain AND p.action = 'reject')
 ORDER BY (r.base + r.peer_boost * 10)
          / power(EXTRACT(EPOCH FROM now() - r.posted_at) / 3600 + 2, 1.5) DESC,
          r.status_id
OFFSET $1 LIMIT $2";

/// The ids of one page of trending hashtags, best first (`$1` offset, `$2` limit).
const TAGS_SQL: &str = "SELECT sh.hashtag_id
  FROM status_hashtags sh
  JOIN post_rank_base r ON r.status_id = sh.status_id
 WHERE r.posted_at > now() - interval '48 hours'
 GROUP BY sh.hashtag_id
 ORDER BY count(DISTINCT r.author_id) DESC, sum(r.base) DESC, sh.hashtag_id
OFFSET $1 LIMIT $2";

/// The rows of the hashtags [`TAGS_SQL`] ranked, in no particular order.
const TAGS_BY_ID_SQL: &str = "SELECT * FROM hashtags WHERE id = ANY($1)";

/// The page sizes of the status listing.
const STATUSES_SIZES: Sizes = Sizes {
    default: 20,
    max: 40,
};

/// The page sizes of the tag listing.
const TAGS_SIZES: Sizes = Sizes {
    default: 10,
    max: 20,
};

/// How large one listing's pages are.
#[derive(Clone, Copy, Debug)]
struct Sizes {
    /// The page size of a request that names none.
    default: i64,
    /// The largest page size; a larger `limit` falls to it.
    max: i64,
}

/// The requested window of a ranking: what both statements bind.
#[derive(Clone, Copy, Debug)]
struct Page {
    /// How many ranked rows to skip.
    offset: i64,
    /// How many rows to answer at most.
    limit: i64,
}

impl Page {
    /// Reads `offset` and `limit` out of a raw query string, `limit` clamped to `sizes`.
    ///
    /// # Errors
    ///
    /// [`AppError::Unprocessable`] from [`whole_number`].
    fn from_query(query: Option<&str>, sizes: Sizes) -> AppResult<Self> {
        let pairs = QueryPairs::parse(query);
        let limit = whole_number(&pairs, "limit")?.unwrap_or(sizes.default);
        let offset = whole_number(&pairs, "offset")?.unwrap_or(0);
        Ok(Self {
            offset,
            limit: limit.clamp(1, sizes.max),
        })
    }

    /// Reads this window of the ids `sql` ranks.
    ///
    /// # Errors
    ///
    /// Any database failure arrives through `?` as [`AppError::Database`].
    async fn ids(self, pool: &PgPool, sql: &'static str) -> AppResult<Vec<Uuid>> {
        let ids = sqlx::query_scalar::<_, Uuid>(sql)
            .bind(self.offset)
            .bind(self.limit)
            .fetch_all(pool)
            .await?;
        Ok(ids)
    }

    /// The `Link` header of this window, `found` being how many rows it held.
    ///
    /// A full window links to the `next` one, and any window past the start
    /// links back to the `prev` one.
    ///
    /// # Errors
    ///
    /// [`AppError::Internal`] from [`set_link_header`].
    fn headers(self, base_url: &str, path: &str, found: usize) -> AppResult<HeaderMap> {
        let limit = self.limit;
        let target = |offset: i64, rel: &str| {
            format!("<{base_url}{path}?offset={offset}&limit={limit}>; rel=\"{rel}\"")
        };
        let mut links = Vec::new();
        if usize::try_from(limit).is_ok_and(|full| full == found) {
            links.push(target(self.offset.saturating_add(limit), "next"));
        }
        if self.offset > 0 {
            links.push(target(self.offset.saturating_sub(limit).max(0), "prev"));
        }
        let link = (!links.is_empty()).then(|| links.join(", "));
        let mut headers = HeaderMap::new();
        set_link_header(&mut headers, link.as_deref())?;
        Ok(headers)
    }
}

/// One numeric query parameter, `None` when it is absent or empty.
///
/// # Errors
///
/// [`AppError::Unprocessable`] naming the parameter when it is not a whole
/// number.
fn whole_number(pairs: &QueryPairs, name: &str) -> AppResult<Option<i64>> {
    let Some(text) = pairs.value(name) else {
        return Ok(None);
    };
    let value = text
        .parse::<u64>()
        .map_err(|_err| AppError::Unprocessable(format!("{name} must be a whole number")))?;
    Ok(Some(i64::try_from(value).unwrap_or(i64::MAX)))
}

/// `rows` in the order of `ids`, `id_of` naming each row's id.
fn in_ranked_order<T, F: Fn(&T) -> Uuid>(ids: &[Uuid], rows: Vec<T>, id_of: F) -> Vec<T> {
    let mut by_id: HashMap<Uuid, T> = rows.into_iter().map(|row| (id_of(&row), row)).collect();
    ids.iter().filter_map(|id| by_id.remove(id)).collect()
}

/// The trends routes.
pub(super) fn router() -> Router<AppState> {
    Router::new()
        .route("/trends", get(trending_tags))
        .route("/trends/tags", get(trending_tags))
        .route("/trends/statuses", get(trending_statuses))
}

/// `GET /api/v1/trends/statuses` — trending public posts, Mastodon's Status shape.
///
/// An anonymous reader also loses what `RESTRICT_UNAUTHENTICATED` keeps from
/// them, as on every other anonymous status listing.
///
/// Answers an empty list while the Connected mode is off.
///
/// # Errors
///
/// [`AppError::Unauthorized`] for a presented token that does not resolve;
/// [`AppError::Forbidden`] for a user token without `read:statuses`;
/// [`AppError::Unprocessable`] for a `limit` or `offset` that is not a whole
/// number. Any database failure arrives as [`AppError::Database`].
async fn trending_statuses(
    State(state): State<AppState>,
    auth: MaybeAuthUser,
    OriginalUri(uri): OriginalUri,
) -> AppResult<(HeaderMap, Json<Vec<StatusEntity>>)> {
    auth.require_user_scope(READ_STATUSES)?;
    if !connected_settings(&state.db).await?.mode.is_on() {
        return Ok((HeaderMap::new(), Json(Vec::new())));
    }
    let page = Page::from_query(uri.query(), STATUSES_SIZES)?;
    let ids = page.ids(&state.db, STATUSES_SQL).await?;
    let headers = page.headers(&state.config.base_url, uri.path(), ids.len())?;
    let viewer = auth.0.as_ref();
    let rows = status::get_many(&state.db, &ids).await?;
    let ranked = in_ranked_order(&ids, rows, |row| row.id);
    let visible = filter_visible(&state.db, ranked, viewer).await?;
    let open = retain_open_to_viewer(&state, viewer, visible).await?;
    let rendered = render_statuses(&state, ViewerMode::User(viewer), &open).await?;
    let statuses = filter::apply_active(&state, viewer, rendered, FilterContext::Public).await?;
    Ok((headers, Json(statuses)))
}

/// `GET /api/v1/trends/tags` (and `/api/v1/trends`) — trending hashtags, Mastodon's Tag shape.
///
/// Each tag carries its seven-day `history`, and `following` when the request
/// was made by a user.
///
/// Answers an empty list while the Connected mode is off.
///
/// # Errors
///
/// [`AppError::Unauthorized`] for a presented token that does not resolve;
/// [`AppError::Forbidden`] for a user token without `read`;
/// [`AppError::Unprocessable`] for a `limit` or `offset` that is not a whole
/// number. Any database failure arrives as [`AppError::Database`].
async fn trending_tags(
    State(state): State<AppState>,
    auth: MaybeAuthUser,
    OriginalUri(uri): OriginalUri,
) -> AppResult<(HeaderMap, Json<Vec<Tag>>)> {
    auth.require_user_scope(READ)?;
    if !connected_settings(&state.db).await?.mode.is_on() {
        return Ok((HeaderMap::new(), Json(Vec::new())));
    }
    let page = Page::from_query(uri.query(), TAGS_SIZES)?;
    let ids = page.ids(&state.db, TAGS_SQL).await?;
    let headers = page.headers(&state.config.base_url, uri.path(), ids.len())?;
    let rows = sqlx::query_as::<_, hashtag::Hashtag>(TAGS_BY_ID_SQL)
        .bind(&ids)
        .fetch_all(&state.db)
        .await?;
    let mut tags = Vec::with_capacity(rows.len());
    for tag in in_ranked_order(&ids, rows, |row| row.id) {
        let following = match &auth.0 {
            Some(viewer) => Some(hashtag_follow::is_following(&state.db, viewer.id, tag.id).await?),
            None => None,
        };
        tags.push(render_tag(&state, &tag, following, None).await?);
    }
    Ok((headers, Json(tags)))
}

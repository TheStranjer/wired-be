//! The ranked feed itself (`/wired/timelines/connected`).
//!
//! A request without `page` ranks now and stores the result; one with `page`
//! reads that stored ranking, so later pages neither repeat nor skip posts.

use std::collections::{HashMap, HashSet};

use axum::{
    Json,
    extract::{OriginalUri, State},
    http::HeaderMap,
};
use sqlx::PgPool;
use tracing::debug;
use uuid::Uuid;

use crate::{
    api::helpers::QueryPairs,
    auth::AuthUser,
    entities::status::{ConnectedMeta, Reason, Status as StatusEntity, StatusWired},
    error::{AppError, AppResult},
    models::{
        connected_preferences::{self, Consent},
        connected_served, status, status_visibility,
        user::User,
    },
    oauth::scopes::READ_STATUSES,
    pagination::set_link_header,
    services::{
        connected::{
            score::Ranked,
            timeline::{self, Snapshot},
        },
        filter::{self, FilterContext},
        render_status::{ViewerMode, render_statuses},
        runtime_config::connected_settings,
    },
    state::AppState,
    util::id::parse_id,
};

/// Posts a page holds when the request does not say.
const DEFAULT_LIMIT: usize = 20;
/// Most posts one page holds.
const MAX_LIMIT: usize = 40;
/// 422 body for a `page` that is no token.
const PAGE_NOT_A_TOKEN: &str = "page must be a snapshot token";
/// 410 body for a snapshot that cannot be read any more, or never could.
const SNAPSHOT_EXPIRED: &str = "snapshot expired";

/// What one request for the feed asks.
#[derive(Clone, Copy, Debug)]
struct PageRequest {
    /// The stored ranking to read; `None` ranks now.
    token: Option<Uuid>,
    /// Ranked posts before this page.
    offset: usize,
    /// Most posts this page holds.
    limit: usize,
}

impl PageRequest {
    /// Reads `limit`, `page` and `offset` out of a raw query string.
    ///
    /// # Errors
    ///
    /// [`AppError::Unprocessable`] for a malformed one.
    fn parse(query: Option<&str>) -> AppResult<Self> {
        let pairs = QueryPairs::parse(query);
        let limit = whole_number(&pairs, "limit")?
            .unwrap_or(DEFAULT_LIMIT)
            .clamp(1, MAX_LIMIT);
        let token = pairs
            .value("page")
            .map(|text| {
                parse_id(&text).ok_or_else(|| AppError::Unprocessable(PAGE_NOT_A_TOKEN.to_owned()))
            })
            .transpose()?;
        let offset = whole_number(&pairs, "offset")?.unwrap_or_default();
        Ok(Self {
            token,
            offset,
            limit,
        })
    }
}

/// The number the parameter `name` carries, if it is there.
///
/// # Errors
///
/// [`AppError::Unprocessable`] when it is not a whole number.
fn whole_number(pairs: &QueryPairs, name: &str) -> AppResult<Option<usize>> {
    pairs
        .value(name)
        .map(|text| {
            text.parse::<usize>()
                .map_err(|_err| AppError::Unprocessable(format!("{name} must be a whole number")))
        })
        .transpose()
}

/// The ranking `token` names, or a new one without a token.
///
/// # Errors
///
/// [`AppError::GoneMessage`] when the token names no live snapshot of `viewer`.
async fn snapshot_for(state: &AppState, viewer: &User, token: Option<Uuid>) -> AppResult<Snapshot> {
    let Some(token) = token else {
        return timeline::build(state, viewer).await;
    };
    timeline::load(&state.db, viewer.id, token)
        .await?
        .ok_or_else(|| AppError::GoneMessage(SNAPSHOT_EXPIRED.to_owned()))
}

/// The entities of `page` the viewer may still see, in ranked order.
async fn render_page(
    state: &AppState,
    viewer: &User,
    page: &[Ranked],
) -> AppResult<Vec<StatusEntity>> {
    let ids: Vec<Uuid> = page.iter().map(|post| post.status_id).collect();
    let mut found: HashMap<Uuid, _> = status::get_many(&state.db, &ids)
        .await?
        .into_iter()
        .map(|row| (row.id, row))
        .collect();
    // `get_many` answers in id order; the page is read back in ranked order.
    let rows = ids.iter().filter_map(|id| found.remove(id)).collect();
    let rows = status_visibility::filter_visible(&state.db, rows, Some(viewer)).await?;
    let rendered = render_statuses(state, ViewerMode::User(Some(viewer)), &rows).await?;
    filter::apply_active(state, Some(viewer), rendered, FilterContext::Home).await
}

/// Gives every entity the `wired` block with its reasons from `page`.
fn attach_reasons(entities: &mut [StatusEntity], page: &[Ranked]) {
    let mut reasons: HashMap<Uuid, Vec<Reason>> = page
        .iter()
        .map(|post| (post.status_id, post.reasons.clone()))
        .collect();
    for entity in entities {
        let own = parse_id(&entity.id).and_then(|id| reasons.remove(&id));
        entity.wired = Some(StatusWired {
            connected: ConnectedMeta {
                reasons: own.unwrap_or_default(),
            },
        });
    }
}

/// Logs the posts of `page` that `entities` actually served to `viewer_id`.
///
/// A post the viewer may no longer see, or that a filter hides, was never
/// shown, so it is no example.
///
/// # Errors
///
/// Those of [`connected_served::record_page`].
async fn log_served(
    pool: &PgPool,
    viewer_id: Uuid,
    page: &[Ranked],
    entities: &[StatusEntity],
) -> AppResult<()> {
    let shown: HashSet<Uuid> = entities
        .iter()
        .filter_map(|entity| parse_id(&entity.id))
        .collect();
    let served: Vec<Ranked> = page
        .iter()
        .filter(|post| shown.contains(&post.status_id))
        .cloned()
        .collect();
    let logged = connected_served::record_page(pool, viewer_id, &served).await?;
    debug!(viewer = %viewer_id, logged, "connected served posts logged");
    Ok(())
}

/// `GET /api/v1/wired/timelines/connected` — the ranked feed, one page of its snapshot.
///
/// The `Link` header has only a `next`, while ranked posts remain.
///
/// Answers an empty list while the Connected mode is off, and to a viewer who
/// opted out of Connected. What it serves a viewer in the learning tier is
/// logged.
///
/// # Errors
///
/// [`AppError::Forbidden`] without `read:statuses`,
/// [`AppError::Unprocessable`] for a malformed parameter and
/// [`AppError::GoneMessage`] for a snapshot that cannot be read.
pub(super) async fn connected_timeline(
    State(state): State<AppState>,
    auth: AuthUser,
    OriginalUri(uri): OriginalUri,
) -> AppResult<(HeaderMap, Json<Vec<StatusEntity>>)> {
    auth.require(READ_STATUSES)?;
    let consent = connected_preferences::get(&state.db, auth.0.id)
        .await?
        .consent;
    if !connected_settings(&state.db).await?.mode.is_on() || consent == Some(Consent::Off) {
        return Ok((HeaderMap::new(), Json(Vec::new())));
    }
    let request = PageRequest::parse(uri.query())?;
    let snapshot = snapshot_for(&state, &auth.0, request.token).await?;
    let end = request
        .offset
        .saturating_add(request.limit)
        .min(snapshot.ranked.len());
    let page = snapshot.ranked.get(request.offset..end).unwrap_or_default();
    let mut entities = render_page(&state, &auth.0, page).await?;
    attach_reasons(&mut entities, page);
    if consent == Some(Consent::Learning) {
        log_served(&state.db, auth.0.id, page, &entities).await?;
    }
    let link = (end < snapshot.ranked.len()).then(|| {
        format!(
            "<{}/api/v1/wired/timelines/connected?page={}&offset={end}&limit={}>; rel=\"next\"",
            state.config.base_url, snapshot.token, request.limit
        )
    });
    let mut headers = HeaderMap::new();
    set_link_header(&mut headers, link.as_deref())?;
    Ok((headers, Json(entities)))
}

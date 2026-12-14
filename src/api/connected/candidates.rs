//! The batch a reader ranks on their device
//! (`/wired/timelines/connected/candidates`).
//!
//! It is the server's own ranking with each post's features. Nothing about the
//! request is stored or logged as served.

use axum::{Json, extract::State};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use tracing::debug;

use crate::{
    auth::AuthUser,
    entities::status::Reason,
    error::{AppError, AppResult},
    extract::{ApiParams, flex},
    models::{
        connected_preferences::{self, Consent},
        connected_weights,
        user::User,
    },
    oauth::scopes::READ_STATUSES,
    services::{
        connected::{
            candidates,
            features::{FEATURE_COUNT, FEATURE_NAMES, Features, SCHEMA_VERSION},
            score::{self, Ranked},
        },
        runtime_config::connected_settings,
    },
    state::AppState,
};

/// Posts a batch holds when the request does not say.
const DEFAULT_LIMIT: i64 = 500;
/// Most posts one batch holds.
const MAX_LIMIT: i64 = 1000;
/// 422 body for a `limit` out of range.
const BAD_LIMIT: &str = "limit must be between 1 and 1000";
/// 403 body for a reader who does not rank on their device.
const NOT_DEVICE: &str = "candidates are only served to readers who rank on their device";

/// The query of a request for candidates.
#[derive(Debug, Deserialize)]
pub(super) struct CandidatesQuery {
    /// The most posts wanted.
    #[serde(default, deserialize_with = "flex::opt_i64")]
    limit: Option<i64>,
}

impl CandidatesQuery {
    /// The batch size asked for.
    ///
    /// # Errors
    ///
    /// [`AppError::Unprocessable`] outside 1 to [`MAX_LIMIT`].
    fn limit(&self) -> AppResult<usize> {
        let limit = self.limit.unwrap_or(DEFAULT_LIMIT);
        usize::try_from(limit)
            .ok()
            .filter(|_| (1..=MAX_LIMIT).contains(&limit))
            .ok_or_else(|| AppError::Unprocessable(BAD_LIMIT.to_owned()))
    }
}

/// The answer: the batch and the layout of its feature vectors.
#[derive(Debug, Serialize)]
pub(super) struct CandidatesEntity {
    /// The version of the vectors' layout.
    schema: i32,
    /// The features' names, in vector order.
    feature_names: [&'static str; FEATURE_COUNT],
    /// The posts in the server's ranked order.
    candidates: Vec<CandidateEntity>,
}

/// One post of the batch.
#[derive(Debug, Serialize)]
struct CandidateEntity {
    /// The status id.
    id: String,
    /// Its features, in `feature_names` order.
    features: Features,
    /// Its hand-weighted score before author diversity.
    server_score: f64,
    /// Whether it filled an exploration slot.
    exploration: bool,
    /// Why it is in the feed, strongest first.
    reasons: Vec<Reason>,
}

impl From<Ranked> for CandidateEntity {
    fn from(post: Ranked) -> Self {
        Self {
            id: post.status_id.to_string(),
            features: post.features,
            server_score: post.score,
            exploration: post.is_exploration,
            reasons: post.reasons,
        }
    }
}

/// `GET /api/v1/wired/timelines/connected/candidates` — the posts to rank on the device.
///
/// Ordered by the hand weights and the reader's sliders, never by a learned
/// model. Answers an empty batch while the Connected mode is off.
///
/// # Errors
///
/// [`AppError::Forbidden`] without `read:statuses` or when the reader's consent
/// is not `device`, and [`AppError::Unprocessable`] for a bad `limit`.
pub(super) async fn connected_candidates(
    State(state): State<AppState>,
    auth: AuthUser,
    ApiParams(query): ApiParams<CandidatesQuery>,
) -> AppResult<Json<CandidatesEntity>> {
    auth.require(READ_STATUSES)?;
    let limit = query.limit()?;
    let ranked = if connected_settings(&state.db).await?.mode.is_on() {
        ranked_for(&state, &auth.0, limit).await?
    } else {
        Vec::new()
    };
    debug!(
        viewer = %auth.0.id,
        limit,
        returned = ranked.len(),
        "candidates served"
    );
    Ok(Json(CandidatesEntity {
        schema: SCHEMA_VERSION,
        feature_names: FEATURE_NAMES,
        candidates: ranked.into_iter().map(CandidateEntity::from).collect(),
    }))
}

/// The best `limit` posts for `viewer`, who must rank on their device.
///
/// # Errors
///
/// [`AppError::Forbidden`] when the viewer's consent is not `device`.
async fn ranked_for(state: &AppState, viewer: &User, limit: usize) -> AppResult<Vec<Ranked>> {
    let consent = connected_preferences::get(&state.db, viewer.id)
        .await?
        .consent;
    if consent != Some(Consent::Device) {
        return Err(AppError::Forbidden(NOT_DEVICE.to_owned()));
    }
    let weights = connected_weights::get(&state.db, viewer.id).await?;
    let gathered = candidates::load(&state.db, viewer).await?;
    Ok(score::rank(&gathered, &weights, Utc::now(), limit, None))
}

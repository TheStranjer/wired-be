//! Reports of dwell time and opens on served posts
//! (`/wired/timelines/connected/impressions`).

use axum::{Json, extract::State};
use serde::{Deserialize, Serialize};
use tracing::debug;
use uuid::Uuid;

use crate::{
    auth::AuthUser,
    error::{AppError, AppResult},
    extract::{ApiBody, flex},
    models::{
        connected_preferences::{self, Consent},
        connected_served::{self, Impression, MAX_DWELL_MS},
    },
    oauth::scopes::WRITE_ACCOUNTS,
    state::AppState,
};

/// The most impressions one report holds.
const MAX_ITEMS: usize = 200;

/// The refusal of a reader outside the learning tier.
const NOT_LEARNING: &str = "impressions are only collected for readers who opted in to learning";

/// The refusal of an empty or oversized report.
const BAD_COUNT: &str = "impressions must hold 1 to 200 items";

/// The refusal of a dwell time that is negative or over an hour.
const BAD_DWELL: &str = "dwell_ms must be between 0 and 3600000";

/// The body: `{"impressions": [...]}`.
#[derive(Debug, Deserialize)]
pub(super) struct ImpressionsBody {
    /// What was seen.
    #[serde(default)]
    impressions: Vec<ImpressionItem>,
}

/// One reported impression.
#[derive(Debug, Deserialize)]
struct ImpressionItem {
    /// The post that was on screen.
    status_id: Uuid,
    /// How long it stayed at least half visible, in milliseconds.
    #[serde(deserialize_with = "flex::i64")]
    dwell_ms: i64,
    /// Whether the reader opened its thread.
    #[serde(default, deserialize_with = "flex::opt_bool")]
    opened_thread: Option<bool>,
    /// Whether the reader opened its media.
    #[serde(default, deserialize_with = "flex::opt_bool")]
    opened_media: Option<bool>,
    /// Whether the reader opened its author's profile.
    #[serde(default, deserialize_with = "flex::opt_bool")]
    opened_profile: Option<bool>,
    /// Whether the reader opened a link in it.
    #[serde(default, deserialize_with = "flex::opt_bool")]
    opened_link: Option<bool>,
}

/// The answer to a report.
#[derive(Debug, Serialize)]
pub(super) struct Accepted {
    /// The items that matched a post recently served to the caller.
    accepted: u64,
}

/// `POST /api/v1/wired/timelines/connected/impressions` — fills in dwell and opens.
///
/// An item naming a post not served to the caller in the last 48 hours is
/// ignored. While the Connected mode is off nothing is accepted.
///
/// # Errors
///
/// [`AppError::Forbidden`] without `write:accounts` or outside the learning
/// tier, and [`AppError::Unprocessable`] for an invalid report.
pub(super) async fn report(
    State(state): State<AppState>,
    auth: AuthUser,
    ApiBody(body): ApiBody<ImpressionsBody>,
) -> AppResult<Json<Accepted>> {
    auth.require(WRITE_ACCOUNTS)?;
    let viewer = auth.0.id;
    let prefs = connected_preferences::get(&state.db, viewer).await?;
    if prefs.consent != Some(Consent::Learning) {
        return Err(AppError::Forbidden(NOT_LEARNING.to_owned()));
    }
    let impressions = checked(&body.impressions)?;
    let accepted = connected_served::report(&state.db, viewer, &impressions).await?;
    let items = impressions.len();
    debug!(%viewer, items, accepted, "impressions");
    Ok(Json(Accepted { accepted }))
}

/// `items` as the model takes them, or the 422 of the first invalid value.
fn checked(items: &[ImpressionItem]) -> AppResult<Vec<Impression>> {
    if !(1..=MAX_ITEMS).contains(&items.len()) {
        return Err(AppError::Unprocessable(BAD_COUNT.to_owned()));
    }
    items.iter().map(impression).collect()
}

/// `item` with its dwell time checked and its missing opens read as `false`.
fn impression(item: &ImpressionItem) -> AppResult<Impression> {
    let dwell_ms = i32::try_from(item.dwell_ms)
        .ok()
        .filter(|dwell| (0..=MAX_DWELL_MS).contains(dwell))
        .ok_or_else(|| AppError::Unprocessable(BAD_DWELL.to_owned()))?;
    Ok(Impression {
        status_id: item.status_id,
        dwell_ms,
        opened: [
            item.opened_thread,
            item.opened_media,
            item.opened_profile,
            item.opened_link,
        ]
        .map(|opened| opened.unwrap_or(false)),
    })
}

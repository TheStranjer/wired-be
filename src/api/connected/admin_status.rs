//! `GET /api/v1/wired/admin/connected`: whether Connected and its embedding
//! models work, for the admin pages.

use std::path::Path;

use axum::{Json, extract::State};
use chrono::SecondsFormat;
use serde::Serialize;
use sqlx::PgPool;

use crate::{
    auth::admin::AdminUser,
    error::AppResult,
    models::{
        embedding_run::{self, EmbeddingRun},
        status_embedding::{self, EmbeddingKind},
    },
    services::runtime_config::connected_settings,
    state::AppState,
};

/// The endpoint class of [`AdminUser::require`].
const CLASS_READ: &str = "read";
/// The admin scope area, that of the config entry which switches Connected.
const AREA_CONFIG: &str = "config";

/// The whole answer: the mode and each embedding kind.
#[derive(Debug, Serialize)]
pub(super) struct AdminConnectedEntity {
    /// `"off"`, `"passive"` or `"crawl"`.
    mode: &'static str,
    /// The text embeddings.
    text: EmbeddingStatus,
    /// The image embeddings.
    image: EmbeddingStatus,
}

/// How one embedding kind is doing.
#[derive(Debug, Serialize)]
struct EmbeddingStatus {
    /// Whether the model directory is set.
    configured: bool,
    /// Whether the runtime switch is on.
    enabled: bool,
    /// The model of the newest vector, `null` when there is none.
    model: Option<String>,
    /// How many vectors that model made.
    embedded: i64,
    /// The job's last run, `null` when it never ran.
    last_run: Option<RunEntity>,
}

/// One embedding job run.
#[derive(Debug, Serialize)]
struct RunEntity {
    /// When the run finished, RFC 3339 in UTC.
    ran_at: String,
    /// The vectors the run stored.
    embedded: i32,
    /// How long the run took, in milliseconds.
    millis: i64,
    /// Peak resident memory in KiB, `null` when unknown.
    peak_rss_kb: Option<i64>,
    /// Why the run failed, `null` when it did not.
    error: Option<String>,
}

impl From<EmbeddingRun> for RunEntity {
    fn from(run: EmbeddingRun) -> Self {
        Self {
            ran_at: run.ran_at.to_rfc3339_opts(SecondsFormat::Secs, true),
            embedded: run.embedded,
            millis: run.millis,
            peak_rss_kb: run.peak_rss_kb,
            error: run.error,
        }
    }
}

/// The status of `kind`, given its model directory and runtime switch.
async fn embedding_status(
    pool: &PgPool,
    kind: EmbeddingKind,
    model_dir: Option<&Path>,
    enabled: bool,
) -> AppResult<EmbeddingStatus> {
    let (model, embedded) = status_embedding::newest_model_count(pool, kind)
        .await?
        .map_or((None, 0), |(model, count)| (Some(model), count));
    let last_run = embedding_run::get(pool, kind.name())
        .await?
        .map(RunEntity::from);
    Ok(EmbeddingStatus {
        configured: model_dir.is_some(),
        enabled,
        model,
        embedded,
        last_run,
    })
}

/// `GET /api/v1/wired/admin/connected` — the Connected mode and embeddings.
///
/// # Errors
///
/// [`AppError::Unauthorized`](crate::error::AppError) /
/// [`AppError::Forbidden`](crate::error::AppError) from [`AdminUser`] and its
/// `admin:read` gate; [`AppError::Database`](crate::error::AppError) from the
/// reads.
pub(super) async fn show(
    State(state): State<AppState>,
    admin: AdminUser,
) -> AppResult<Json<AdminConnectedEntity>> {
    admin.require(CLASS_READ, AREA_CONFIG)?;
    let settings = connected_settings(&state.db).await?;
    let dirs = &state.config.embeddings;
    let text = embedding_status(
        &state.db,
        EmbeddingKind::Text,
        dirs.text_model_dir.as_deref(),
        settings.embeddings.text,
    )
    .await?;
    let image = embedding_status(
        &state.db,
        EmbeddingKind::Image,
        dirs.image_model_dir.as_deref(),
        settings.embeddings.image,
    )
    .await?;
    Ok(Json(AdminConnectedEntity {
        mode: settings.mode.name(),
        text,
        image,
    }))
}

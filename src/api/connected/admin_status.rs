//! `GET /api/v1/wired/admin/connected`: whether Connected, its embedding
//! models and its learned ranking work, and the follows it led to, for the
//! admin pages.

use std::path::Path;

use axum::{Json, extract::State};
use chrono::{DateTime, SecondsFormat, Utc};
use serde::Serialize;
use sqlx::PgPool;

use crate::{
    auth::admin::AdminUser,
    error::AppResult,
    models::{
        connected_discovery,
        connected_model::{self, TrainingRecord},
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

/// The whole answer: the mode, each embedding kind, learning and discovery.
#[derive(Debug, Serialize)]
pub(super) struct AdminConnectedEntity {
    /// `"off"`, `"passive"` or `"crawl"`.
    mode: &'static str,
    /// The text embeddings.
    text: EmbeddingStatus,
    /// The image embeddings.
    image: EmbeddingStatus,
    /// The learned ranking.
    learning: LearningStatus,
    /// The follows Connected led to.
    discovery: DiscoveryStatus,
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
            ran_at: rfc3339(run.ran_at),
            embedded: run.embedded,
            millis: run.millis,
            peak_rss_kb: run.peak_rss_kb,
            error: run.error,
        }
    }
}

/// How the learned ranking is doing.
#[derive(Debug, Serialize)]
struct LearningStatus {
    /// Whether the `learned_ranking` switch is on.
    enabled: bool,
    /// The model in force, `null` when there is none.
    active_model: Option<ModelEntity>,
    /// The newest training attempt, `null` when there was none.
    last_training: Option<TrainingEntity>,
}

/// What a training attempt measured.
#[derive(Debug, Serialize)]
struct ModelEntity {
    /// When the attempt finished, RFC 3339 in UTC.
    trained_at: String,
    /// The examples there were.
    rows: i32,
    /// The learned model's held-out AUC, `null` when it was not evaluated.
    auc_model: Option<f64>,
    /// The hand weights' held-out AUC, `null` when it was not evaluated.
    auc_baseline: Option<f64>,
}

impl From<TrainingRecord> for ModelEntity {
    fn from(record: TrainingRecord) -> Self {
        Self {
            trained_at: rfc3339(record.trained_at),
            rows: record.examples,
            auc_model: record.auc_model,
            auc_baseline: record.auc_baseline,
        }
    }
}

/// One training attempt and whether its model may rank.
#[derive(Debug, Serialize)]
struct TrainingEntity {
    /// What it measured.
    #[serde(flatten)]
    measured: ModelEntity,
    /// Whether the model may rank.
    activated: bool,
}

impl From<TrainingRecord> for TrainingEntity {
    fn from(record: TrainingRecord) -> Self {
        Self {
            activated: record.activated,
            measured: ModelEntity::from(record),
        }
    }
}

/// Whether Connected helps readers find accounts.
#[derive(Debug, Serialize)]
struct DiscoveryStatus {
    /// Follows of the last 30 days that started from Connected.
    follows_from_connected_30d: i64,
}

/// `time` the way this answer spells times.
fn rfc3339(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(SecondsFormat::Secs, true)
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

/// The status of the learned ranking, given its runtime switch.
async fn learning_status(pool: &PgPool, enabled: bool) -> AppResult<LearningStatus> {
    let active_model = connected_model::active(pool)
        .await?
        .map(|(_heads, record)| ModelEntity::from(record));
    let last_training = connected_model::latest(pool)
        .await?
        .map(TrainingEntity::from);
    Ok(LearningStatus {
        enabled,
        active_model,
        last_training,
    })
}

/// `GET /api/v1/wired/admin/connected` — the Connected status.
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
    let learning = learning_status(&state.db, settings.learned_ranking).await?;
    let follows_from_connected_30d = connected_discovery::count_recent(&state.db).await?;
    Ok(Json(AdminConnectedEntity {
        mode: settings.mode.name(),
        text,
        image,
        learning,
        discovery: DiscoveryStatus {
            follows_from_connected_30d,
        },
    }))
}

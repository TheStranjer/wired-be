//! The boot path: the embedded [`MIGRATOR`], [`run_migrations`] and the
//! [`serve`] entry point with its shutdown signal.
//!
//! [`serve`] starts the HTTP server, the [`Worker`] job runtime, the
//! periodic [`scheduler`] and the streaming listener, and builds the
//! router with [`app`]; the [`jobs`] submodule is the
//! handler registry it runs, re-exported here and at the crate root so
//! every existing `wired_be::` path keeps working.

pub mod jobs;

use std::{error::Error, net::SocketAddr, sync::Arc};

use sqlx::{PgPool, postgres::PgPoolOptions};
use tokio::net::TcpListener;
use tracing::{error, info};

use crate::{
    app,
    config::Config,
    favicon::Favicon,
    jobs::{Worker, scheduler},
    oauth::frontend_trust::trust_frontend_apps,
    services::{emoji_packs, instance_actor, runtime_config, vapid},
    state::AppState,
    streaming,
    util::shutdown::Shutdown,
};

pub use self::jobs::job_registry;

/// The migrations embedded from `migrations/`, applied by [`run_migrations`].
pub static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!();

/// Applies all pending migrations to the database behind `pool`.
///
/// # Errors
///
/// Returns a [`sqlx::migrate::MigrateError`] if any migration fails to run or
/// the migration bookkeeping table cannot be read or written.
pub async fn run_migrations(pool: &PgPool) -> Result<(), sqlx::migrate::MigrateError> {
    MIGRATOR.run(pool).await
}

/// Starts the HTTP server, the job worker, the periodic scheduler and
/// the streaming listener, and shuts everything down on ctrl-c or on a
/// graceful restart requested through the admin API.
///
/// Connects to PostgreSQL, applies [`MIGRATOR`], marks the existing
/// frontend-origin OAuth apps trusted
/// ([`trust_frontend_apps`]), syncs the emoji packs
/// (see [`crate::services::emoji_packs`]), provisions the instance actor
/// (see [`crate::services::instance_actor`]) and the VAPID key pair (see
/// [`crate::services::vapid`]), binds
/// [`config.bind_addr`](Config::bind_addr), and runs [`app`] together with a
/// [`Worker`] over [`config`](Config::job_queues)
/// ([`Config::job_concurrency`] slots at once) until the process is
/// interrupted. Job handlers are bound in the
/// [`JobRegistry`](crate::jobs::JobRegistry) this builds:
/// today the federation delivery job
/// ([`delivery::KIND_DELIVER`](crate::federation::delivery::KIND_DELIVER)), the
/// streaming reference-table sweep
/// ([`KIND_CLEANUP`](streaming::hub::KIND_CLEANUP)), the mailer job
/// ([`mailer::KIND_SEND`](crate::mailer::KIND_SEND)), the expired-mute sweep
/// ([`mutes::KIND_EXPIRE`](crate::jobs::mutes::KIND_EXPIRE)), the expired
/// idempotency-key sweep
/// ([`idempotency::KIND_CLEANUP`](crate::jobs::idempotency::KIND_CLEANUP)), the
/// user-import jobs ([`imports::KIND_FOLLOWS`](crate::jobs::imports::KIND_FOLLOWS),
/// [`imports::KIND_BLOCKS`](crate::jobs::imports::KIND_BLOCKS) and
/// [`imports::KIND_MUTES`](crate::jobs::imports::KIND_MUTES)), the account
/// deletion jobs ([`deletion::KIND_DELETE`](crate::jobs::deletion::KIND_DELETE)
/// and the remote mirror's
/// [`KIND_DELETE_REMOTE`](crate::jobs::deletion::KIND_DELETE_REMOTE)), the
/// account backup jobs — the archive run of a request
/// ([`backups.run`](crate::api::backups::KIND_RUN),
/// [`jobs::backups::handle_run`](crate::jobs::backups::handle_run))
/// and its daily expiry sweep
/// ([`backups.purge`](crate::jobs::backups::KIND_PURGE)) —,
/// the Web Push delivery job
/// ([`web_push::KIND_DELIVER`](crate::jobs::web_push::KIND_DELIVER)), the poll-end
/// notification sweep ([`KIND_END_NOTIFY`](crate::jobs::polls::KIND_END_NOTIFY))
/// and the
/// federation intake pair — the incoming-activity dispatcher
/// ([`dispatch::KIND_INCOMING`](crate::federation::dispatch::KIND_INCOMING)) and
/// its daily received-activity ledger prune
/// ([`KIND_CLEANUP_RECEIVED`](crate::federation::dispatch::KIND_CLEANUP_RECEIVED))
/// , the fetched-thread backfill
/// ([`KIND_BACKFILL`](crate::federation::fetch_object::KIND_BACKFILL))
/// — and the outgoing fan-out publisher
/// ([`publisher::KIND_PUBLISH`](crate::federation::publisher::KIND_PUBLISH)), so
/// the worker idles, sweeps, delivers, sends, pushes, processes received
/// activities and fans out outgoing ones. The state's mail transport comes from
/// [`mailer::transport_from_config`](crate::mailer::transport_from_config): the SMTP relay when `SMTP_HOST` is
/// set, the disabled stand-in while it is not. Alongside it, a spawned
/// [`scheduler::run`] task enqueues the [`scheduler::periodic_jobs`]
/// recurring jobs, and a spawned
/// [`run_pg_listener`](streaming::hub::run_pg_listener) task mirrors the
/// other instances' [`Hub`](streaming::hub::Hub) events onto this
/// process' streaming bus,
/// honoring the same shutdown signal as the other tasks.
///
/// # Errors
///
/// Returns the favicon (`FAVICON_PATH`), connection, migration, emoji-sync,
/// instance-actor, VAPID key or bind failure that stopped startup.
pub async fn serve(config: Config) -> Result<(), Box<dyn Error + Send + Sync>> {
    let favicon = Favicon::load(&config).await?;
    let db = PgPoolOptions::new().connect(&config.database_url).await?;
    run_migrations(&db).await?;
    info!("database migrations applied");
    let config = Arc::new(config);
    let trusted_apps = trust_frontend_apps(&db, &config.frontend_base_url).await?;
    info!(trusted_apps, "frontend-origin OAuth apps marked trusted");
    let emoji_count =
        emoji_packs::sync_custom_emojis(&db, &config.base_url, &config.emoji_dir).await?;
    info!(emoji_count, "emoji packs synced into custom_emojis");
    let fetch_actor = instance_actor::ensure_instance_actor(&db, &config).await?;
    info!(ap_id = %fetch_actor.ap_id, "instance actor ready");
    let vapid_public = vapid::ensure_instance_keypair(&db, &config).await?;
    info!(vapid_public_key = %vapid_public, "VAPID key pair ready");
    let state = AppState {
        favicon: Arc::new(favicon),
        ..AppState::new(db, Arc::clone(&config))
    };
    let shutdown = Shutdown::default();
    #[cfg(feature = "matrix")]
    let state = with_matrix(state, &shutdown).await?;
    #[cfg(feature = "matrix")]
    crate::matrix::federation::sender::resume_pending(&state).await;
    #[cfg(feature = "matrix")]
    crate::matrix::appservice::send::resume_pending(&state).await;
    let listener = TcpListener::bind(state.config.bind_addr).await?;
    info!(addr = %state.config.bind_addr, "listening");
    let registry = Arc::new(job_registry(&state.config));
    // A job kind no enabled protocol handles (a disabled protocol's sweep) is
    // not scheduled, so the worker never claims a row it would discard.
    let periodic = scheduler::periodic_jobs()
        .into_iter()
        .filter(|job| registry.get(job.kind).is_some())
        .collect();
    let worker = Worker::new(
        state.clone(),
        registry,
        state.config.job_queues.clone(),
        state.config.job_concurrency,
    );
    info!(
        queues = %state.config.job_queues.join(","),
        concurrency = state.config.job_concurrency,
        "job worker running"
    );
    let scheduler_task = tokio::spawn(scheduler::run(
        state.db.clone(),
        periodic,
        wait_for_shutdown(),
    ));
    let listener_task = tokio::spawn(streaming::hub::run_pg_listener(
        state.db.clone(),
        state.hub.clone(),
        wait_for_shutdown(),
    ));
    let matrix_listener_task = tokio::spawn(run_matrix_wakeup_listener(state.clone()));
    // The socket peer rides into the services as `ConnectInfo`, which is
    // what the rate limiter counts anonymous requests against (see
    // [`crate::rate_limit`]).
    let server = axum::serve(
        listener,
        app(state).into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(wait_for_shutdown());
    let outcome = tokio::join!(
        server,
        worker.run(begin_shutdown(&shutdown)),
        scheduler_task,
        listener_task,
        matrix_listener_task
    )
    .0;
    Ok(outcome?)
}

/// Loads the Matrix state into `state` when `matrix` is in `PROTOCOLS`,
/// which loads or creates the server signing key; otherwise returns `state`
/// as it is.
///
/// The federation client stops the retries of its sends when `shutdown`
/// fires (see
/// [`FederationClient::put_json_retrying`](crate::matrix::federation::client::FederationClient::put_json_retrying)).
///
/// # Errors
///
/// The Matrix state's failure, see
/// [`MatrixState::load`](crate::matrix::state_handle::MatrixState::load).
#[cfg(feature = "matrix")]
async fn with_matrix(
    state: AppState,
    shutdown: &Shutdown,
) -> Result<AppState, Box<dyn Error + Send + Sync>> {
    use crate::{matrix::state_handle::MatrixState, protocols::ProtocolId};

    if !state.config.protocols.contains(ProtocolId::Matrix) {
        return Ok(state);
    }
    let mut matrix = MatrixState::load(&state.db, &state.config.matrix, &state.http_client).await?;
    matrix.federation = matrix.federation.with_shutdown(shutdown.clone());
    info!(
        key_id = %matrix.signing_key.key_id,
        server_name = %matrix.signing_key.server_name,
        "Matrix server signing key ready"
    );
    Ok(AppState {
        matrix: Some(Arc::new(matrix)),
        ..state
    })
}

/// Runs the Matrix wakeup listener until shutdown when the Matrix state is loaded.
///
/// It re-broadcasts the other processes' `/sync` wakeups to this process'
/// waiters; without the `matrix` protocol there is nothing to listen for and
/// it returns at once.
#[cfg(feature = "matrix")]
async fn run_matrix_wakeup_listener(state: AppState) {
    let AppState { db, matrix, .. } = state;
    if let Some(matrix) = matrix {
        crate::matrix::sync::notifier::run_wakeup_listener(
            db,
            matrix.notifier.clone(),
            wait_for_shutdown(),
        )
        .await;
    }
}

/// Without the `matrix` feature there is no wakeup listener; returns at once.
#[cfg(not(feature = "matrix"))]
fn run_matrix_wakeup_listener(state: AppState) -> std::future::Ready<()> {
    drop(state);
    std::future::ready(())
}

/// Resolves on [`wait_for_shutdown`], triggering `shutdown` as it does.
///
/// The job worker waits on this, so the moment it stops claiming is the
/// moment the work that waits on a timer (the retries of a Matrix federation
/// send) is told to stop waiting, and the worker's wait for the jobs in
/// flight is short.
async fn begin_shutdown(shutdown: &Shutdown) {
    wait_for_shutdown().await;
    shutdown.trigger();
}

/// Resolves on the process-wide shutdown signal: the user pressing
/// ctrl-c, or an admin's `GET /api/v1/pleroma/admin/restart` raising the
/// graceful-restart flag that [`serve`] waits on here (the ctrl-c path
/// reused, so both drain everything and the process then exits with code
/// `0` — the supervisor's cue to start the next boot).
async fn wait_for_shutdown() {
    tokio::select! {
        () = runtime_config::RuntimeConfig::wait_for_restart() => {
            info!("graceful restart requested; draining");
        }
        signal = tokio::signal::ctrl_c() => {
            if let Err(err) = signal {
                error!(%err, "cannot listen for ctrl-c; the process must be stopped by signal");
            }
        }
    }
}

#[cfg(test)]
mod migrations;

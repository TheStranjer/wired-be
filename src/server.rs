//! The boot path: the embedded [`MIGRATOR`], [`run_migrations`] and the
//! [`serve`] entry point with its shutdown signal (SIGINT, SIGTERM or an
//! admin restart).
//!
//! [`serve`] starts the HTTP server, the [`Worker`] job runtime, the
//! periodic [`scheduler`] and the streaming listener, and builds the
//! router with [`app`]; the [`jobs`] submodule is the
//! handler registry it runs, re-exported here and at the crate root so
//! every existing `wired_be::` path keeps working.

pub mod jobs;
mod shutdown;

use std::{error::Error, net::SocketAddr, sync::Arc};

use sqlx::{PgPool, postgres::PgPoolOptions};
use tokio::net::TcpListener;
use tracing::info;

use crate::{
    app,
    config::Config,
    favicon::Favicon,
    jobs::{QUEUE_CONNECTED, Worker, scheduler},
    oauth::frontend_trust::trust_frontend_apps,
    services::{emoji_packs, instance_actor, vapid},
    state::AppState,
    streaming,
};

use self::{
    jobs::{CONNECTED_CONCURRENCY, main_worker_queues},
    shutdown::wait_for_shutdown,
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

/// Starts the HTTP server, job worker, scheduler and streaming listener.
///
/// SIGINT, SIGTERM or a graceful restart requested through the admin API
/// shuts all of them down.
///
/// Connects to PostgreSQL, applies [`MIGRATOR`], marks the existing
/// frontend-origin OAuth apps trusted
/// ([`trust_frontend_apps`]), syncs the emoji packs
/// (see [`crate::services::emoji_packs`]), provisions the instance actor
/// (see [`crate::services::instance_actor`]) and the VAPID key pair (see
/// [`crate::services::vapid`]), binds
/// [`config.bind_addr`](Config::bind_addr), and runs [`app`] together with two
/// [`Worker`]s until SIGINT, SIGTERM or an admin restart: one over
/// [`config`](Config::job_queues) minus [`QUEUE_CONNECTED`]
/// ([`Config::job_concurrency`] slots at once), and one over
/// [`QUEUE_CONNECTED`] alone with a single slot. Job handlers are bound in the
/// [`JobRegistry`](crate::jobs::JobRegistry) this builds, shared by both:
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
    let listener = TcpListener::bind(state.config.bind_addr).await?;
    info!(addr = %state.config.bind_addr, "listening");
    let registry = Arc::new(job_registry(&state.config));
    let worker = Worker::new(
        state.clone(),
        Arc::clone(&registry),
        main_worker_queues(&state.config.job_queues),
        state.config.job_concurrency,
    );
    let connected_worker = Worker::new(
        state.clone(),
        registry,
        vec![QUEUE_CONNECTED.to_owned()],
        CONNECTED_CONCURRENCY,
    );
    info!(
        queues = %main_worker_queues(&state.config.job_queues).join(","),
        concurrency = state.config.job_concurrency,
        "job worker running"
    );
    info!(
        queue = QUEUE_CONNECTED,
        concurrency = CONNECTED_CONCURRENCY,
        "connected worker running"
    );
    let scheduler_task = tokio::spawn(scheduler::run(
        state.db.clone(),
        scheduler::periodic_jobs(),
        wait_for_shutdown(),
    ));
    let listener_task = tokio::spawn(streaming::hub::run_pg_listener(
        state.db.clone(),
        state.hub.clone(),
        wait_for_shutdown(),
    ));
    // The socket peer rides into the services as `ConnectInfo`, which is
    // what the rate limiter counts anonymous requests against (see
    // [`crate::rate_limit`]).
    let server = axum::serve(
        listener,
        app(state).into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(wait_for_shutdown());
    // Boxed so the second worker does not grow this future by a whole
    // claim loop.
    let connected = Box::pin(connected_worker.run(wait_for_shutdown()));
    let outcome = tokio::join!(
        server,
        worker.run(wait_for_shutdown()),
        connected,
        scheduler_task,
        listener_task
    )
    .0;
    Ok(outcome?)
}

#[cfg(test)]
mod migrations;

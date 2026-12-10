//! The process-wide shutdown signal that [`serve`](super::serve) drains on.

use std::future::Future;

use tracing::{error, info};

use crate::services::runtime_config::RuntimeConfig;

/// What asked the process to shut down.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ShutdownCause {
    /// An admin raised the graceful-restart flag.
    Restart,
    /// SIGINT (Ctrl-C).
    Interrupt,
    /// SIGTERM (`systemctl stop`/`restart`, `docker stop`).
    Terminate,
}

impl ShutdownCause {
    /// The name the shutdown log line carries.
    const fn label(self) -> &'static str {
        match self {
            Self::Restart => "restart",
            Self::Interrupt => "SIGINT",
            Self::Terminate => "SIGTERM",
        }
    }
}

/// Resolves with the cause of whichever future completes first.
///
/// When several are ready at once the order is restart, interrupt, terminate.
async fn first_cause<R, I, T>(restart: R, interrupt: I, terminate: T) -> ShutdownCause
where
    R: Future<Output = ()>,
    I: Future<Output = ()>,
    T: Future<Output = ()>,
{
    tokio::select! {
        biased;
        () = restart => ShutdownCause::Restart,
        () = interrupt => ShutdownCause::Interrupt,
        () = terminate => ShutdownCause::Terminate,
    }
}

/// Resolves on SIGINT, and never if the listener cannot be installed.
async fn interrupt() {
    if let Err(err) = tokio::signal::ctrl_c().await {
        error!(%err, "cannot listen for SIGINT");
        std::future::pending::<()>().await;
    }
}

/// Resolves on SIGTERM, and never if the listener cannot be installed.
///
/// Platforms other than Unix have no SIGTERM, so it never resolves there.
async fn terminate() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};

        match signal(SignalKind::terminate()) {
            Ok(mut stream) => stream.recv().await.unwrap_or_default(),
            Err(err) => {
                error!(%err, "cannot listen for SIGTERM");
                std::future::pending::<()>().await;
            }
        }
    }
    #[cfg(not(unix))]
    std::future::pending::<()>().await;
}

/// Resolves on the process-wide shutdown signal.
///
/// That is SIGINT (Ctrl-C), SIGTERM (systemctl/docker stop) or the admin
/// restart flag, raised by `GET /api/v1/pleroma/admin/restart`. All of them
/// drain everything and the process then exits with code `0`, which after an
/// admin restart is the supervisor's cue to start the next boot.
pub(super) async fn wait_for_shutdown() {
    let cause = first_cause(RuntimeConfig::wait_for_restart(), interrupt(), terminate()).await;
    info!(cause = cause.label(), "shutdown requested; draining");
}

#[cfg(test)]
mod tests {
    use std::{
        future::{pending, ready},
        time::Duration,
    };

    use super::*;

    /// SIGTERM is a shutdown trigger of its own.
    #[tokio::test]
    async fn first_cause_reports_terminate() {
        let cause = first_cause(pending::<()>(), pending::<()>(), ready(())).await;
        assert_eq!(cause, ShutdownCause::Terminate, "only SIGTERM fired");
    }

    /// SIGINT is reported as itself.
    #[tokio::test]
    async fn first_cause_reports_interrupt() {
        let cause = first_cause(pending::<()>(), ready(()), pending::<()>()).await;
        assert_eq!(cause, ShutdownCause::Interrupt, "only SIGINT fired");
    }

    /// The admin restart is reported as itself.
    #[tokio::test]
    async fn first_cause_reports_restart() {
        let cause = first_cause(ready(()), pending::<()>(), pending::<()>()).await;
        assert_eq!(cause, ShutdownCause::Restart, "only the restart fired");
    }

    /// The selection is biased, restart first.
    #[tokio::test]
    async fn first_cause_prefers_restart_when_several_fire() {
        let cause = first_cause(ready(()), ready(()), ready(())).await;
        assert_eq!(cause, ShutdownCause::Restart, "restart is polled first");
    }

    /// The log labels name the signals.
    #[test]
    fn labels_name_the_signals() {
        assert_eq!(ShutdownCause::Terminate.label(), "SIGTERM", "terminate");
        assert_eq!(ShutdownCause::Interrupt.label(), "SIGINT", "interrupt");
        assert_eq!(ShutdownCause::Restart.label(), "restart", "restart");
    }

    /// Installing the SIGTERM listener succeeds and does not resolve unasked.
    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn terminate_listener_waits_for_a_signal() {
        let waited = tokio::time::timeout(Duration::from_secs(1), terminate()).await;
        assert!(
            matches!(waited, Err(tokio::time::error::Elapsed { .. })),
            "no SIGTERM was sent, so the listener must still be waiting"
        );
    }
}

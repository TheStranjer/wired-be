//! State-changing Matrix requests run to completion, whatever the client does.
//!
//! Axum drops a request's future when the client closes the connection, and
//! the request timeout (`crate::middleware`) drops it too. A write that had
//! persisted some of its events would stop half-way, leaving, say, a room with
//! no name and no invites. Synapse lets its handlers finish after a disconnect
//! and cancels only the `GET` handlers marked `@cancellable`
//! (`synapse/http/server.py`); [`run_to_completion`] does the same.

use axum::{
    extract::Request,
    http::Method,
    middleware::Next,
    response::{IntoResponse as _, Response},
};
use tracing::{Instrument as _, Span, error};

use super::error::{INTERNAL_MESSAGE, MatrixError};

/// Runs every request but a `GET`, `HEAD` or `OPTIONS` in a task of its own.
///
/// Dropping the returned future then drops only the wait for that task, which
/// carries on in the request's `tracing` span. A task that panics answers 500
/// `M_UNKNOWN`. The reading requests stay cancellable, so that an abandoned
/// `/sync` long-poll does not keep running.
///
/// This layer has to sit inside the request timeout.
pub async fn run_to_completion(request: Request, next: Next) -> Response {
    if matches!(
        *request.method(),
        Method::GET | Method::HEAD | Method::OPTIONS
    ) {
        return next.run(request).await;
    }
    tokio::spawn(next.run(request).instrument(Span::current()))
        .await
        .unwrap_or_else(|failure| {
            error!(cause = %failure, "matrix request task failed");
            MatrixError::unknown(INTERNAL_MESSAGE).into_response()
        })
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{Arc, Mutex},
        time::Duration,
    };

    use axum::{
        Router,
        body::{Body, to_bytes},
        http::{StatusCode, Uri},
        middleware::from_fn,
        routing::{MethodRouter, any, post},
    };
    use futures::future::{Either, select};
    use serde_json::{Value, json};
    use tokio::{sync::oneshot, time::timeout};
    use tower::ServiceExt as _;

    use super::*;

    /// How long a test waits for a signal before giving up.
    const FAILSAFE: Duration = Duration::from_secs(5);

    /// What the held handler has written.
    type Writes = Arc<Mutex<Vec<&'static str>>>;

    /// The signals of a handler the test holds half-way, and where it writes.
    struct Held {
        /// Told that the handler is running.
        started: oneshot::Sender<()>,
        /// Awaited before the handler writes.
        release: oneshot::Receiver<()>,
        /// Written to after the release.
        writes: Writes,
        /// Told that the handler has written.
        done: oneshot::Sender<()>,
    }

    /// What is left once a request to a held handler has been abandoned.
    struct Abandoned {
        /// Whether the handler was still there to be released.
        released: Result<(), ()>,
        /// The handler's completion signal.
        done: oneshot::Receiver<()>,
        /// What the handler wrote.
        writes: Writes,
    }

    /// `route` at `/x`, behind the layer under test.
    fn app(route: MethodRouter) -> Router {
        Router::new()
            .route("/x", route)
            .layer(from_fn(run_to_completion))
    }

    /// A `method` request for `/x`.
    fn request(method: Method) -> Request {
        let mut request = Request::new(Body::empty());
        *request.method_mut() = method;
        *request.uri_mut() = Uri::from_static("/x");
        request
    }

    /// The held handler's work: signal, wait for the release, write, signal.
    async fn hold(held: Option<Held>) {
        let Some(held) = held else {
            return;
        };
        held.started.send(()).expect("the test awaits the start");
        held.release.await.expect("the test releases the handler");
        held.writes.lock().expect("the lock is sound").push("done");
        held.done.send(()).expect("the test awaits the completion");
    }

    /// Sends a `method` request, drops it once its handler runs, then releases the handler.
    async fn abandon(method: Method) -> Abandoned {
        let (started, has_started) = oneshot::channel();
        let (release_handler, release) = oneshot::channel();
        let (done, is_done) = oneshot::channel();
        let writes = Writes::default();
        let slot = Arc::new(Mutex::new(Some(Held {
            started,
            release,
            writes: Arc::clone(&writes),
            done,
        })));
        let handler = move || {
            let held = slot.lock().expect("the lock is sound").take();
            hold(held)
        };
        let answer = Box::pin(app(any(handler)).oneshot(request(method)));
        match timeout(FAILSAFE, select(answer, has_started))
            .await
            .expect("the handler starts in time")
        {
            Either::Right((signal, pending)) => {
                signal.expect("the handler signals its start");
                drop(pending);
            }
            Either::Left(_) => panic!("a held handler cannot have answered"),
        }
        Abandoned {
            released: release_handler.send(()),
            done: is_done,
            writes,
        }
    }

    #[tokio::test]
    async fn an_abandoned_write_still_completes() {
        for method in [Method::POST, Method::PUT, Method::DELETE] {
            let abandoned = abandon(method.clone()).await;
            assert_eq!(abandoned.released, Ok(()), "{method}: still running");
            timeout(FAILSAFE, abandoned.done)
                .await
                .expect("the handler finishes in time")
                .expect("the handler signals completion");
            let writes = abandoned.writes.lock().expect("the lock is sound").clone();
            assert_eq!(writes, ["done"], "{method}: the write happened");
        }
    }

    #[tokio::test]
    async fn an_abandoned_get_is_cancelled() {
        for method in [Method::GET, Method::HEAD, Method::OPTIONS] {
            let abandoned = abandon(method.clone()).await;
            assert_eq!(abandoned.released, Err(()), "{method}: already dropped");
            let finished = timeout(FAILSAFE, abandoned.done).await;
            assert!(
                matches!(finished, Ok(Err(_))),
                "{method}: the handler never completes"
            );
            let writes = abandoned.writes.lock().expect("the lock is sound").clone();
            assert!(writes.is_empty(), "{method}: nothing was written");
        }
    }

    #[tokio::test]
    async fn a_panicking_handler_answers_500_m_unknown() {
        /// A handler that always panics.
        async fn broken() -> StatusCode {
            panic!("the handler fails")
        }

        let response = app(post(broken))
            .oneshot(request(Method::POST))
            .await
            .expect("the router answers");
        assert_eq!(
            response.status(),
            StatusCode::INTERNAL_SERVER_ERROR,
            "a panic is a server error"
        );
        let bytes = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("the body collects");
        let body: Value = serde_json::from_slice(&bytes).expect("a JSON answer");
        assert_eq!(
            body,
            json!({"errcode": "M_UNKNOWN", "error": "Internal server error"}),
            "the Matrix error shape"
        );
    }

    #[tokio::test]
    async fn an_ordinary_post_is_answered_unchanged() {
        /// A handler with a status and a body of its own.
        async fn created() -> (StatusCode, &'static str) {
            (StatusCode::CREATED, "made")
        }

        let response = app(post(created))
            .oneshot(request(Method::POST))
            .await
            .expect("the router answers");
        assert_eq!(response.status(), StatusCode::CREATED, "its status");
        let bytes = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("the body collects");
        assert_eq!(&*bytes, b"made", "its body");
    }
}

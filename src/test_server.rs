//! Loopback HTTP servers for tests that need a peer to talk to.
//!
//! A test binds an unused port with [`bind`], reads the address the peer will
//! answer on with [`origin`] (so the routes can embed it), and then serves its
//! [`Router`] with [`spawn`]. A test that needs a peer refusing connections
//! holds a port with [`refused`] instead.

use axum::Router;
use tokio::{
    net::{TcpListener, TcpSocket},
    task::JoinHandle,
};

/// A loopback port held bound but never listened on, so connecting to it is refused.
///
/// The port stays taken for as long as this value lives, so no concurrently
/// running test's server can be handed it. Binding a listener and dropping it
/// freed the port, and another test's mock then answered the "dead" origin.
#[derive(Debug)]
pub struct Refused {
    /// The bound, non-listening socket holding the port.
    socket: TcpSocket,
}

impl Refused {
    /// The `http://{addr}` origin of the held port.
    ///
    /// # Panics
    ///
    /// Panics when the socket has no local address.
    #[must_use]
    pub fn origin(&self) -> String {
        format!("http://{}", self.socket.local_addr().unwrap())
    }
}

/// Holds an unused loopback port that refuses every connection.
///
/// # Panics
///
/// Panics when no loopback port can be bound.
#[must_use]
pub fn refused() -> Refused {
    let socket = TcpSocket::new_v4().unwrap();
    socket.bind(([127, 0, 0, 1], 0).into()).unwrap();
    Refused { socket }
}

/// Binds an unused loopback port.
///
/// # Panics
///
/// Panics when no loopback port can be bound.
pub async fn bind() -> TcpListener {
    TcpListener::bind("127.0.0.1:0").await.unwrap()
}

/// The `http://{addr}` origin a listener answers on.
///
/// # Panics
///
/// Panics when the listener has no local address.
pub fn origin(listener: &TcpListener) -> String {
    format!("http://{}", listener.local_addr().unwrap())
}

/// Serves `app` on `listener` until the test aborts the task.
pub fn spawn(listener: TcpListener, app: Router) -> JoinHandle<()> {
    tokio::spawn(async move {
        if let Err(err) = axum::serve(listener, app).await {
            tracing::debug!("test server stopped: {err}");
        }
    })
}

#[cfg(test)]
mod tests {
    use axum::routing::get;

    use super::*;

    #[tokio::test]
    async fn origin_names_the_bound_loopback_port() {
        let listener = bind().await;
        let addr = listener.local_addr().unwrap();
        assert!(addr.ip().is_loopback());
        assert_ne!(addr.port(), 0);
        assert_eq!(
            origin(&listener),
            format!("http://127.0.0.1:{}", addr.port())
        );
    }

    #[tokio::test]
    async fn spawn_serves_the_router_until_aborted() {
        let listener = bind().await;
        let base = origin(&listener);
        let server = spawn(
            listener,
            Router::new().route("/ping", get(|| async { "pong" })),
        );

        let body = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            reqwest::get(format!("{base}/ping"))
                .await
                .unwrap()
                .text()
                .await
                .unwrap()
        })
        .await
        .unwrap();
        assert_eq!(body, "pong");

        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn a_refused_port_refuses_connections_and_stays_taken() {
        let dead = refused();
        let base = dead.origin();
        let port = base
            .rsplit_once(':')
            .and_then(|(_, port)| port.parse::<u16>().ok())
            .unwrap();
        assert_ne!(port, 0, "a real port is held");

        let error = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap_err();
        assert_eq!(
            error.kind(),
            std::io::ErrorKind::ConnectionRefused,
            "nothing listens on the held port"
        );
        let taken = TcpListener::bind(("127.0.0.1", port)).await.err();
        assert!(taken.is_some(), "no server can take the held port");
        drop(dead);
    }
}

//! A loopback peer that refuses every connection.

use tokio::net::TcpSocket;

/// A loopback port held bound but never listened on, so connecting to it is refused.
///
/// The port stays taken for as long as this value lives, so no concurrently
/// running test's mock can be handed it. Binding a listener and dropping it
/// freed the port, and another test's mock could then answer the "dead" origin.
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

    /// The held port.
    ///
    /// # Panics
    ///
    /// Panics when the socket has no local address.
    #[must_use]
    pub fn port(&self) -> u16 {
        self.socket.local_addr().unwrap().port()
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

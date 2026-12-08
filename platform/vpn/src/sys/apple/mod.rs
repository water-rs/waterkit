//! Apple: the packet tunnel provider runs the tunnel.

mod device;
mod platform;
mod settings;

use std::io;
use std::net::SocketAddr;

use socket2::Socket;

/// The provider's own sockets never enter its tunnel: Network Extension
/// routes traffic from the provider process outside it.
#[derive(Debug, Default)]
pub struct Protector;

impl Protector {
    #[cfg(test)]
    pub(crate) const fn for_tests() -> Self {
        Self
    }

    #[expect(
        clippy::unused_self,
        clippy::unnecessary_wraps,
        reason = "the shape every platform's protector shares"
    )]
    pub(crate) const fn protect(&self, _socket: &Socket, _peer: SocketAddr) -> io::Result<()> {
        Ok(())
    }
}

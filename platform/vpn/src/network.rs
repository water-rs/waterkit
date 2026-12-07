//! Sockets that bypass the tunnel, for a [`Tunnel`](crate::Tunnel) to reach
//! its peer.

use std::io;
use std::net::SocketAddr;

use socket2::{Domain, Protocol as SocketProtocol, Socket, Type};
use waterkit_system::ConnectivityInfo;

use crate::sys::Protector;

/// The underlying network, outside the tunnel.
///
/// Every socket it makes is excluded from the tunnel before it binds or
/// connects, so the tunnel's own traffic never loops back into it.
#[derive(Debug)]
pub struct Network {
    protector: Protector,
    path: ConnectivityInfo,
    secret: Option<Vec<u8>>,
}

impl Network {
    pub(crate) const fn new(
        protector: Protector,
        path: ConnectivityInfo,
        secret: Option<Vec<u8>>,
    ) -> Self {
        Self {
            protector,
            path,
            secret,
        }
    }

    /// A UDP socket bound to `bind`, outside the tunnel.
    ///
    /// # Errors
    ///
    /// Returns an error when the socket cannot be created, excluded or
    /// bound.
    pub fn udp(&self, bind: SocketAddr) -> io::Result<tokio::net::UdpSocket> {
        let socket = self.socket(bind, Type::DGRAM, SocketProtocol::UDP)?;
        socket.bind(&bind.into())?;
        tokio::net::UdpSocket::from_std(socket.into())
    }

    /// A TCP connection to `remote`, outside the tunnel.
    ///
    /// # Errors
    ///
    /// Returns an error when the socket cannot be created or excluded, or
    /// the connection fails.
    pub async fn tcp(&self, remote: SocketAddr) -> io::Result<tokio::net::TcpStream> {
        let socket = self.socket(remote, Type::STREAM, SocketProtocol::TCP)?;
        tokio::net::TcpSocket::from_std_stream(socket.into())
            .connect(remote)
            .await
    }

    /// The profile's [`secret`](crate::Profile::secret), read from the
    /// platform's secure storage.
    #[must_use]
    pub fn secret(&self) -> Option<&[u8]> {
        self.secret.as_deref()
    }

    /// The underlying network the tunnel runs over.
    #[must_use]
    pub const fn path(&self) -> &ConnectivityInfo {
        &self.path
    }

    fn socket(&self, addr: SocketAddr, kind: Type, protocol: SocketProtocol) -> io::Result<Socket> {
        let socket = Socket::new(Domain::for_address(addr), kind, Some(protocol))?;
        socket.set_nonblocking(true)?;
        self.protector.protect(&socket, addr)?;
        Ok(socket)
    }
}

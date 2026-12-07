//! Linux: a systemd service holding `CAP_NET_ADMIN` runs the tunnel.

mod dns;
mod firewall;
mod platform;
mod polkit;
pub(crate) mod service;

use std::io;
use std::net::SocketAddr;

use socket2::Socket;

/// The firewall mark the tunnel's own sockets carry. The host's routing
/// policy sends marked traffic through the main table, around the tunnel.
/// The value only has to differ from marks other software sets; it spells
/// `wkvp` in ASCII.
pub(crate) const TUNNEL_BYPASS_MARK: u32 = 0x776b_7670;

/// Marks a socket so the routing policy keeps it outside the tunnel
/// (`SO_MARK`, which needs `CAP_NET_ADMIN`).
#[derive(Debug)]
pub(crate) struct Protector {
    /// `None` only in this crate's tests, which run without
    /// `CAP_NET_ADMIN` and without a tunnel to bypass.
    mark: Option<u32>,
}

impl Protector {
    pub(crate) const fn new() -> Self {
        Self {
            mark: Some(TUNNEL_BYPASS_MARK),
        }
    }

    #[cfg(test)]
    pub(crate) const fn for_tests() -> Self {
        Self { mark: None }
    }

    pub(crate) fn protect(&self, socket: &Socket, _peer: SocketAddr) -> io::Result<()> {
        self.mark.map_or(Ok(()), |mark| socket.set_mark(mark))
    }
}

/// Runs a [`Tunnel`](crate::Tunnel) in the service.
pub(crate) struct AsTunnel<T>(std::marker::PhantomData<T>);

/// Runs a [`Datagram`](crate::Datagram) in the service.
pub(crate) struct AsDatagram<D>(std::marker::PhantomData<D>);

impl<T: crate::Tunnel> service::Shape for AsTunnel<T> {
    type Config = T::Config;

    async fn run(
        config: &T::Config,
        platform: &mut platform::LinuxPlatform,
        events: &mut (impl futures::Stream<Item = crate::host::HostEvent> + Unpin + Send),
        report: &crate::host::Report,
    ) -> crate::Disconnect {
        crate::host::run_tunnel::<T, _>(config, platform, events, report).await
    }
}

impl<D: crate::Datagram> service::Shape for AsDatagram<D> {
    type Config = D::Config;

    async fn run(
        config: &D::Config,
        platform: &mut platform::LinuxPlatform,
        events: &mut (impl futures::Stream<Item = crate::host::HostEvent> + Unpin + Send),
        report: &crate::host::Report,
    ) -> crate::Disconnect {
        crate::host::run_datagram::<D, _>(config, platform, events, report).await
    }
}

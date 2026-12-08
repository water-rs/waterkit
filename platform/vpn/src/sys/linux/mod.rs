//! Linux: a systemd service holding `CAP_NET_ADMIN` runs the tunnel.

pub mod client;
mod dns;
mod firewall;
mod platform;
mod polkit;
pub mod service;
mod split;

use std::io;
use std::net::SocketAddr;

use socket2::Socket;

/// The firewall mark the tunnel's own sockets carry. The host's routing
/// policy sends marked traffic through the main table, around the tunnel.
/// The value only has to differ from marks other software sets; it spells
/// `wkvp` in ASCII.
pub const TUNNEL_BYPASS_MARK: u32 = 0x776b_7670;

/// Marks a socket so the routing policy keeps it outside the tunnel
/// (`SO_MARK`, which needs `CAP_NET_ADMIN`).
#[derive(Debug)]
pub struct Protector {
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

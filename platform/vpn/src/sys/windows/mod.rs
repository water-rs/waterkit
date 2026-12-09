//! Windows: a service running Wintun runs the tunnel.

use std::io;
use std::net::SocketAddr;
use std::os::windows::io::AsRawSocket;

use socket2::Socket;
use windows::Win32::Networking::WinSock::{
    IP_UNICAST_IF, IPPROTO_IP, IPPROTO_IPV6, IPV6_UNICAST_IF, SOCKET, setsockopt,
};

/// Binds a socket's outgoing traffic to the physical interface
/// (`IP_UNICAST_IF`, `IPV6_UNICAST_IF`), so it leaves around the tunnel.
#[derive(Debug)]
pub(crate) struct Protector {
    ipv4_interface: u32,
    ipv6_interface: u32,
}

impl Protector {
    pub(crate) const fn new(ipv4_interface: u32, ipv6_interface: u32) -> Self {
        Self {
            ipv4_interface,
            ipv6_interface,
        }
    }

    pub(crate) fn protect(&self, socket: &Socket, peer: SocketAddr) -> io::Result<()> {
        let raw = SOCKET(socket.as_raw_socket() as usize);
        // `IP_UNICAST_IF` takes the index in network byte order,
        // `IPV6_UNICAST_IF` in host order (Microsoft's IPPROTO_IP and
        // IPPROTO_IPV6 socket option references).
        let (level, option, value) = match peer {
            SocketAddr::V4(_) => (IPPROTO_IP.0, IP_UNICAST_IF, self.ipv4_interface.to_be()),
            SocketAddr::V6(_) => (IPPROTO_IPV6.0, IPV6_UNICAST_IF, self.ipv6_interface),
        };
        // SAFETY: `raw` is the live socket `socket` owns, and the option
        // value is a `u32` the call copies.
        let result = unsafe { setsockopt(raw, level, option, Some(&value.to_ne_bytes())) };
        if result == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
}

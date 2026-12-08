//! Cross-platform VPN tunnels.
//!
//! waterkit runs the tunnel; the app brings the protocol. A protocol
//! implements [`Tunnel`] when its library owns its sockets, or [`Datagram`]
//! when it is a sans-IO state machine, and the platform host does the rest:
//! it creates the virtual interface, applies the [`TunnelSettings`],
//! forwards packets, reconnects once when the network changes, stops when
//! asked and counts traffic.

mod capabilities;
#[cfg(target_os = "linux")]
mod control;
mod error;
mod host;
mod network;
mod profile;
mod protocol;
mod settings;
mod status;
mod sys;
#[cfg(target_os = "linux")]
mod vpn;

pub use capabilities::{VpnCapabilities, capabilities};
pub use error::{TunnelError, VpnError};
pub use network::Network;
pub use profile::{Notice, OnDemandRule, Profile};
pub use protocol::{Datagram, Io, Protocol, Tunnel};
pub use settings::{AppFilter, Dns, HttpProxy, IntoIpNet, TunnelSettings};
pub use status::{Disconnect, Traffic, VpnStatus};
#[cfg(target_os = "linux")]
pub use vpn::Vpn;

pub use ipnet;

/// Implementation details `export!` expands to.
#[doc(hidden)]
pub mod __private {
    #[cfg(target_os = "linux")]
    pub use crate::sys::linux::service::{datagram_main, tunnel_main};
}

/// Exports `T` as the app's tunnel: `export!(MyTunnel)` for a [`Tunnel`],
/// `export!(datagram: MyWireGuard)` for a [`Datagram`]. It emits the entry
/// the platform's packaged host runs.
#[macro_export]
macro_rules! export {
    (datagram: $protocol:ty) => {
        $crate::__export_entry!(datagram_main, $protocol);
    };
    ($protocol:ty) => {
        $crate::__export_entry!(tunnel_main, $protocol);
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __export_entry {
    ($main:ident, $protocol:ty) => {
        /// The service entry `water` packages the VPN host from.
        #[cfg(target_os = "linux")]
        #[unsafe(no_mangle)]
        pub extern "C" fn waterkit_vpn_service_main() -> i32 {
            $crate::__private::$main::<$protocol>()
        }
    };
}

//! Cross-platform VPN tunnels.
//!
//! waterkit runs the tunnel; the app brings the protocol. A protocol
//! implements [`Tunnel`] when its library owns its sockets, or [`Datagram`]
//! when it is a sans-IO state machine, and the platform host does the rest:
//! it creates the virtual interface, applies the [`TunnelSettings`],
//! forwards packets, reconnects once when the network changes, stops when
//! asked and counts traffic.

mod capabilities;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod control;
mod error;
mod host;
mod network;
mod profile;
mod protocol;
mod settings;
mod status;
mod sys;

pub use capabilities::{VpnCapabilities, capabilities};
pub use error::{TunnelError, VpnError};
pub use network::Network;
pub use profile::{Notice, OnDemandRule, Profile};
pub use protocol::{Datagram, Io, Protocol, Tunnel};
pub use settings::{AppFilter, Dns, HttpProxy, IntoIpNet, TunnelSettings};
pub use status::{Disconnect, Traffic, VpnStatus};

pub use ipnet;

/// Implementation details `export!` expands to.
#[doc(hidden)]
pub mod __private {
    #[cfg(target_os = "linux")]
    pub use crate::sys::linux::{AsDatagram, AsTunnel, service};
}

/// Exports `T` as the app's tunnel: `export!(MyTunnel)` for a [`Tunnel`],
/// `export!(datagram: MyWireGuard)` for a [`Datagram`]. It emits the entry
/// the platform's packaged host runs.
#[macro_export]
macro_rules! export {
    (datagram: $protocol:ty) => {
        $crate::__export_entry!($crate::__private::AsDatagram<$protocol>);
    };
    ($protocol:ty) => {
        $crate::__export_entry!($crate::__private::AsTunnel<$protocol>);
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __export_entry {
    ($shape:ty) => {
        /// The service entry `water` packages the VPN host from.
        #[cfg(target_os = "linux")]
        #[unsafe(no_mangle)]
        pub extern "C" fn waterkit_vpn_service_main() -> i32 {
            $crate::__private::service::main::<$shape>()
        }
    };
}

//! Cross-platform VPN tunnels.
//!
//! waterkit runs the tunnel; the app brings the protocol. A protocol
//! implements [`Tunnel`] when its library owns its sockets, or [`Datagram`]
//! when it is a sans-IO state machine, and the platform host does the rest:
//! it creates the virtual interface, applies the [`TunnelSettings`],
//! forwards packets, reconnects once when the network changes, stops when
//! asked and counts traffic.

mod capabilities;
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

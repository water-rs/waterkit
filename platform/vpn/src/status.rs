//! The state of a VPN connection as the app observes it.

use serde::{Deserialize, Serialize};
use waterkit_core::Timestamp;

use crate::TunnelError;

/// Where a VPN connection is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum VpnStatus {
    /// Not connected; `None` before the first connection.
    Disconnected(Option<Disconnect>),
    /// Connecting for the first time.
    Connecting,
    /// Connected since `since`.
    Connected {
        /// When the tunnel connected.
        since: Timestamp,
    },
    /// The underlying network changed or the connection failed; connecting
    /// again.
    Reconnecting,
    /// Stopping.
    Disconnecting,
}

/// Why a connection ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum Disconnect {
    /// The app or the user stopped it.
    User,
    /// The system revoked it: the user removed the configuration or another
    /// VPN took over.
    Revoked,
    /// The tunnel failed and connecting again failed too.
    Failed(TunnelError),
    /// The system stopped it: sleep, shutdown.
    System,
}

/// Bytes the tunnel carried.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Traffic {
    /// Bytes delivered to the device from the tunnel.
    pub rx: u64,
    /// Bytes sent into the tunnel from the device.
    pub tx: u64,
}

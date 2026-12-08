//! Errors a tunnel and the VPN control surface report.

use serde::{Deserialize, Serialize};

/// Why a tunnel could not connect or stopped working.
///
/// The error crosses process boundaries (the host reports it to the app), so
/// it carries a message rather than a source error.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[non_exhaustive]
pub enum TunnelError {
    /// An I/O operation failed.
    #[error("I/O error: {0}")]
    Io(String),
    /// The protocol rejected the connection or the peer misbehaved.
    #[error("protocol error: {0}")]
    Protocol(String),
    /// The configuration is invalid.
    #[error("invalid configuration: {0}")]
    Config(String),
    /// The platform cannot apply a requested setting; see
    /// [`capabilities`](crate::capabilities).
    #[error("unsupported on this platform: {0}")]
    Unsupported(String),
    /// The platform's VPN machinery failed.
    #[error("platform error: {0}")]
    Platform(String),
}

impl From<std::io::Error> for TunnelError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error.to_string())
    }
}

/// Errors of the app-side [`Vpn`](crate::Vpn) API.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum VpnError {
    /// The user declined the system's VPN consent.
    #[error("the user declined the VPN configuration")]
    PermissionDenied,
    /// The tunnel failed to connect.
    #[error(transparent)]
    Tunnel(#[from] TunnelError),
    /// The connection stopped before it connected: the app disconnected,
    /// or the system stopped it.
    #[error("the connection stopped before it connected: {0:?}")]
    Interrupted(crate::Disconnect),
    /// The tunnel host refused the request.
    #[error("the tunnel host refused the request: {0}")]
    Refused(String),
    /// The tunnel host is not reachable: not installed, or not running.
    #[error("the tunnel host is unavailable: {0}")]
    HostUnavailable(String),
    /// The configuration could not be encoded or decoded.
    #[error("the configuration does not serialize: {0}")]
    Config(String),
    /// The platform's VPN machinery failed.
    #[error("platform error: {0}")]
    Platform(String),
}

#[cfg(target_os = "android")]
impl From<waterkit_build::AndroidError> for VpnError {
    fn from(error: waterkit_build::AndroidError) -> Self {
        Self::Platform(error.to_string())
    }
}

//! What the platform's VPN can do, reported before connecting.

use waterkit_core::Capabilities;

/// The settings and behaviours this platform's host can apply. A setting it
/// cannot apply fails connecting with
/// [`TunnelError::Unsupported`](crate::TunnelError::Unsupported).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each flag is an independent platform capability"
)]
pub struct VpnCapabilities {
    /// A VPN can run on this platform at all.
    pub tunnel: bool,
    /// DNS can resolve only some domains through the tunnel.
    pub match_domains: bool,
    /// An HTTP proxy can be configured.
    pub http_proxy: bool,
    /// The tunnel can be limited to some apps.
    pub per_app: bool,
    /// The app can block traffic outside the tunnel.
    pub block_outside_tunnel: bool,
    /// The app can set on-demand rules.
    pub on_demand: bool,
}

impl Capabilities for VpnCapabilities {
    fn available(&self) -> bool {
        self.tunnel
    }
}

/// What this platform's VPN host supports.
#[must_use]
pub const fn capabilities() -> VpnCapabilities {
    if cfg!(target_vendor = "apple") {
        // TN3134: per-app packet tunnels are limited to managed devices.
        VpnCapabilities {
            tunnel: true,
            match_domains: true,
            http_proxy: true,
            per_app: false,
            block_outside_tunnel: true,
            on_demand: true,
        }
    } else if cfg!(target_os = "android") {
        // `VpnService.Builder` has no split-DNS call; always-on and lockdown
        // are the user's settings, which the app can only read.
        VpnCapabilities {
            tunnel: true,
            match_domains: false,
            http_proxy: true,
            per_app: true,
            block_outside_tunnel: false,
            on_demand: false,
        }
    } else if cfg!(target_os = "windows") {
        VpnCapabilities {
            tunnel: true,
            match_domains: true,
            http_proxy: false,
            per_app: true,
            block_outside_tunnel: true,
            on_demand: false,
        }
    } else if cfg!(target_os = "linux") {
        VpnCapabilities {
            tunnel: true,
            match_domains: true,
            http_proxy: false,
            per_app: false,
            block_outside_tunnel: true,
            on_demand: false,
        }
    } else {
        VpnCapabilities {
            tunnel: false,
            match_domains: false,
            http_proxy: false,
            per_app: false,
            block_outside_tunnel: false,
            on_demand: false,
        }
    }
}

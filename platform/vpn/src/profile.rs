//! The configuration the system keeps for a VPN.

use serde::{Deserialize, Serialize};

/// A VPN configuration: its name, the protocol's config and how the system
/// treats the tunnel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Profile<C> {
    pub(crate) name: String,
    pub(crate) config: C,
    pub(crate) secret: Option<Vec<u8>>,
    pub(crate) options: ProfileOptions,
}

/// The system-facing part of a [`Profile`], persisted beside the config.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ProfileOptions {
    pub(crate) block_outside_tunnel: bool,
    pub(crate) allow_lan: bool,
    pub(crate) on_demand: Vec<OnDemandRule>,
    pub(crate) notice: Option<Notice>,
}

/// When the system starts or stops the tunnel by itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum OnDemandRule {
    /// Connect whenever a network is available.
    Connect,
    /// Connect on Wi-Fi networks other than these SSIDs.
    ConnectExceptOnWifi(Vec<String>),
    /// Disconnect on these Wi-Fi networks.
    DisconnectOnWifi(Vec<String>),
}

/// The ongoing notification Android shows while the tunnel runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Notice {
    /// The notification's title.
    pub title: String,
    /// The notification's text.
    pub body: String,
}

impl<C> Profile<C> {
    /// A profile named `name` connecting with `config`.
    #[must_use]
    pub fn new(name: impl Into<String>, config: C) -> Self {
        Self {
            name: name.into(),
            config,
            secret: None,
            options: ProfileOptions::default(),
        }
    }

    /// A credential stored in the platform's secure storage rather than with
    /// the config; the tunnel reads it through
    /// [`Network::secret`](crate::Network::secret).
    #[must_use]
    pub fn secret(mut self, secret: impl Into<Vec<u8>>) -> Self {
        self.secret = Some(secret.into());
        self
    }

    /// Blocks traffic outside the tunnel while it is not connected.
    #[must_use]
    pub const fn block_outside_tunnel(mut self) -> Self {
        self.options.block_outside_tunnel = true;
        self
    }

    /// Keeps the local network reachable outside the tunnel.
    #[must_use]
    pub const fn allow_lan(mut self) -> Self {
        self.options.allow_lan = true;
        self
    }

    /// Lets the system connect and disconnect by `rules`.
    #[must_use]
    pub fn on_demand(mut self, rules: impl IntoIterator<Item = OnDemandRule>) -> Self {
        self.options.on_demand = rules.into_iter().collect();
        self
    }

    /// The notification Android shows while the tunnel runs.
    #[must_use]
    pub fn notice(mut self, title: impl Into<String>, body: impl Into<String>) -> Self {
        self.options.notice = Some(Notice {
            title: title.into(),
            body: body.into(),
        });
        self
    }

    /// The profile's name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The protocol's config.
    #[must_use]
    pub const fn config(&self) -> &C {
        &self.config
    }
}

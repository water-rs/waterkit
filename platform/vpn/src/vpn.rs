//! The app's control over its VPN.

use waterkit_core::Subscribed;

use crate::control::{Answer, Request};
use crate::sys::Client;
use crate::{Disconnect, Profile, Protocol, Traffic, VpnError, VpnStatus};

/// The app's VPN, connecting with protocol `P`.
///
/// ```no_run
/// # async fn run<P: waterkit_vpn::Protocol>(config: P::Config) -> Result<(), waterkit_vpn::VpnError> {
/// use waterkit_vpn::{Profile, Vpn};
///
/// let vpn = Vpn::<P>::open(Profile::new("Acme VPN", config).block_outside_tunnel()).await?;
/// vpn.connect().await?;
/// let status = vpn.status();
/// # Ok(()) }
/// ```
#[derive(Debug)]
pub struct Vpn<P: Protocol> {
    profile: Profile<P::Config>,
    client: Client,
}

impl<P: Protocol> Vpn<P> {
    /// Opens the VPN for `profile`. Nothing reaches the system until
    /// [`connect`](Self::connect), which asks for consent where the platform
    /// requires it.
    ///
    /// # Errors
    ///
    /// Returns [`VpnError::HostUnavailable`] when the tunnel host is not
    /// installed or not running.
    #[expect(
        clippy::unused_async,
        reason = "platforms that load a saved configuration await it"
    )]
    pub async fn open(profile: Profile<P::Config>) -> Result<Self, VpnError> {
        Ok(Self {
            profile,
            client: Client::connect()?,
        })
    }

    /// Connects, resolving once the tunnel is connected.
    ///
    /// # Errors
    ///
    /// Returns why the tunnel did not connect.
    pub async fn connect(&self) -> Result<(), VpnError> {
        let config = serde_json::to_value(&self.profile.config)
            .map_err(|error| VpnError::Config(error.to_string()))?;
        let answer = self
            .client
            .request(Request::Connect {
                config,
                secret: self.profile.secret.clone(),
                options: self.profile.options.clone(),
            })
            .await?;
        match answer {
            Answer::Done => Ok(()),
            Answer::Stopped(Disconnect::Failed(error)) => Err(VpnError::Tunnel(error)),
            Answer::Stopped(reason) => Err(VpnError::Interrupted(reason)),
            Answer::Refused(reason) => Err(VpnError::Refused(reason)),
            Answer::Traffic(_) => Err(unexpected()),
        }
    }

    /// Disconnects.
    ///
    /// # Errors
    ///
    /// Returns an error when the host is unreachable or refuses.
    pub async fn disconnect(&self) -> Result<(), VpnError> {
        match self.client.request(Request::Disconnect).await? {
            Answer::Done => Ok(()),
            Answer::Refused(reason) => Err(VpnError::Refused(reason)),
            Answer::Stopped(_) | Answer::Traffic(_) => Err(unexpected()),
        }
    }

    /// Replaces the config, reconnecting when the tunnel is up.
    ///
    /// # Errors
    ///
    /// Returns why the reconnection failed.
    pub async fn set_config(&mut self, config: P::Config) -> Result<(), VpnError> {
        self.profile.config = config;
        match self.client.status().snapshot() {
            VpnStatus::Disconnected(_) | VpnStatus::Disconnecting => Ok(()),
            _ => self.connect().await,
        }
    }

    /// The bytes the tunnel carried.
    ///
    /// # Errors
    ///
    /// Returns an error when the host is unreachable.
    pub async fn traffic(&self) -> Result<Traffic, VpnError> {
        match self.client.request(Request::Traffic).await? {
            Answer::Traffic(traffic) => Ok(traffic),
            _ => Err(unexpected()),
        }
    }

    /// Disconnects and removes the VPN's system configuration.
    ///
    /// # Errors
    ///
    /// Returns an error when the host is unreachable or refuses.
    pub async fn remove(self) -> Result<(), VpnError> {
        self.disconnect().await
    }

    /// The tunnel's status, updated on every change.
    #[must_use]
    pub fn status(&self) -> Subscribed<VpnStatus> {
        self.client.status()
    }

    /// The profile.
    #[must_use]
    pub const fn profile(&self) -> &Profile<P::Config> {
        &self.profile
    }
}

fn unexpected() -> VpnError {
    VpnError::Platform("the tunnel host answered a different request".to_owned())
}

//! Apple: the packet tunnel provider runs the tunnel.

pub mod client;
mod device;
mod platform;
pub mod provider;
mod settings;

use objc2_foundation::{NSBundle, NSString};

/// The `providerConfiguration` keys the app saves a profile under: its
/// name and its config as JSON.
const PROFILE_KEY: &str = "profile";
const CONFIG_KEY: &str = "config";

/// The Keychain service a profile's secret is stored under, its account
/// being the profile's name.
const SECRET_SERVICE: &str = "waterkit-vpn";

/// The `Info.plist` key `water` names the App Group under, which the app and
/// its provider share and use as their Keychain access group.
const APP_GROUP_INFO_PLIST_KEY: &str = "WaterUINetworkExtensionAppGroup";

/// The App Group this process shares with the app or its provider.
fn app_group() -> Result<waterkit_secret::apple::AccessGroup, String> {
    let group = NSBundle::mainBundle()
        .objectForInfoDictionaryKey(&NSString::from_str(APP_GROUP_INFO_PLIST_KEY))
        .and_then(|value| value.downcast::<NSString>().ok())
        .ok_or_else(|| {
            format!("Info.plist has no {APP_GROUP_INFO_PLIST_KEY}; package the app with `water`")
        })?;
    waterkit_secret::apple::AccessGroup::new(group.to_string()).map_err(|error| error.to_string())
}

use std::io;
use std::net::SocketAddr;

use socket2::Socket;

/// The provider's own sockets never enter its tunnel: Network Extension
/// routes traffic from the provider process outside it.
#[derive(Debug, Default)]
pub struct Protector;

impl Protector {
    #[cfg(test)]
    pub(crate) const fn for_tests() -> Self {
        Self
    }

    #[expect(
        clippy::unused_self,
        clippy::unnecessary_wraps,
        reason = "the shape every platform's protector shares"
    )]
    pub(crate) const fn protect(&self, _socket: &Socket, _peer: SocketAddr) -> io::Result<()> {
        Ok(())
    }
}

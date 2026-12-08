//! DNS through systemd-resolved's D-Bus API (`org.freedesktop.resolve1`).

use std::net::IpAddr;

use crate::{Dns, TunnelError};

/// `AF_INET` and `AF_INET6`, the address families `SetLinkDNS` takes
/// (`linux/socket.h`).
const AF_INET: i32 = 2;
const AF_INET6: i32 = 10;

#[zbus::proxy(
    interface = "org.freedesktop.resolve1.Manager",
    default_service = "org.freedesktop.resolve1",
    default_path = "/org/freedesktop/resolve1"
)]
trait Manager {
    #[zbus(name = "SetLinkDNS")]
    fn set_link_dns(&self, ifindex: i32, addresses: &[(i32, &[u8])]) -> zbus::Result<()>;
    fn set_link_domains(&self, ifindex: i32, domains: &[(&str, bool)]) -> zbus::Result<()>;
    fn set_link_default_route(&self, ifindex: i32, enable: bool) -> zbus::Result<()>;
    fn revert_link(&self, ifindex: i32) -> zbus::Result<()>;
}

/// systemd-resolved, reached over the system bus.
pub struct Resolved {
    manager: ManagerProxy<'static>,
}

fn resolved_error(error: impl std::fmt::Display) -> TunnelError {
    TunnelError::Platform(format!(
        "systemd-resolved, which waterkit-vpn configures DNS through on Linux, failed: {error}"
    ))
}

impl Resolved {
    /// The system bus connection.
    pub(crate) fn bus(&self) -> &zbus::Connection {
        self.manager.inner().connection()
    }

    pub(crate) async fn connect() -> Result<Self, TunnelError> {
        let bus = zbus::Connection::system().await.map_err(resolved_error)?;
        let manager = ManagerProxy::new(&bus).await.map_err(resolved_error)?;
        Ok(Self { manager })
    }

    /// Points the device's DNS at `dns`: search domains as search domains,
    /// match domains as routing-only domains, and the device as the default
    /// route for names only when no match domain limits it.
    pub(crate) async fn apply(&self, index: u32, dns: Option<&Dns>) -> Result<(), TunnelError> {
        let index = i32::try_from(index).map_err(resolved_error)?;
        let Some(dns) = dns else {
            return self
                .manager
                .revert_link(index)
                .await
                .map_err(resolved_error);
        };
        let addresses: Vec<(i32, Vec<u8>)> = dns
            .servers()
            .iter()
            .map(|server| match server {
                IpAddr::V4(v4) => (AF_INET, v4.octets().to_vec()),
                IpAddr::V6(v6) => (AF_INET6, v6.octets().to_vec()),
            })
            .collect();
        let addresses: Vec<(i32, &[u8])> = addresses
            .iter()
            .map(|(family, bytes)| (*family, bytes.as_slice()))
            .collect();
        self.manager
            .set_link_dns(index, &addresses)
            .await
            .map_err(resolved_error)?;
        let domains: Vec<(&str, bool)> = dns
            .search()
            .iter()
            .map(|domain| (domain.as_str(), false))
            .chain(dns.matching().iter().map(|domain| (domain.as_str(), true)))
            .collect();
        self.manager
            .set_link_domains(index, &domains)
            .await
            .map_err(resolved_error)?;
        self.manager
            .set_link_default_route(index, dns.matching().is_empty())
            .await
            .map_err(resolved_error)
    }
}

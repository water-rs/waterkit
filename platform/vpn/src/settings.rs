//! The interface settings a connected tunnel asks the host to apply.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use ipnet::{IpNet, Ipv4Net, Ipv6Net};
use serde::{Deserialize, Serialize};

/// The virtual interface a connected tunnel needs: its addresses, the routes
/// sent through it, its DNS and its MTU.
///
/// ```
/// # use std::net::Ipv4Addr;
/// # use waterkit_vpn::TunnelSettings;
/// let settings = TunnelSettings::new(Ipv4Addr::new(203, 0, 113, 7))
///     .address(Ipv4Addr::new(10, 64, 0, 2))
///     .default_route()
///     .dns([Ipv4Addr::new(10, 64, 0, 1)])
///     .mtu(1280);
/// assert_eq!(settings.routes().len(), 2);
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TunnelSettings {
    server: IpAddr,
    addresses: Vec<IpNet>,
    routes: Vec<IpNet>,
    excluded_routes: Vec<IpNet>,
    dns: Option<Dns>,
    mtu: Option<u16>,
    http_proxy: Option<HttpProxy>,
    apps: Option<AppFilter>,
}

/// DNS for the tunnel: its servers, the search domains appended to bare
/// names, and the domains resolved through it while other names keep the
/// system resolver (split DNS).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dns {
    servers: Vec<IpAddr>,
    search_domains: Vec<String>,
    match_domains: Vec<String>,
}

/// An HTTP proxy the tunnel's traffic is configured to use.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HttpProxy {
    /// The proxy's host name or address.
    pub host: String,
    /// The proxy's port.
    pub port: u16,
}

/// Which apps' traffic the tunnel carries. An app is named the way its
/// platform names it: an Android package name, a Windows executable path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AppFilter {
    /// Only these apps use the tunnel.
    Only(Vec<String>),
    /// Every app except these uses the tunnel.
    Except(Vec<String>),
}

impl TunnelSettings {
    /// Settings for a tunnel whose peer is `server`. Traffic to the server
    /// never enters the tunnel.
    #[must_use]
    pub fn new(server: impl Into<IpAddr>) -> Self {
        Self {
            server: server.into(),
            addresses: Vec::new(),
            routes: Vec::new(),
            excluded_routes: Vec::new(),
            dns: None,
            mtu: None,
            http_proxy: None,
            apps: None,
        }
    }

    /// Adds an interface address; a bare address is a `/32` or `/128`.
    #[must_use]
    pub fn address(mut self, address: impl IntoIpNet) -> Self {
        self.addresses.push(address.into_ip_net());
        self
    }

    /// Routes every IPv4 and IPv6 destination through the tunnel.
    #[must_use]
    pub fn default_route(self) -> Self {
        self.route(Ipv4Net::new(Ipv4Addr::UNSPECIFIED, 0).expect("a zero prefix is valid"))
            .route(Ipv6Net::new(Ipv6Addr::UNSPECIFIED, 0).expect("a zero prefix is valid"))
    }

    /// Routes `network` through the tunnel.
    #[must_use]
    pub fn route(mut self, network: impl IntoIpNet) -> Self {
        self.routes.push(network.into_ip_net());
        self
    }

    /// Keeps `network` out of the tunnel even when a route covers it.
    #[must_use]
    pub fn exclude(mut self, network: impl IntoIpNet) -> Self {
        self.excluded_routes.push(network.into_ip_net());
        self
    }

    /// Sets the tunnel's DNS: a list of servers, or a [`Dns`].
    #[must_use]
    pub fn dns(mut self, dns: impl Into<Dns>) -> Self {
        self.dns = Some(dns.into());
        self
    }

    /// Sets the interface MTU.
    #[must_use]
    pub const fn mtu(mut self, mtu: u16) -> Self {
        self.mtu = Some(mtu);
        self
    }

    /// Configures an HTTP proxy for the tunnel's traffic.
    #[must_use]
    pub fn http_proxy(mut self, host: impl Into<String>, port: u16) -> Self {
        self.http_proxy = Some(HttpProxy {
            host: host.into(),
            port,
        });
        self
    }

    /// Limits which apps use the tunnel.
    #[must_use]
    pub fn apps(mut self, filter: AppFilter) -> Self {
        self.apps = Some(filter);
        self
    }

    /// The tunnel's peer.
    #[must_use]
    pub const fn server(&self) -> IpAddr {
        self.server
    }

    /// The interface addresses.
    #[must_use]
    pub fn addresses(&self) -> &[IpNet] {
        &self.addresses
    }

    /// The networks routed through the tunnel.
    #[must_use]
    pub fn routes(&self) -> &[IpNet] {
        &self.routes
    }

    /// The networks kept out of the tunnel.
    #[must_use]
    pub fn excluded_routes(&self) -> &[IpNet] {
        &self.excluded_routes
    }

    /// The tunnel's DNS.
    #[must_use]
    pub const fn dns_settings(&self) -> Option<&Dns> {
        self.dns.as_ref()
    }

    /// The interface MTU.
    #[must_use]
    pub const fn mtu_value(&self) -> Option<u16> {
        self.mtu
    }

    /// The HTTP proxy.
    #[must_use]
    pub const fn http_proxy_settings(&self) -> Option<&HttpProxy> {
        self.http_proxy.as_ref()
    }

    /// The app filter.
    #[must_use]
    pub const fn app_filter(&self) -> Option<&AppFilter> {
        self.apps.as_ref()
    }
}

/// An address or network a setting takes: a bare address is a `/32` or
/// `/128`.
pub trait IntoIpNet {
    /// The network.
    fn into_ip_net(self) -> IpNet;
}

impl IntoIpNet for IpNet {
    fn into_ip_net(self) -> IpNet {
        self
    }
}

impl IntoIpNet for Ipv4Net {
    fn into_ip_net(self) -> IpNet {
        self.into()
    }
}

impl IntoIpNet for Ipv6Net {
    fn into_ip_net(self) -> IpNet {
        self.into()
    }
}

impl IntoIpNet for IpAddr {
    fn into_ip_net(self) -> IpNet {
        self.into()
    }
}

impl IntoIpNet for Ipv4Addr {
    fn into_ip_net(self) -> IpNet {
        Ipv4Net::from(self).into()
    }
}

impl IntoIpNet for Ipv6Addr {
    fn into_ip_net(self) -> IpNet {
        Ipv6Net::from(self).into()
    }
}

impl Dns {
    /// DNS through `servers`.
    #[must_use]
    pub fn new<A: Into<IpAddr>>(servers: impl IntoIterator<Item = A>) -> Self {
        Self {
            servers: servers.into_iter().map(Into::into).collect(),
            search_domains: Vec::new(),
            match_domains: Vec::new(),
        }
    }

    /// Domains appended to bare names.
    #[must_use]
    pub fn search_domains<S: Into<String>>(mut self, domains: impl IntoIterator<Item = S>) -> Self {
        self.search_domains = domains.into_iter().map(Into::into).collect();
        self
    }

    /// Resolves only these domains through the tunnel's servers.
    #[must_use]
    pub fn match_domains<S: Into<String>>(mut self, domains: impl IntoIterator<Item = S>) -> Self {
        self.match_domains = domains.into_iter().map(Into::into).collect();
        self
    }

    /// The servers.
    #[must_use]
    pub fn servers(&self) -> &[IpAddr] {
        &self.servers
    }

    /// The search domains.
    #[must_use]
    pub fn search(&self) -> &[String] {
        &self.search_domains
    }

    /// The match domains; empty resolves every name through the tunnel.
    #[must_use]
    pub fn matching(&self) -> &[String] {
        &self.match_domains
    }
}

impl<A: Into<IpAddr>, const N: usize> From<[A; N]> for Dns {
    fn from(servers: [A; N]) -> Self {
        Self::new(servers)
    }
}

impl<A: Into<IpAddr>> From<Vec<A>> for Dns {
    fn from(servers: Vec<A>) -> Self {
        Self::new(servers)
    }
}

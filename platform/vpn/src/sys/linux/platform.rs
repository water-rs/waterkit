//! The Linux device and the interface settings: a TUN device, addresses and
//! routes through rtnetlink, a fwmark routing policy that keeps the tunnel's
//! own traffic outside it, and DNS through systemd-resolved.

use std::io;
use std::sync::Arc;

use futures::TryStreamExt;
use ipnet::IpNet;
use rtnetlink::{Handle, LinkUnspec, RouteMessageBuilder};

use super::firewall::{self, Lan, Rules};
use super::split::Splitter;
use super::{Protector, TUNNEL_BYPASS_MARK};
use crate::host::{Device, Platform};
use crate::profile::ProfileOptions;
use crate::{AppFilter, Network, TunnelError, TunnelSettings};

/// The routing table the tunnel's routes live in. The value only has to be
/// a table nothing else uses; wg-quick picks its fwmark for the same role.
const TUNNEL_TABLE: u32 = TUNNEL_BYPASS_MARK;

/// The priority of the routing rules: ahead of the `main` rule (32766),
/// behind the `local` rule (0).
const RULE_PRIORITY: u32 = 32_700;

/// The TUN device's name pattern; the kernel picks the number.
const DEVICE_NAME: &str = "wkvpn%d";

/// The TUN device.
#[derive(Clone)]
pub struct TunDevice {
    device: Arc<tun_rs::AsyncDevice>,
}

impl Device for TunDevice {
    async fn recv(&self, buf: &mut [u8]) -> io::Result<usize> {
        self.device.recv(buf).await
    }

    async fn send(&self, packet: &[u8]) -> io::Result<()> {
        self.device.send(packet).await.map(drop)
    }
}

/// The Linux platform: the device, once created, and what the host set up
/// for it, undone by [`LinuxPlatform::teardown`].
pub struct LinuxPlatform {
    netlink: Handle,
    resolved: super::dns::Resolved,
    device: Option<(TunDevice, u32)>,
    path: tokio::sync::watch::Receiver<waterkit_system::ConnectivityInfo>,
    secret: Option<String>,
    options: ProfileOptions,
    rules: bool,
    /// Whether the firewall table is installed.
    firewall: bool,
    /// The app filter `splitter` routes.
    filter: Option<AppFilter>,
    splitter: Option<Splitter>,
}

fn platform_error(context: &str, error: impl std::fmt::Display) -> TunnelError {
    TunnelError::Platform(format!("{context}: {error}"))
}

impl LinuxPlatform {
    pub(crate) async fn new(
        path: tokio::sync::watch::Receiver<waterkit_system::ConnectivityInfo>,
        secret: Option<String>,
        options: ProfileOptions,
    ) -> Result<Self, TunnelError> {
        let (connection, netlink, _) =
            rtnetlink::new_connection().map_err(|error| platform_error("netlink", error))?;
        tokio::spawn(connection);
        Ok(Self {
            netlink,
            resolved: super::dns::Resolved::connect().await?,
            device: None,
            path,
            secret,
            options,
            rules: false,
            firewall: false,
            filter: None,
            splitter: None,
        })
    }

    /// Undoes what the host set up: the routing rules, the tunnel's routes
    /// and the device's DNS; dropping the device removes it.
    pub(crate) async fn teardown(&mut self) {
        if self.firewall {
            if let Err(error) = firewall::remove().await {
                tracing::error!(%error, "removing the firewall table failed");
            }
            self.firewall = false;
        }
        self.splitter = None;
        self.filter = None;
        if self.rules {
            if let Err(error) = self.delete_rules().await {
                tracing::error!(%error, "removing the tunnel's routing rules failed");
            }
            self.rules = false;
        }
        if let Err(error) = self.flush_table().await {
            tracing::error!(%error, "removing the tunnel's routes failed");
        }
        if let Some((_, index)) = self.device.take()
            && let Err(error) = self.resolved.apply(index, None).await
        {
            tracing::error!(%error, "reverting the tunnel's DNS failed");
        }
    }

    async fn delete_rules(&self) -> Result<(), TunnelError> {
        let mut rules = self.netlink.rule().get(rtnetlink::IpVersion::V4).execute();
        let mut ours = Vec::new();
        while let Some(rule) = rules
            .try_next()
            .await
            .map_err(|error| platform_error("listing routing rules", error))?
        {
            if rule.attributes.iter().any(|attribute| {
                matches!(attribute, rtnetlink::packet_route::rule::RuleAttribute::Priority(p) if *p == RULE_PRIORITY || *p == RULE_PRIORITY + 1)
            }) {
                ours.push(rule);
            }
        }
        let mut rules = self.netlink.rule().get(rtnetlink::IpVersion::V6).execute();
        while let Some(rule) = rules
            .try_next()
            .await
            .map_err(|error| platform_error("listing routing rules", error))?
        {
            if rule.attributes.iter().any(|attribute| {
                matches!(attribute, rtnetlink::packet_route::rule::RuleAttribute::Priority(p) if *p == RULE_PRIORITY || *p == RULE_PRIORITY + 1)
            }) {
                ours.push(rule);
            }
        }
        for rule in ours {
            self.netlink
                .rule()
                .del(rule)
                .execute()
                .await
                .map_err(|error| platform_error("removing a routing rule", error))?;
        }
        Ok(())
    }

    /// Attaches per-app routing for `settings`' app filter and installs the
    /// kill switch when the profile blocks traffic outside the tunnel.
    async fn apply_firewall(
        &mut self,
        device: &TunDevice,
        settings: &TunnelSettings,
    ) -> Result<(), TunnelError> {
        if settings.app_filter() != self.filter.as_ref() {
            // Detach the old program before the new one attaches.
            self.splitter = None;
            self.splitter = settings.app_filter().map(Splitter::start).transpose()?;
            self.filter = settings.app_filter().cloned();
        }
        let Some(lan) = self
            .options
            .block_outside_tunnel
            .then(|| Lan::new(self.options.allow_lan))
        else {
            if self.firewall {
                firewall::remove().await?;
                self.firewall = false;
            }
            return Ok(());
        };
        let name = device
            .device
            .name()
            .map_err(|error| platform_error("reading the TUN device name", error))?;
        firewall::apply(&Rules::new(&name, lan)).await?;
        self.firewall = true;
        Ok(())
    }

    async fn create_device(&self) -> Result<(TunDevice, u32), TunnelError> {
        let device = tun_rs::DeviceBuilder::new()
            .name(DEVICE_NAME)
            .build_async()
            .map_err(|error| platform_error("creating the TUN device", error))?;
        let index = device
            .if_index()
            .map_err(|error| platform_error("reading the TUN device index", error))?;
        self.netlink
            .link()
            .set(LinkUnspec::new_with_index(index).up().build())
            .execute()
            .await
            .map_err(|error| platform_error("bringing the TUN device up", error))?;
        Ok((
            TunDevice {
                device: Arc::new(device),
            },
            index,
        ))
    }

    async fn apply(&mut self, index: u32, settings: &TunnelSettings) -> Result<(), TunnelError> {
        if let Some(mtu) = settings.mtu_value() {
            self.netlink
                .link()
                .set(
                    LinkUnspec::new_with_index(index)
                        .mtu(u32::from(mtu))
                        .build(),
                )
                .execute()
                .await
                .map_err(|error| platform_error("setting the MTU", error))?;
        }
        self.flush_addresses(index).await?;
        for address in settings.addresses() {
            self.netlink
                .address()
                .add(index, address.addr(), address.prefix_len())
                .execute()
                .await
                .map_err(|error| platform_error("adding an interface address", error))?;
        }
        self.flush_table().await?;
        for route in settings.routes() {
            self.add_route(route, Some(index)).await?;
        }
        for excluded in settings.excluded_routes() {
            self.add_route(excluded, None).await?;
        }
        if !self.rules {
            self.add_rules().await?;
            self.rules = true;
        }
        self.resolved.apply(index, settings.dns_settings()).await
    }

    async fn flush_addresses(&self, index: u32) -> Result<(), TunnelError> {
        let mut addresses = self
            .netlink
            .address()
            .get()
            .set_link_index_filter(index)
            .execute();
        while let Some(address) = addresses
            .try_next()
            .await
            .map_err(|error| platform_error("listing interface addresses", error))?
        {
            self.netlink
                .address()
                .del(address)
                .execute()
                .await
                .map_err(|error| platform_error("removing an interface address", error))?;
        }
        Ok(())
    }

    /// Adds `network` to the tunnel's table: through the device, or as a
    /// `throw` route that sends the lookup back to the next rule when
    /// `device` is `None`.
    async fn add_route(&self, network: &IpNet, device: Option<u32>) -> Result<(), TunnelError> {
        let message = match network {
            IpNet::V4(net) => {
                let builder = RouteMessageBuilder::<std::net::Ipv4Addr>::new()
                    .destination_prefix(net.addr(), net.prefix_len())
                    .table_id(TUNNEL_TABLE);
                match device {
                    Some(index) => builder.output_interface(index).build(),
                    None => builder
                        .kind(rtnetlink::packet_route::route::RouteType::Throw)
                        .build(),
                }
            }
            IpNet::V6(net) => {
                let builder = RouteMessageBuilder::<std::net::Ipv6Addr>::new()
                    .destination_prefix(net.addr(), net.prefix_len())
                    .table_id(TUNNEL_TABLE);
                match device {
                    Some(index) => builder.output_interface(index).build(),
                    None => builder
                        .kind(rtnetlink::packet_route::route::RouteType::Throw)
                        .build(),
                }
            }
        };
        self.netlink
            .route()
            .add(message)
            .execute()
            .await
            .map_err(|error| platform_error("adding a tunnel route", error))
    }

    async fn flush_table(&self) -> Result<(), TunnelError> {
        let filters = [
            RouteMessageBuilder::<std::net::Ipv4Addr>::new()
                .table_id(TUNNEL_TABLE)
                .build(),
            RouteMessageBuilder::<std::net::Ipv6Addr>::new()
                .table_id(TUNNEL_TABLE)
                .build(),
        ];
        for filter in filters {
            let mut routes = self.netlink.route().get(filter).execute();
            let mut ours = Vec::new();
            while let Some(route) = routes
                .try_next()
                .await
                .map_err(|error| platform_error("listing tunnel routes", error))?
            {
                if route_table(&route) == Some(TUNNEL_TABLE) {
                    ours.push(route);
                }
            }
            for route in ours {
                self.netlink
                    .route()
                    .del(route)
                    .execute()
                    .await
                    .map_err(|error| platform_error("removing a tunnel route", error))?;
            }
        }
        Ok(())
    }

    /// wg-quick's policy: unmarked traffic looks up the tunnel's table, and
    /// the main table is consulted first for everything but its default
    /// route, so local and LAN routes keep working.
    async fn add_rules(&self) -> Result<(), TunnelError> {
        use rtnetlink::packet_route::rule::RuleFlags;
        for v6 in [false, true] {
            // `add` starts with `FR_ACT_UNSPEC`, which the kernel's lookup
            // rejects with `EINVAL`; both rules look up a table.
            let rule = self
                .netlink
                .rule()
                .add()
                .action(rtnetlink::packet_route::rule::RuleAction::ToTable);
            let mut unmarked = rule
                .clone()
                .priority(RULE_PRIORITY + 1)
                .table_id(TUNNEL_TABLE)
                .fw_mark(TUNNEL_BYPASS_MARK);
            unmarked.message_mut().header.flags |= RuleFlags::Invert;
            // 254 is the kernel's `main` table (`RT_TABLE_MAIN`, `linux/rtnetlink.h`).
            let mut main = rule.priority(RULE_PRIORITY).table_id(254);
            main.message_mut()
                .attributes
                .push(rtnetlink::packet_route::rule::RuleAttribute::SuppressPrefixLen(0));
            let result = if v6 {
                futures::future::try_join(unmarked.v6().execute(), main.v6().execute()).await
            } else {
                futures::future::try_join(unmarked.v4().execute(), main.v4().execute()).await
            };
            result.map_err(|error| platform_error("adding a routing rule", error))?;
        }
        Ok(())
    }
}

fn route_table(route: &rtnetlink::packet_route::route::RouteMessage) -> Option<u32> {
    route
        .attributes
        .iter()
        .find_map(|attribute| match attribute {
            rtnetlink::packet_route::route::RouteAttribute::Table(table) => Some(*table),
            _ => None,
        })
}

impl crate::service::ServicePlatform for LinuxPlatform {
    async fn open(
        path: tokio::sync::watch::Receiver<waterkit_system::ConnectivityInfo>,
        secret: Option<String>,
        options: ProfileOptions,
    ) -> Result<Self, TunnelError> {
        Self::new(path, secret, options).await
    }

    async fn teardown(&mut self) {
        Self::teardown(self).await;
    }
}

impl Platform for LinuxPlatform {
    type Device = TunDevice;

    async fn establish(&mut self, settings: &TunnelSettings) -> Result<TunDevice, TunnelError> {
        let (device, index) = if let Some(existing) = &self.device {
            existing.clone()
        } else {
            let created = self.create_device().await?;
            self.device = Some(created.clone());
            created
        };
        self.apply(index, settings).await?;
        self.apply_firewall(&device, settings).await?;
        Ok(device)
    }

    fn network(&self) -> Network {
        Network::new(
            Protector::new(),
            self.path.borrow().clone(),
            self.secret.clone(),
        )
    }
}

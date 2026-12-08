//! The Windows device and the interface settings: a Wintun adapter,
//! addresses and routes through IP Helper, DNS through
//! `SetInterfaceDnsSettings` with match domains as NRPT rules, and the
//! WFP filters that block traffic outside the tunnel.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Arc;

use ipnet::IpNet;
use windows::Win32::Foundation::{ERROR_OBJECT_ALREADY_EXISTS, NO_ERROR, WIN32_ERROR};
use windows::Win32::NetworkManagement::IpHelper::{
    ConvertInterfaceIndexToLuid, ConvertInterfaceLuidToGuid, CreateIpForwardEntry2,
    CreateUnicastIpAddressEntry, DNS_INTERFACE_SETTINGS, DNS_INTERFACE_SETTINGS_VERSION1,
    DNS_SETTING_NAMESERVER, DNS_SETTING_SEARCHLIST, DeleteIpForwardEntry2,
    DeleteUnicastIpAddressEntry, GetBestInterfaceEx, InitializeIpForwardEntry,
    InitializeUnicastIpAddressEntry, MIB_IPFORWARD_ROW2, MIB_UNICASTIPADDRESS_ROW,
    SetInterfaceDnsSettings,
};
use windows::Win32::NetworkManagement::Ndis::NET_LUID_LH;
use windows::Win32::Networking::WinSock::{
    AF_INET, AF_INET6, IN_ADDR, IN6_ADDR, MIB_IPPROTO_NETMGMT, SOCKADDR,
    SOCKADDR_IN, SOCKADDR_IN6, SOCKADDR_INET,
};
use windows::core::{GUID, PWSTR};

use super::Protector;
use super::firewall::Firewall;
use super::nrpt::Nrpt;
use crate::host::{Device, Platform};
use crate::profile::ProfileOptions;
use crate::{Network, TunnelError, TunnelSettings};

/// The adapter's name, shown in the network connections list.
const ADAPTER_NAME: &str = "WaterKit VPN";

/// The tunnel's route metric: below any physical interface's automatic
/// metric (Windows assigns 5 and up), so the tunnel's routes win.
const TUNNEL_METRIC: u32 = 0;

/// The Wintun adapter.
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

fn platform_error(context: &str, error: impl std::fmt::Display) -> TunnelError {
    TunnelError::Platform(format!("{context}: {error}"))
}

fn check(context: &str, status: WIN32_ERROR) -> Result<(), TunnelError> {
    if status == NO_ERROR {
        Ok(())
    } else {
        Err(platform_error(
            context,
            io::Error::from_raw_os_error(status.0.cast_signed()),
        ))
    }
}

fn sockaddr(address: IpAddr) -> SOCKADDR_INET {
    match address {
        IpAddr::V4(address) => SOCKADDR_INET {
            Ipv4: SOCKADDR_IN {
                sin_family: AF_INET,
                sin_addr: IN_ADDR::from(address),
                ..Default::default()
            },
        },
        IpAddr::V6(address) => SOCKADDR_INET {
            Ipv6: SOCKADDR_IN6 {
                sin6_family: AF_INET6,
                sin6_addr: IN6_ADDR::from(address),
                ..Default::default()
            },
        },
    }
}

/// The interface the system routes `destination` through now, which is the
/// physical one before the tunnel's routes exist.
fn best_interface(destination: IpAddr) -> Result<u32, TunnelError> {
    let destination = sockaddr(destination);
    let mut index = 0;
    // SAFETY: `destination` is a valid socket address for the call, which
    // reads it as a `SOCKADDR` of its own family.
    let status = unsafe {
        GetBestInterfaceEx(
            std::ptr::from_ref(&destination).cast::<SOCKADDR>(),
            &raw mut index,
        )
    };
    check("finding the physical interface", WIN32_ERROR(status))?;
    Ok(index)
}

/// A route the platform added, removed on teardown.
struct Route(MIB_IPFORWARD_ROW2);

/// An address the platform added, removed on teardown.
struct Address(MIB_UNICASTIPADDRESS_ROW);

/// What the platform installed on one adapter.
struct Adapter {
    device: TunDevice,
    luid: NET_LUID_LH,
    guid: GUID,
    index: u32,
    addresses: Vec<Address>,
    routes: Vec<Route>,
}

/// The Windows platform: the adapter, once created, and what the host set
/// up for it, undone by [`WindowsPlatform::teardown`].
pub struct WindowsPlatform {
    adapter: Option<Adapter>,
    physical: Protector,
    path: tokio::sync::watch::Receiver<waterkit_system::ConnectivityInfo>,
    secret: Option<String>,
    options: ProfileOptions,
    nrpt: Nrpt,
    firewall: Option<Firewall>,
}

// SAFETY: the IP Helper rows are plain data; nothing in the platform is tied
// to the thread that created it.
unsafe impl Send for WindowsPlatform {}

impl WindowsPlatform {
    pub(crate) fn new(
        path: tokio::sync::watch::Receiver<waterkit_system::ConnectivityInfo>,
        secret: Option<String>,
        options: ProfileOptions,
    ) -> Result<Self, TunnelError> {
        // A public address of each family finds its default route; it is
        // only looked up, never contacted.
        let ipv4 = best_interface(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)))?;
        let ipv6 = best_interface(IpAddr::V6(Ipv6Addr::new(0x2606, 0x4700, 0, 0, 0, 0, 0, 0x1111)))
            .unwrap_or(0);
        Ok(Self {
            adapter: None,
            physical: Protector::new(ipv4, ipv6),
            path,
            secret,
            options,
            nrpt: Nrpt::default(),
            firewall: None,
        })
    }

    fn create_adapter(&self, settings: &TunnelSettings) -> Result<Adapter, TunnelError> {
        let mut builder = tun_rs::DeviceBuilder::new().name(ADAPTER_NAME);
        if let Some(mtu) = settings.mtu_value() {
            builder = builder.mtu(mtu);
        }
        let device = builder
            .build_async()
            .map_err(|error| platform_error("creating the Wintun adapter", error))?;
        let index = device
            .if_index()
            .map_err(|error| platform_error("reading the adapter's index", error))?;
        let mut luid = NET_LUID_LH::default();
        let mut guid = GUID::default();
        // SAFETY: out-parameters the calls fill.
        unsafe {
            check("reading the adapter's LUID", ConvertInterfaceIndexToLuid(index, &raw mut luid))?;
            check("reading the adapter's GUID", ConvertInterfaceLuidToGuid(&raw const luid, &raw mut guid))?;
        }
        Ok(Adapter {
            device: TunDevice {
                device: Arc::new(device),
            },
            luid,
            guid,
            index,
            addresses: Vec::new(),
            routes: Vec::new(),
        })
    }

    /// Replaces the adapter's addresses, routes and DNS with `settings`'.
    fn apply(adapter: &mut Adapter, settings: &TunnelSettings) -> Result<(), TunnelError> {
        clear(adapter);
        for network in settings.addresses() {
            let mut row = MIB_UNICASTIPADDRESS_ROW::default();
            // SAFETY: the row is initialised, then filled, before the call
            // reads it.
            unsafe { InitializeUnicastIpAddressEntry(&raw mut row) };
            row.InterfaceLuid = adapter.luid;
            row.Address = sockaddr(network.addr());
            row.OnLinkPrefixLength = network.prefix_len();
            // SAFETY: a fully initialised row.
            let status = unsafe { CreateUnicastIpAddressEntry(&raw const row) };
            if status != ERROR_OBJECT_ALREADY_EXISTS {
                check("adding an address", status)?;
            }
            adapter.addresses.push(Address(row));
        }
        for network in split_default(settings.routes()) {
            add_route(adapter, network, None)?;
        }
        for &network in settings.excluded_routes() {
            // An excluded prefix goes through the physical interface the
            // system picks for it, ahead of the tunnel's routes.
            let index = best_interface(network.addr())?;
            let mut luid = NET_LUID_LH::default();
            // SAFETY: an out-parameter the call fills.
            check("reading an interface's LUID", unsafe {
                ConvertInterfaceIndexToLuid(index, &raw mut luid)
            })?;
            add_route(adapter, network, Some(luid))?;
        }
        Self::apply_dns(adapter, settings)
    }

    fn apply_dns(adapter: &Adapter, settings: &TunnelSettings) -> Result<(), TunnelError> {
        let Some(dns) = settings.dns_settings() else {
            return Ok(());
        };
        let mut servers: Vec<u16> = dns
            .servers()
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(",")
            .encode_utf16()
            .chain([0])
            .collect();
        let mut search: Vec<u16> = dns.search().join(",").encode_utf16().chain([0]).collect();
        let settings = DNS_INTERFACE_SETTINGS {
            Version: DNS_INTERFACE_SETTINGS_VERSION1,
            Flags: u64::from(DNS_SETTING_NAMESERVER | DNS_SETTING_SEARCHLIST),
            NameServer: PWSTR(servers.as_mut_ptr()),
            SearchList: PWSTR(search.as_mut_ptr()),
            ..Default::default()
        };
        // SAFETY: the strings outlive the call, which copies them.
        check("setting the adapter's DNS", unsafe {
            SetInterfaceDnsSettings(adapter.guid, &raw const settings)
        })
    }
}

fn add_route(
    adapter: &mut Adapter,
    network: IpNet,
    through: Option<NET_LUID_LH>,
) -> Result<(), TunnelError> {
    let mut row = MIB_IPFORWARD_ROW2::default();
    // SAFETY: the row is initialised, then filled, before the call reads it.
    unsafe { InitializeIpForwardEntry(&raw mut row) };
    row.InterfaceLuid = through.unwrap_or(adapter.luid);
    row.DestinationPrefix.Prefix = sockaddr(network.network());
    row.DestinationPrefix.PrefixLength = network.prefix_len();
    // An on-link next hop of the family's unspecified address.
    row.NextHop = sockaddr(match network {
        IpNet::V4(_) => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        IpNet::V6(_) => IpAddr::V6(Ipv6Addr::UNSPECIFIED),
    });
    row.Metric = TUNNEL_METRIC;
    row.Protocol = MIB_IPPROTO_NETMGMT;
    // SAFETY: a fully initialised row.
    let status = unsafe { CreateIpForwardEntry2(&raw const row) };
    if status != ERROR_OBJECT_ALREADY_EXISTS {
        check("adding a route", status)?;
    }
    adapter.routes.push(Route(row));
    Ok(())
}

/// Splits each default route into its two halves, which win over the
/// physical default route by being more specific, whatever its metric.
fn split_default(routes: &[IpNet]) -> Vec<IpNet> {
    routes
        .iter()
        .flat_map(|route| match route {
            IpNet::V4(net) if net.prefix_len() == 0 => vec![
                IpNet::V4(ipnet::Ipv4Net::new_assert(Ipv4Addr::UNSPECIFIED, 1)),
                IpNet::V4(ipnet::Ipv4Net::new_assert(Ipv4Addr::new(128, 0, 0, 0), 1)),
            ],
            IpNet::V6(net) if net.prefix_len() == 0 => vec![
                IpNet::V6(ipnet::Ipv6Net::new_assert(Ipv6Addr::UNSPECIFIED, 1)),
                IpNet::V6(ipnet::Ipv6Net::new_assert(Ipv6Addr::new(0x8000, 0, 0, 0, 0, 0, 0, 0), 1)),
            ],
            route => vec![*route],
        })
        .collect()
}

/// Removes every address and route `adapter` carries from this platform.
fn clear(adapter: &mut Adapter) {
    for Route(row) in adapter.routes.drain(..) {
        // SAFETY: a row this platform created.
        let status = unsafe { DeleteIpForwardEntry2(&raw const row) };
        if status != NO_ERROR {
            tracing::warn!(status = status.0, "removing a route failed");
        }
    }
    for Address(row) in adapter.addresses.drain(..) {
        // SAFETY: a row this platform created.
        let status = unsafe { DeleteUnicastIpAddressEntry(&raw const row) };
        if status != NO_ERROR {
            tracing::warn!(status = status.0, "removing an address failed");
        }
    }
}

impl WindowsPlatform {
    pub(crate) fn teardown(&mut self) {
        if let Some(mut adapter) = self.adapter.take() {
            clear(&mut adapter);
        }
        self.nrpt.clear();
        self.firewall = None;
    }
}

impl crate::service::ServicePlatform for WindowsPlatform {
    async fn open(
        path: tokio::sync::watch::Receiver<waterkit_system::ConnectivityInfo>,
        secret: Option<String>,
        options: ProfileOptions,
    ) -> Result<Self, TunnelError> {
        Self::new(path, secret, options)
    }

    async fn teardown(&mut self) {
        Self::teardown(self);
    }
}

impl Platform for WindowsPlatform {
    type Device = TunDevice;

    async fn establish(&mut self, settings: &TunnelSettings) -> Result<TunDevice, TunnelError> {
        let mut adapter = match self.adapter.take() {
            Some(adapter) => adapter,
            None => self.create_adapter(settings)?,
        };
        let applied = Self::apply(&mut adapter, settings);
        let (index, guid, device) = (adapter.index, adapter.guid, adapter.device.clone());
        // Kept even when applying failed, so teardown removes what was added.
        self.adapter = Some(adapter);
        applied?;
        self.nrpt.apply(guid, settings)?;
        if self.options.block_outside_tunnel {
            let firewall = match self.firewall.take() {
                Some(firewall) => firewall,
                None => Firewall::open()?,
            };
            firewall.apply(index, self.options.allow_lan)?;
            self.firewall = Some(firewall);
        }
        Ok(device)
    }

    fn network(&self) -> Network {
        Network::new(
            self.physical.clone(),
            self.path.borrow().clone(),
            self.secret.clone(),
        )
    }
}

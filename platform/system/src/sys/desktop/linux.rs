//! Linux connectivity.
//!
//! `NetworkManager` is the source wherever it runs: it owns the interfaces it
//! manages and runs its own internet connectivity check, so its answer is the
//! one the desktop shows. A system without it — a `systemd-networkd` server, a
//! container, a sandbox without a system bus — has nothing above the kernel
//! that holds the network state, so there the kernel's interface and route
//! tables are the source. Which source applies is decided by what the system
//! has before any network state is queried. A query that fails is an error,
//! never a cue to ask the other source.

use crate::sys::network::{kernel, network_manager};
use crate::{ConnectionType, SystemError};
use std::io;
use std::path::Path;
use zbus::Connection;
use zbus::address::transport::{Transport, UnixSocket};
use zbus::connection::Builder;
use zbus::fdo::{DBusProxy, PropertiesProxy};
use zbus::names::{InterfaceName, WellKnownName};

/// The D-Bus name `NetworkManager` owns on the system bus.
const NM_SERVICE: &str = "org.freedesktop.NetworkManager";
/// `NetworkManager`'s root object.
const NM_PATH: &str = "/org/freedesktop/NetworkManager";
/// The interface carrying `State` and `PrimaryConnectionType`.
const NM_INTERFACE: &str = "org.freedesktop.NetworkManager";

/// Where this system's network state lives.
enum Source {
    /// `NetworkManager`, reached over this system bus connection.
    NetworkManager(Connection),
    /// The kernel's interface and route tables.
    Kernel,
}

/// The network a Linux connection runs over.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum NetworkId {
    /// `NetworkManager`'s primary active connection, an object it creates
    /// for each activation of a connection.
    ActiveConnection(String),
    /// The default route the kernel sends internet traffic through.
    Route(kernel::Route),
}

pub async fn current() -> Result<(ConnectionType, Option<NetworkId>), SystemError> {
    match source().await? {
        Source::NetworkManager(bus) => {
            tracing::debug!("reading connectivity from NetworkManager");
            network_manager_current(&bus).await
        }
        Source::Kernel => {
            tracing::debug!("NetworkManager is not running; reading connectivity from the kernel");
            let (transport, route) = kernel::internet(&SystemFiles)?;
            Ok((transport, route.map(NetworkId::Route)))
        }
    }
}

/// `NetworkManager` when it runs on the system bus, the kernel otherwise.
async fn source() -> Result<Source, SystemError> {
    let address = zbus::Address::system().map_err(|error| {
        SystemError::Platform(format!("resolving the system bus address: {error}"))
    })?;
    // A system without a bus daemon has no socket at the bus address, and
    // without a bus there is no NetworkManager.
    if let Transport::Unix(unix) = address.transport()
        && let UnixSocket::File(socket) = unix.path()
        && !socket.try_exists().map_err(|error| {
            SystemError::Platform(format!(
                "inspecting the system bus socket {}: {error}",
                socket.display()
            ))
        })?
    {
        return Ok(Source::Kernel);
    }

    let bus = Builder::address(address)
        .build()
        .await
        .map_err(|error| SystemError::Platform(format!("connecting to the system bus: {error}")))?;
    let asking = |error: &dyn std::fmt::Display| {
        SystemError::Platform(format!(
            "asking the system bus whether NetworkManager runs: {error}"
        ))
    };
    let running = DBusProxy::new(&bus)
        .await
        .map_err(|error| asking(&error))?
        .name_has_owner(WellKnownName::from_static_str_unchecked(NM_SERVICE).into())
        .await
        .map_err(|error| asking(&error))?;
    Ok(if running {
        Source::NetworkManager(bus)
    } else {
        Source::Kernel
    })
}

async fn network_manager_current(
    bus: &Connection,
) -> Result<(ConnectionType, Option<NetworkId>), SystemError> {
    let failed = |error: &dyn std::fmt::Display| {
        SystemError::Platform(format!("reading NetworkManager's state: {error}"))
    };
    let properties = PropertiesProxy::builder(bus)
        .destination(NM_SERVICE)
        .path(NM_PATH)
        .build()
        .await
        .map_err(|error| failed(&error))?;
    // One call, so the state and the primary connection describe the same
    // moment.
    let mut all = properties
        .get_all(InterfaceName::from_static_str_unchecked(NM_INTERFACE))
        .await
        .map_err(|error| failed(&error))?;
    let mut take = |name: &str| {
        all.remove(name)
            .ok_or_else(|| failed(&format!("no {name} property")))
    };
    let state = take("State")?;
    let primary_connection_type = take("PrimaryConnectionType")?;
    let primary_connection = take("PrimaryConnection")?;
    let transport = network_manager::transport(
        u32::try_from(state).map_err(|error| failed(&format!("State: {error}")))?,
        &String::try_from(primary_connection_type)
            .map_err(|error| failed(&format!("PrimaryConnectionType: {error}")))?,
    )?;
    let primary_connection = zbus::zvariant::OwnedObjectPath::try_from(primary_connection)
        .map_err(|error| failed(&format!("PrimaryConnection: {error}")))?;
    // `NetworkManager` reports no primary connection as the path `/`.
    let network = (transport != ConnectionType::None && primary_connection.as_str() != "/")
        .then(|| NetworkId::ActiveConnection(primary_connection.as_str().to_owned()));
    Ok((transport, network))
}

/// The real `/proc` and `/sys`.
#[derive(Debug)]
struct SystemFiles;

impl kernel::KernelFiles for SystemFiles {
    fn read(&self, path: &Path) -> io::Result<String> {
        std::fs::read_to_string(path)
    }

    fn exists(&self, path: &Path) -> io::Result<bool> {
        path.try_exists()
    }
}

/// rtnetlink multicast groups (`RTMGRP_*`, `linux/rtnetlink.h`): links,
/// IPv4 and IPv6 addresses, and IPv4 and IPv6 routes.
const RTNETLINK_GROUPS: u32 = 0x1 | 0x10 | 0x40 | 0x100 | 0x400;

/// Signals sent whenever the network state the active source reads changes:
/// `NetworkManager`'s properties, or the kernel's links, addresses and routes.
pub async fn watch()
-> Result<impl futures::Stream<Item = Result<(), SystemError>> + Send + 'static, SystemError> {
    use futures::StreamExt as _;
    Ok(match source().await? {
        Source::NetworkManager(bus) => network_manager_watch(bus).await?.left_stream(),
        Source::Kernel => kernel_watch()?.right_stream(),
    })
}

async fn network_manager_watch(
    bus: Connection,
) -> Result<impl futures::Stream<Item = Result<(), SystemError>> + Send + 'static, SystemError> {
    use futures::StreamExt as _;
    let failed = |error: &dyn std::fmt::Display| {
        SystemError::Platform(format!("watching NetworkManager's state: {error}"))
    };
    let properties = PropertiesProxy::builder(&bus)
        .destination(NM_SERVICE)
        .path(NM_PATH)
        .build()
        .await
        .map_err(|error| failed(&error))?;
    let changes = properties
        .receive_properties_changed()
        .await
        .map_err(|error| failed(&error))?;
    // The stream holds the proxy, which holds the bus connection.
    Ok(changes.filter_map(|signal| {
        let ours = signal
            .args()
            .is_ok_and(|args| args.interface_name.as_str() == NM_INTERFACE);
        futures::future::ready(ours.then_some(Ok(())))
    }))
}

fn kernel_watch()
-> Result<impl futures::Stream<Item = Result<(), SystemError>> + Send + 'static, SystemError> {
    use rustix::net::{AddressFamily, SocketFlags, SocketType, netlink::SocketAddrNetlink};
    fn failed(call: &str, error: &dyn std::fmt::Display) -> SystemError {
        SystemError::Platform(format!("{call} on an rtnetlink socket failed: {error}"))
    }
    // `None` selects `NETLINK_ROUTE`.
    let socket = rustix::net::socket_with(
        AddressFamily::NETLINK,
        SocketType::RAW,
        SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
        None,
    )
    .map_err(|error| failed("socket", &error))?;
    rustix::net::bind(&socket, &SocketAddrNetlink::new(0, RTNETLINK_GROUPS))
        .map_err(|error| failed("bind", &error))?;
    let socket = async_io::Async::new(socket).map_err(|error| failed("registering", &error))?;
    Ok(futures::stream::unfold(socket, |socket| async move {
        // Only the arrival matters; a message longer than the buffer is
        // truncated, which is harmless here.
        let mut message = [0_u8; 4096];
        let read = socket
            .read_with(|fd| match rustix::io::read(fd, &mut message) {
                // `NOBUFS`: the kernel dropped notifications because they
                // arrived faster than they were read; the state changed all
                // the same.
                Ok(_) | Err(rustix::io::Errno::NOBUFS) => Ok(()),
                Err(error) => Err(io::Error::from(error)),
            })
            .await
            .map_err(|error| failed("read", &error));
        Some((read, socket))
    }))
}

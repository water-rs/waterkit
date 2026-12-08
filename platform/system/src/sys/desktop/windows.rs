//! Windows connectivity.
//!
//! The Network List Manager is Windows' own judgement of whether the machine
//! reaches the internet, the same one the taskbar shows. It does not name the
//! transport, so when it reports internet connectivity the IP Helper adapter
//! table supplies the type of the adapter that carries it.

use crate::sys::network::adapters::{self, Adapter};
use crate::{ConnectionType, SystemError};
use windows::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_NO_DATA, NO_ERROR, WIN32_ERROR};
use windows::Win32::NetworkManagement::IpHelper::{
    GAA_FLAG_INCLUDE_GATEWAYS, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER,
    GAA_FLAG_SKIP_FRIENDLY_NAME, GAA_FLAG_SKIP_MULTICAST, GetAdaptersAddresses,
    IP_ADAPTER_ADDRESSES_LH,
};
use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
use windows::Win32::Networking::NetworkListManager::{
    INetworkListManager, NLM_CONNECTIVITY_IPV4_INTERNET, NLM_CONNECTIVITY_IPV6_INTERNET,
    NetworkListManager,
};
use windows::Win32::Networking::WinSock::{AF_INET, AF_INET6, AF_UNSPEC};
use windows::Win32::System::Com::{
    CLSCTX_ALL, CO_MTA_USAGE_COOKIE, CoCreateInstance, CoDecrementMTAUsage, CoIncrementMTAUsage,
};

/// The adapter table size Microsoft recommends starting with, which holds a
/// typical machine's table in one call.
const INITIAL_ADAPTER_TABLE_BYTES: u32 = 15 * 1024;

#[expect(
    clippy::unused_async,
    reason = "the public signature is async on every desktop platform; Windows resolves synchronously"
)]
/// The network a Windows connection runs over: the internet adapter and the
/// network it is connected to.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct NetworkId {
    adapter: u32,
    network: u128,
}

pub async fn current() -> Result<(ConnectionType, Option<NetworkId>), SystemError> {
    if !connected_to_internet()? {
        return Ok((ConnectionType::None, None));
    }
    let (transport, adapter) = adapters::internet(&adapter_table()?)?;
    Ok((
        transport,
        Some(NetworkId {
            adapter: adapter.index,
            network: adapter.network,
        }),
    ))
}

fn connected_to_internet() -> Result<bool, SystemError> {
    // The calling thread may never have initialised COM; keeping the
    // process's multithreaded apartment alive for the call lets it use COM
    // either way, without changing the apartment of a thread that has one.
    let _apartment = MultithreadedApartment::enter()?;
    // SAFETY: COM is usable on this thread for as long as `_apartment` lives.
    let manager: INetworkListManager =
        unsafe { CoCreateInstance(&NetworkListManager, None, CLSCTX_ALL) }.map_err(|error| {
            SystemError::Platform(format!("creating the Network List Manager: {error}"))
        })?;
    // SAFETY: `manager` is a live Network List Manager.
    let connectivity = unsafe { manager.GetConnectivity() }.map_err(|error| {
        SystemError::Platform(format!(
            "INetworkListManager::GetConnectivity failed: {error}"
        ))
    })?;
    Ok(connectivity.0 & (NLM_CONNECTIVITY_IPV4_INTERNET.0 | NLM_CONNECTIVITY_IPV6_INTERNET.0) != 0)
}

/// A hold on the process's multithreaded apartment.
#[derive(Debug)]
struct MultithreadedApartment(CO_MTA_USAGE_COOKIE);

impl MultithreadedApartment {
    fn enter() -> Result<Self, SystemError> {
        // SAFETY: the cookie is released exactly once, in `drop`.
        unsafe { CoIncrementMTAUsage() }
            .map(Self)
            .map_err(|error| SystemError::Platform(format!("CoIncrementMTAUsage failed: {error}")))
    }
}

impl Drop for MultithreadedApartment {
    fn drop(&mut self) {
        // SAFETY: the cookie came from `CoIncrementMTAUsage` and is released
        // only here.
        if let Err(error) = unsafe { CoDecrementMTAUsage(self.0) } {
            tracing::error!(%error, "CoDecrementMTAUsage failed");
        }
    }
}

/// The adapters `GetAdaptersAddresses` reports, with their default gateways.
fn adapter_table() -> Result<Vec<Adapter>, SystemError> {
    let flags = GAA_FLAG_INCLUDE_GATEWAYS
        | GAA_FLAG_SKIP_ANYCAST
        | GAA_FLAG_SKIP_MULTICAST
        | GAA_FLAG_SKIP_DNS_SERVER
        | GAA_FLAG_SKIP_FRIENDLY_NAME;
    let mut size = INITIAL_ADAPTER_TABLE_BYTES;
    // `u64` elements give the buffer the alignment the adapter records need.
    let mut buffer: Vec<u64>;
    loop {
        buffer = vec![0; (size as usize).div_ceil(size_of::<u64>())];
        // SAFETY: `buffer` holds at least `size` bytes, aligned for
        // `IP_ADAPTER_ADDRESSES_LH`.
        let status = WIN32_ERROR(unsafe {
            GetAdaptersAddresses(
                u32::from(AF_UNSPEC.0),
                flags,
                None,
                Some(buffer.as_mut_ptr().cast()),
                &raw mut size,
            )
        });
        match status {
            NO_ERROR => break,
            // The table outgrew the buffer; `size` now holds the size it
            // needs.
            ERROR_BUFFER_OVERFLOW => {}
            // No adapter has an address.
            ERROR_NO_DATA => return Ok(Vec::new()),
            error => {
                return Err(SystemError::Platform(format!(
                    "GetAdaptersAddresses failed: {}",
                    windows::core::Error::from(error.to_hresult())
                )));
            }
        }
    }

    let mut table = Vec::new();
    let mut cursor = buffer.as_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
    // SAFETY: `GetAdaptersAddresses` filled `buffer` with a linked list of
    // adapter records whose pointers all point into `buffer`, which outlives
    // this walk.
    while let Some(adapter) = unsafe { cursor.as_ref() } {
        let (mut ipv4_gateway, mut ipv6_gateway) = (false, false);
        let mut gateway = adapter.FirstGatewayAddress;
        // SAFETY: as above, for the adapter's gateway list.
        while let Some(entry) = unsafe { gateway.as_ref() } {
            // SAFETY: every gateway entry carries a socket address.
            let family = unsafe { (*entry.Address.lpSockaddr).sa_family };
            ipv4_gateway |= family == AF_INET;
            ipv6_gateway |= family == AF_INET6;
            gateway = entry.Next;
        }
        table.push(Adapter {
            // SAFETY: `IfIndex` is the union's interpretation
            // `GetAdaptersAddresses` writes (`IP_ADAPTER_ADDRESSES_LH`).
            index: unsafe { adapter.Anonymous1.Anonymous.IfIndex },
            network: adapter.NetworkGuid.to_u128(),
            if_type: adapter.IfType,
            up: adapter.OperStatus == IfOperStatusUp,
            ipv4_gateway_metric: ipv4_gateway.then_some(adapter.Ipv4Metric),
            ipv6_gateway_metric: ipv6_gateway.then_some(adapter.Ipv6Metric),
        });
        cursor = adapter.Next;
    }
    Ok(table)
}

/// One IP Helper change registration; dropping it cancels the registration.
/// `CancelMibChangeNotify2` returns only after in-flight callbacks finish, so
/// the shared sender outlives every callback that can read it.
struct Registration(windows::Win32::Foundation::HANDLE);

// SAFETY: a notification handle is a plain kernel handle, cancellable from any
// thread.
unsafe impl Send for Registration {}

impl Drop for Registration {
    fn drop(&mut self) {
        // SAFETY: the handle came from a successful `Notify*` call and is
        // cancelled exactly once.
        let status =
            unsafe { windows::Win32::NetworkManagement::IpHelper::CancelMibChangeNotify2(self.0) };
        if status != NO_ERROR {
            tracing::error!(status = status.0, "CancelMibChangeNotify2 failed");
        }
    }
}

/// Signals sent whenever an IP interface, a route, or the system's
/// connectivity hint changes.
pub struct Watch {
    // Declared before `sender` so the registrations are cancelled, and their
    // callbacks drained, before the sender they point at is freed.
    _registrations: Vec<Registration>,
    _sender: Box<futures::channel::mpsc::UnboundedSender<()>>,
    signals: futures::channel::mpsc::UnboundedReceiver<()>,
}

impl futures::Stream for Watch {
    type Item = Result<(), SystemError>;

    fn poll_next(
        mut self: core::pin::Pin<&mut Self>,
        cx: &mut core::task::Context<'_>,
    ) -> core::task::Poll<Option<Self::Item>> {
        use futures::StreamExt as _;
        self.signals
            .poll_next_unpin(cx)
            .map(|signal| signal.map(Ok))
    }
}

/// Wakes the watch from an IP Helper callback.
///
/// # Safety
///
/// `context` is the `UnboundedSender` a live [`Watch`] owns.
unsafe fn signal(context: *const core::ffi::c_void) {
    // SAFETY: guaranteed by the caller.
    let sender = unsafe { &*context.cast::<futures::channel::mpsc::UnboundedSender<()>>() };
    let _ = sender.unbounded_send(());
}

unsafe extern "system" fn interface_changed(
    context: *const core::ffi::c_void,
    _row: *const windows::Win32::NetworkManagement::IpHelper::MIB_IPINTERFACE_ROW,
    _kind: windows::Win32::NetworkManagement::IpHelper::MIB_NOTIFICATION_TYPE,
) {
    // SAFETY: registered with a `Watch`'s sender as the context.
    unsafe { signal(context) };
}

unsafe extern "system" fn route_changed(
    context: *const core::ffi::c_void,
    _row: *const windows::Win32::NetworkManagement::IpHelper::MIB_IPFORWARD_ROW2,
    _kind: windows::Win32::NetworkManagement::IpHelper::MIB_NOTIFICATION_TYPE,
) {
    // SAFETY: registered with a `Watch`'s sender as the context.
    unsafe { signal(context) };
}

unsafe extern "system" fn connectivity_hint_changed(
    context: *const core::ffi::c_void,
    _hint: windows::Win32::Networking::WinSock::NL_NETWORK_CONNECTIVITY_HINT,
) {
    // SAFETY: registered with a `Watch`'s sender as the context.
    unsafe { signal(context) };
}

#[expect(
    clippy::unused_async,
    reason = "the desktop watch signature is async because Linux connects to the system bus"
)]
pub async fn watch() -> Result<Watch, SystemError> {
    use windows::Win32::NetworkManagement::IpHelper::{
        NotifyIpInterfaceChange, NotifyNetworkConnectivityHintChange, NotifyRouteChange2,
    };
    let (sender, signals) = futures::channel::mpsc::unbounded();
    let sender = Box::new(sender);
    let context: *const core::ffi::c_void = (&raw const *sender).cast();
    let mut registrations = Vec::with_capacity(3);
    let check = |call: &str, status: WIN32_ERROR| {
        if status == NO_ERROR {
            Ok(())
        } else {
            Err(SystemError::Platform(format!(
                "{call} failed: {}",
                windows::core::Error::from(status.to_hresult())
            )))
        }
    };
    let mut handle = windows::Win32::Foundation::HANDLE::default();
    // SAFETY: `context` points at the boxed sender `Watch` keeps alive until
    // every registration is cancelled.
    check("NotifyIpInterfaceChange", unsafe {
        NotifyIpInterfaceChange(
            AF_UNSPEC,
            Some(interface_changed),
            Some(context),
            false,
            &raw mut handle,
        )
    })?;
    registrations.push(Registration(handle));
    let mut handle = windows::Win32::Foundation::HANDLE::default();
    // SAFETY: as above.
    check("NotifyRouteChange2", unsafe {
        NotifyRouteChange2(
            AF_UNSPEC,
            Some(route_changed),
            context,
            false,
            &raw mut handle,
        )
    })?;
    registrations.push(Registration(handle));
    let mut handle = windows::Win32::Foundation::HANDLE::default();
    // SAFETY: as above.
    check("NotifyNetworkConnectivityHintChange", unsafe {
        NotifyNetworkConnectivityHintChange(
            Some(connectivity_hint_changed),
            Some(context),
            false,
            &raw mut handle,
        )
    })?;
    registrations.push(Registration(handle));
    Ok(Watch {
        _registrations: registrations,
        _sender: sender,
        signals,
    })
}

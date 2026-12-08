//! `Network.framework` path monitoring via in-crate declarations of the
//! C functions used (`objc2-network` is unreleased and a git pin would drag a
//! second copy of `objc2`/`block2`/`objc2-encode` into every consumer).

use core::ffi::c_void;
use core::pin::Pin;
use core::task::{Context, Poll};
use core::time::Duration;
use std::ptr::NonNull;

use futures::channel::mpsc;
use futures::{Stream, StreamExt, future, stream};

use block2::{Block, RcBlock};
use dispatch2::{DispatchQueue, DispatchQueueAttr};
use objc2_foundation::{NSProcessInfo, NSProcessInfoThermalState};

use crate::{ConnectionType, ConnectivityInfo, SystemError, SystemLoad, ThermalState};

/// `nw_path_monitor_t` — opaque `Network.framework` object.
#[repr(C)]
struct NwPathMonitor {
    _private: [u8; 0],
}

/// `nw_path_t` — opaque `Network.framework` object.
#[repr(C)]
struct NwPath {
    _private: [u8; 0],
}

/// `nw_path_status_t` (Network/Headers/NWPathMonitor.h): the path cannot
/// reach the destination.
type NwPathStatusT = i32;
/// `nw_path_status_invalid = 0` — the path is in an invalid state.
#[expect(dead_code, reason = "full constant set documented for completeness")]
const NW_PATH_STATUS_INVALID: NwPathStatusT = 0;
/// `nw_path_status_satisfied = 1` — the path is ready for data transfer.
const NW_PATH_STATUS_SATISFIED: NwPathStatusT = 1;
/// `nw_path_status_unsatisfied = 2` — the interface cannot reach the
/// destination.
#[expect(dead_code, reason = "full constant set documented for completeness")]
const NW_PATH_STATUS_UNSATISFIED: NwPathStatusT = 2;
/// `nw_path_status_satisfiable = 3` — the path could satisfy if a route were
/// established (e.g. waiting on connectivity).
#[expect(dead_code, reason = "full constant set documented for completeness")]
const NW_PATH_STATUS_SATISFIABLE: NwPathStatusT = 3;

/// `nw_interface_type_t` (Network/Headers/NWPath.h): interface kinds a path
/// may use.
type NwInterfaceTypeT = i32;
/// `nw_interface_type_other = 0` — any interface not listed below.
#[expect(dead_code, reason = "full constant set documented for completeness")]
const NW_INTERFACE_TYPE_OTHER: NwInterfaceTypeT = 0;
/// `nw_interface_type_wifi = 1` — IEEE 802.11 wireless.
const NW_INTERFACE_TYPE_WIFI: NwInterfaceTypeT = 1;
/// `nw_interface_type_cellular = 2` — cellular radio.
const NW_INTERFACE_TYPE_CELLULAR: NwInterfaceTypeT = 2;
/// `nw_interface_type_wired = 3` — wired ethernet (also used for USB tethering
/// class links).
const NW_INTERFACE_TYPE_WIRED: NwInterfaceTypeT = 3;
/// `nw_interface_type_loopback = 4` — loopback interface.
#[expect(dead_code, reason = "full constant set documented for completeness")]
const NW_INTERFACE_TYPE_LOOPBACK: NwInterfaceTypeT = 4;

#[link(name = "Network", kind = "framework")]
unsafe extern "C-unwind" {
    fn nw_path_monitor_create() -> *mut NwPathMonitor;
    fn nw_path_monitor_set_queue(monitor: *mut NwPathMonitor, queue: &DispatchQueue);
    fn nw_path_monitor_set_update_handler(
        monitor: *mut NwPathMonitor,
        update_handler: &Block<dyn Fn(*mut c_void)>,
    );
    fn nw_path_monitor_start(monitor: *mut NwPathMonitor);
    fn nw_path_monitor_cancel(monitor: *mut NwPathMonitor);
    fn nw_path_get_status(path: *mut NwPath) -> NwPathStatusT;
    fn nw_path_uses_interface_type(path: *mut NwPath, interface_type: NwInterfaceTypeT) -> bool;
    /// `nw_release` (`nw_object.h`): releases a `Network.framework` object.
    fn nw_path_enumerate_interfaces(
        path: *mut NwPath,
        enumerate_block: &Block<dyn Fn(*mut c_void) -> u8 + '_>,
    );
    fn nw_path_enumerate_gateways(
        path: *mut NwPath,
        enumerate_block: &Block<dyn Fn(*mut c_void) -> u8 + '_>,
    );
    fn nw_interface_get_name(interface: *mut c_void) -> *const core::ffi::c_char;
    fn nw_endpoint_copy_address_string(endpoint: *mut c_void) -> *mut core::ffi::c_char;
    fn nw_release(object: *mut c_void);
}

unsafe extern "C" {
    fn free(pointer: *mut c_void);
}

/// The path's network: its first interface, the one traffic prefers
/// (`nw_path_enumerate_interfaces` lists them in order of preference), and
/// the gateways it routes through.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct NetworkId {
    interface: String,
    gateways: Vec<String>,
}

/// What an enumeration block returns: C `bool`, one byte holding 0 or 1,
/// which `u8` matches (objc2 gives `bool` no block encoding).
const STOP: u8 = 0;
const CONTINUE: u8 = 1;

/// Reads the network of a satisfied path.
fn read_network(path: *mut NwPath) -> NetworkId {
    let interface = std::cell::RefCell::new(String::new());
    let first_interface = block2::StackBlock::new(|candidate: *mut c_void| {
        // SAFETY: the enumeration passes a live `nw_interface_t`, whose name
        // is a NUL-terminated string it owns for the duration of the call.
        let name = unsafe { core::ffi::CStr::from_ptr(nw_interface_get_name(candidate)) };
        *interface.borrow_mut() = name.to_string_lossy().into_owned();
        STOP
    });
    let gateways = std::cell::RefCell::new(Vec::new());
    let every_gateway = block2::StackBlock::new(|endpoint: *mut c_void| {
        // SAFETY: the enumeration passes a live `nw_endpoint_t`; the copy is
        // a malloc'd NUL-terminated string, or null for an endpoint without
        // an address, which this call frees.
        unsafe {
            let address = nw_endpoint_copy_address_string(endpoint);
            if !address.is_null() {
                gateways.borrow_mut().push(
                    core::ffi::CStr::from_ptr(address)
                        .to_string_lossy()
                        .into_owned(),
                );
                free(address.cast());
            }
        }
        CONTINUE
    });
    // SAFETY: `path` is the live path the update handler received, and the
    // enumerations call their blocks synchronously before returning.
    unsafe {
        nw_path_enumerate_interfaces(path, &first_interface);
        nw_path_enumerate_gateways(path, &every_gateway);
    }
    NetworkId {
        interface: interface.into_inner(),
        gateways: gateways.into_inner(),
    }
}

unsafe extern "C-unwind" {
    /// `dispatch_async_f` (dispatch/queue.h, libSystem): schedules
    /// `work(context)` on `queue` — the function-pointer sibling of
    /// `dispatch_async`, usable where a block is not.
    fn dispatch_async_f(
        queue: &DispatchQueue,
        context: *mut c_void,
        work: extern "C-unwind" fn(*mut c_void),
    );
}

/// Cancels then releases a `nw_path_monitor_t`. Runs as a `dispatch_async_f`
/// work item on the monitor's own serial queue, so it never overlaps an update
/// handler invocation.
extern "C-unwind" fn release_path_monitor(context: *mut c_void) {
    // SAFETY: `context` is the `nw_path_monitor_t` a `PathMonitor` handed over
    // on drop; nothing else uses it afterwards.
    unsafe {
        nw_path_monitor_cancel(context.cast::<NwPathMonitor>());
        nw_release(context);
    }
}

/// A running `nw_path_monitor_t` and the serial queue its update handler runs
/// on. Dropping it cancels and releases the monitor on that queue.
struct PathMonitor {
    monitor: NonNull<NwPathMonitor>,
    queue: dispatch2::DispatchRetained<DispatchQueue>,
}

// SAFETY: `Network.framework` objects are reference-counted and their cancel
// and release calls are callable from any thread; the monitor is only touched
// again by the work item `Drop` schedules on its queue.
unsafe impl Send for PathMonitor {}

impl PathMonitor {
    /// Starts a monitor whose update handler passes each path's reading to
    /// `report`. `Network.framework` delivers the current path first.
    fn start(report: impl Fn(ConnectivityInfo) + Send + 'static) -> Result<Self, SystemError> {
        // SAFETY: a null return means monitor creation failed.
        let monitor = NonNull::new(unsafe { nw_path_monitor_create() })
            .ok_or_else(|| SystemError::Platform("nw_path_monitor_create returned null".into()))?;
        let queue = DispatchQueue::new("waterkit.system.connectivity", DispatchQueueAttr::SERIAL);
        let update_handler = RcBlock::new(move |path: *mut c_void| {
            let path = path.cast::<NwPath>();
            let (connection_type, is_connected) = read_path(path);
            let network = is_connected.then(|| read_network(path));
            report(ConnectivityInfo::new(
                connection_type,
                is_connected,
                network,
            ));
        });
        let ptr = monitor.as_ptr();
        // SAFETY: the monitor copies `update_handler` and invokes it only on
        // `queue`, which serialises the invocations.
        unsafe {
            nw_path_monitor_set_update_handler(ptr, &update_handler);
            nw_path_monitor_set_queue(ptr, &queue);
            nw_path_monitor_start(ptr);
        }
        Ok(Self { monitor, queue })
    }
}

impl Drop for PathMonitor {
    fn drop(&mut self) {
        // SAFETY: the work item takes over the monitor; `self` never touches
        // it again.
        unsafe {
            dispatch_async_f(
                &self.queue,
                self.monitor.as_ptr().cast(),
                release_path_monitor,
            );
        }
    }
}

/// The path monitor's readings, for as long as the stream lives.
struct PathChanges {
    _monitor: PathMonitor,
    readings: mpsc::UnboundedReceiver<ConnectivityInfo>,
}

impl Stream for PathChanges {
    type Item = Result<ConnectivityInfo, SystemError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.readings
            .poll_next_unpin(cx)
            .map(|reading| reading.map(Ok))
    }
}

pub fn connectivity_changes()
-> impl Stream<Item = Result<ConnectivityInfo, SystemError>> + Send + 'static {
    let (sender, readings) = mpsc::unbounded();
    match PathMonitor::start(move |info| {
        // A closed receiver means the stream is being dropped, which also
        // schedules the monitor's release.
        let _ = sender.unbounded_send(info);
    }) {
        Ok(monitor) => PathChanges {
            _monitor: monitor,
            readings,
        }
        .left_stream(),
        Err(error) => stream::once(future::ready(Err(error))).right_stream(),
    }
}

/// How far apart `load` takes its two CPU tick samples, matching the
/// `sysinfo::MINIMUM_CPU_UPDATE_INTERVAL` the desktop path waits between its
/// own samples.
const CPU_SAMPLE_INTERVAL: Duration = Duration::from_millis(200);

fn read_path(path: *mut NwPath) -> (ConnectionType, bool) {
    // SAFETY: `nw_path_monitor` invokes its update handler with a non-null
    // `nw_path_t` while the monitor runs; `nw_path_get_status` is a pure query.
    let status = unsafe { nw_path_get_status(path) };
    if status != NW_PATH_STATUS_SATISFIED {
        return (ConnectionType::None, false);
    }
    // SAFETY: `nw_path_uses_interface_type` is a pure query on the same path.
    let uses = |interface_type| unsafe { nw_path_uses_interface_type(path, interface_type) };
    let connection_type = if uses(NW_INTERFACE_TYPE_WIFI) {
        ConnectionType::Wifi
    } else if uses(NW_INTERFACE_TYPE_CELLULAR) {
        ConnectionType::Cellular
    } else if uses(NW_INTERFACE_TYPE_WIRED) {
        ConnectionType::Ethernet
    } else {
        ConnectionType::Other
    };
    (connection_type, true)
}

pub fn thermal_state() -> Result<Option<ThermalState>, SystemError> {
    match NSProcessInfo::processInfo().thermalState() {
        NSProcessInfoThermalState::Nominal => Ok(Some(ThermalState::Nominal)),
        NSProcessInfoThermalState::Fair => Ok(Some(ThermalState::Fair)),
        NSProcessInfoThermalState::Serious => Ok(Some(ThermalState::Serious)),
        NSProcessInfoThermalState::Critical => Ok(Some(ThermalState::Critical)),
        other => Err(SystemError::Platform(format!(
            "ProcessInfo reported unknown thermal state {}",
            other.0
        ))),
    }
}

pub async fn load() -> Result<SystemLoad, SystemError> {
    let cpu_usage = host_cpu_usage().await?;
    let memory_used = used_memory()?;
    let memory_total = NSProcessInfo::processInfo().physicalMemory();
    Ok(SystemLoad::new(Some(cpu_usage), memory_used, memory_total))
}

/// A Mach host call that returned something other than `KERN_SUCCESS`.
fn mach_failure(call: &str, code: libc::kern_return_t) -> SystemError {
    // SAFETY: `mach_error_string` returns a valid C string for any error code.
    let message = unsafe { std::ffi::CStr::from_ptr(libc::mach_error_string(code)) };
    SystemError::Platform(format!(
        "{call} failed: {} ({code})",
        message.to_string_lossy()
    ))
}

/// Reads one `host_statistics`-family record of type `T`.
fn host_statistics_call<T>(
    call: &str,
    flavor: libc::host_flavor_t,
    wide: bool,
) -> Result<T, SystemError> {
    // SAFETY: these stat structs are plain integers and fully overwritten by
    // the call; `MaybeUninit::zeroed` is a valid initialized value for them.
    let mut stats = unsafe { core::mem::MaybeUninit::<T>::zeroed().assume_init() };
    let mut count =
        libc::mach_msg_type_number_t::try_from(size_of::<T>() / size_of::<libc::integer_t>())
            .expect("stat structs are a few integer_t lanes");
    // SAFETY: `stats` is a `T` reinterpreted as `count` `integer_t` lanes,
    // exactly the layout the Mach call fills.
    let code = unsafe {
        let info = (&raw mut stats).cast::<libc::integer_t>();
        let host = mach2::mach_init::mach_host_self();
        if wide {
            libc::host_statistics64(host, flavor, info, &raw mut count)
        } else {
            libc::host_statistics(host, flavor, info, &raw mut count)
        }
    };
    if code == libc::KERN_SUCCESS {
        Ok(stats)
    } else {
        Err(mach_failure(call, code))
    }
}

/// Tick counters (user, system, idle, nice) since boot.
fn host_cpu_ticks() -> Result<[u64; 4], SystemError> {
    let info: libc::host_cpu_load_info = host_statistics_call(
        "host_statistics(HOST_CPU_LOAD_INFO)",
        libc::HOST_CPU_LOAD_INFO,
        false,
    )?;
    Ok(info.cpu_ticks.map(u64::from))
}

/// System-wide CPU usage across the sample window, or since boot if the
/// kernel's counters did not advance.
async fn host_cpu_usage() -> Result<f32, SystemError> {
    let first = host_cpu_ticks()?;
    futures_timer::Delay::new(CPU_SAMPLE_INTERVAL).await;
    let second = host_cpu_ticks()?;

    // The kernel's counters are 32-bit and wrap; a wrapping difference per
    // counter stays correct across one wrap.
    let since = core::array::from_fn(|i| second[i].wrapping_sub(first[i]));
    let elapsed = if since.iter().sum::<u64>() > 0 {
        since
    } else {
        second
    };
    let total = elapsed.iter().sum::<u64>();
    if total == 0 {
        return Err(SystemError::Platform(String::from(
            "host_statistics(HOST_CPU_LOAD_INFO) reported zero CPU ticks",
        )));
    }
    let idle = elapsed[libc::CPU_STATE_IDLE as usize];
    #[expect(
        clippy::cast_precision_loss,
        reason = "CPU ticks fit comfortably in an f32's range at any uptime"
    )]
    Ok((total - idle) as f32 / total as f32 * 100.0)
}

/// Used memory: active + wired + compressed pages (similar to Activity
/// Monitor).
fn used_memory() -> Result<u64, SystemError> {
    let stats: libc::vm_statistics64 = host_statistics_call(
        "host_statistics64(HOST_VM_INFO64)",
        libc::HOST_VM_INFO64,
        true,
    )?;
    // SAFETY: `vm_kernel_page_size` is a read-only export of the kernel's
    // fixed page size.
    let page_size = u64::try_from(unsafe { mach2::vm_page_size::vm_kernel_page_size })
        .expect("kernel page size fits u64");
    Ok((u64::from(stats.active_count)
        + u64::from(stats.wire_count)
        + u64::from(stats.compressor_page_count))
        * page_size)
}

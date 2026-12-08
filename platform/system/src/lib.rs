//! System information and status.
//!
//! Connectivity is continuous state: [`connectivity`] returns a
//! [`Connectivity`] whose [`Subscribed`] view follows every change, and
//! [`connectivity_changes`] yields the same values as a `Send` stream for
//! code without a home-thread executor, such as a background service.
//! `Subscribed<T>` is `!Send` and needs a `LocalExecutor` polling the thread
//! that created it, which such code does not have; the stream is the
//! documented exception to the workspace rule that continuous state is
//! `Subscribed`.
//!
//! [`thermal_state`] and [`load`] return the value at the moment of the call.
//!
//! Every query returns [`SystemError`] when the platform bridge fails. A value
//! the device does not offer at all is a typed outcome instead: an `Option`
//! that is `None`, such as [`thermal_state`] on a device without a thermal
//! service or [`SystemLoad::cpu_usage`] where the OS hides system-wide CPU
//! statistics from applications.
//!
//! # Android
//!
//! [`connectivity`] and [`connectivity_changes`] follow the default network,
//! which requires the application
//! manifest to declare `android.permission.ACCESS_NETWORK_STATE`; without it the
//! query fails with [`SystemError::Platform`].

#![warn(missing_docs)]
#![warn(missing_debug_implementations)]

mod sys;

use futures::{Stream, StreamExt, future};
use waterkit_core::{Subscribed, subscribed};

/// Failure while querying system information.
#[derive(Debug, Clone, thiserror::Error)]
#[non_exhaustive]
pub enum SystemError {
    /// The platform bridge failed; the message names the failing call and the
    /// platform's own description of the failure.
    #[error("system query failed: {0}")]
    Platform(String),
}

/// Type of network connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ConnectionType {
    /// Wi-Fi connection.
    Wifi,
    /// Cellular data connection.
    Cellular,
    /// Ethernet connection.
    Ethernet,
    /// Bluetooth connection.
    Bluetooth,
    /// VPN connection.
    Vpn,
    /// Other connection type.
    Other,
    /// No connection (offline).
    None,
}

/// The network a connection runs over.
///
/// It is opaque: two values compare equal only while the device stays on the
/// same network, so a move between two networks of the same type, one Wi-Fi
/// network to another, changes it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct NetworkId(sys::NetworkId);

/// Information about network connectivity.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ConnectivityInfo {
    connection_type: ConnectionType,
    is_connected: bool,
    network: Option<NetworkId>,
}

impl ConnectivityInfo {
    /// Create a new `ConnectivityInfo`.
    #[must_use]
    pub(crate) fn new(
        connection_type: ConnectionType,
        is_connected: bool,
        network: Option<sys::NetworkId>,
    ) -> Self {
        Self {
            connection_type,
            is_connected,
            network: network.map(NetworkId),
        }
    }

    /// The network the connection runs over; `None` offline.
    #[must_use]
    pub const fn network(&self) -> Option<&NetworkId> {
        self.network.as_ref()
    }

    /// The type of the current connection.
    #[must_use]
    pub const fn connection_type(&self) -> ConnectionType {
        self.connection_type
    }

    /// Whether the device is connected to the internet.
    #[must_use]
    pub const fn is_connected(&self) -> bool {
        self.is_connected
    }
}

/// Thermal state of the device.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ThermalState {
    /// Normal operating temperature.
    Nominal,
    /// Slightly elevated temperature.
    Fair,
    /// High temperature, performance may be throttled.
    Serious,
    /// Critical temperature, performance is significantly throttled.
    Critical,
}

/// Information about system load.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct SystemLoad {
    cpu_usage: Option<f32>,
    memory_used: u64,
    memory_total: u64,
}

impl SystemLoad {
    /// Create a new `SystemLoad`.
    #[must_use]
    pub(crate) const fn new(cpu_usage: Option<f32>, memory_used: u64, memory_total: u64) -> Self {
        Self {
            cpu_usage,
            memory_used,
            memory_total,
        }
    }

    /// System-wide CPU usage percentage (0.0 - 100.0).
    ///
    /// `None` when the platform does not expose system-wide CPU statistics to
    /// applications. That is always the case on Android, which has closed
    /// `/proc/stat` to applications since Android 8.
    #[must_use]
    pub const fn cpu_usage(&self) -> Option<f32> {
        self.cpu_usage
    }

    /// Amount of used memory in bytes.
    #[must_use]
    pub const fn memory_used(&self) -> u64 {
        self.memory_used
    }

    /// Total amount of memory in bytes.
    #[must_use]
    pub const fn memory_total(&self) -> u64 {
        self.memory_total
    }
}

/// The device's connectivity, followed as it changes.
///
/// Dropping it stops following: the platform listener is released.
#[derive(Debug)]
pub struct Connectivity {
    current: Subscribed<ConnectivityInfo>,
    _follow: executor_core::AnyExecutorTask<()>,
}

impl Connectivity {
    /// The current connectivity, updated on every change.
    #[must_use]
    pub const fn current(&self) -> &Subscribed<ConnectivityInfo> {
        &self.current
    }
}

/// Follows the device's connectivity.
///
/// Resolves once the platform reports the current state. A platform failure
/// while following is logged and ends the updates; the last value stays.
///
/// # Errors
///
/// Returns [`SystemError::Platform`] if the platform's network service cannot
/// be queried or watched.
///
/// # Panics
///
/// Panics if no `executor_core` global executor is set, or no `LocalExecutor`
/// polls the calling thread; inside a waterui app both are.
pub async fn connectivity() -> Result<Connectivity, SystemError> {
    let mut changes = Box::pin(connectivity_changes());
    let initial = changes
        .next()
        .await
        .expect("connectivity_changes yields the current state before ending")?;
    let (current, sink) = subscribed(initial);
    let follow = executor_core::spawn(async move {
        while let Some(change) = changes.next().await {
            match change {
                Ok(info) => sink.set(info),
                Err(error) => {
                    tracing::error!(%error, "connectivity updates stopped");
                    return;
                }
            }
        }
    });
    Ok(Connectivity {
        current,
        _follow: follow,
    })
}

/// The device's connectivity as a stream: the current state first, then
/// each value that differs from the one before it.
///
/// The platform listener lives as long as the stream. After an error item the
/// stream ends.
pub fn connectivity_changes()
-> impl Stream<Item = Result<ConnectivityInfo, SystemError>> + Send + 'static {
    sys::connectivity_changes()
        .scan(Follow::default(), |follow, change| {
            future::ready(match follow.next(change) {
                Step::End => None,
                Step::Skip => Some(None),
                Step::Yield(item) => Some(Some(item)),
            })
        })
        .filter_map(future::ready)
}

/// Deduplication and end-on-error state behind [`connectivity_changes`].
#[derive(Debug, Default)]
struct Follow {
    last: Option<ConnectivityInfo>,
    ended: bool,
}

/// What [`Follow`] does with one platform reading.
#[derive(Debug)]
enum Step {
    /// The stream already yielded an error; it ends.
    End,
    /// The reading equals the last one yielded.
    Skip,
    Yield(Result<ConnectivityInfo, SystemError>),
}

impl Follow {
    fn next(&mut self, change: Result<ConnectivityInfo, SystemError>) -> Step {
        if self.ended {
            return Step::End;
        }
        match change {
            Ok(info) if self.last.as_ref() == Some(&info) => Step::Skip,
            Ok(info) => {
                self.last = Some(info.clone());
                Step::Yield(Ok(info))
            }
            Err(error) => {
                self.ended = true;
                Step::Yield(Err(error))
            }
        }
    }
}

/// Snapshot of the current thermal state.
///
/// `None` when the device reports no thermal state: Android before API level 29
/// has no thermal status, and a desktop without temperature sensors has nothing
/// to derive one from.
///
/// # Errors
///
/// Returns [`SystemError::Platform`] if the platform's thermal service cannot be
/// queried or reports a state this crate does not know.
pub fn thermal_state() -> Result<Option<ThermalState>, SystemError> {
    sys::thermal_state()
}

/// Snapshot of the current CPU / memory load.
///
/// # Errors
///
/// Returns [`SystemError::Platform`] if the platform's CPU or memory statistics
/// cannot be read.
pub async fn load() -> Result<SystemLoad, SystemError> {
    sys::load().await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(connection_type: ConnectionType) -> ConnectivityInfo {
        ConnectivityInfo::new(
            connection_type,
            connection_type != ConnectionType::None,
            None,
        )
    }

    #[test]
    fn follow_skips_repeats_and_ends_after_an_error() {
        let mut follow = Follow::default();
        assert!(matches!(
            follow.next(Ok(info(ConnectionType::Wifi))),
            Step::Yield(Ok(_))
        ));
        assert!(matches!(
            follow.next(Ok(info(ConnectionType::Wifi))),
            Step::Skip
        ));
        assert!(matches!(
            follow.next(Ok(info(ConnectionType::Cellular))),
            Step::Yield(Ok(reading)) if reading.connection_type() == ConnectionType::Cellular
        ));
        assert!(matches!(
            follow.next(Err(SystemError::Platform("lost".into()))),
            Step::Yield(Err(_))
        ));
        assert!(matches!(
            follow.next(Ok(info(ConnectionType::Wifi))),
            Step::End
        ));
    }
}

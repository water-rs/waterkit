//! Platform-specific clipboard backend implementations.

use crate::content::ClipboardEvent;
use crate::error::ClipboardError;
use std::sync::{Arc, Mutex};

// The paths a file write accepts, for every backend that builds file URLs
#[cfg(any(
    target_vendor = "apple",
    target_os = "android",
    target_os = "linux",
    all(test, unix)
))]
mod file_path;

// Windows uses the Win32 clipboard API directly; its pure-Rust CF_HTML and DIB
// codecs also compile under `#[cfg(test)]` on every host.
#[cfg(any(target_os = "windows", test))]
mod windows;
#[cfg(target_os = "windows")]
pub use windows::ClipboardInner;

// Linux chooses Wayland (data-control) or X11 per session, for CLIPBOARD and
// for the PRIMARY selection only Linux has
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::{ClipboardInner, PrimaryInner};

// Apple platforms use UIPasteboard (iOS) and NSPasteboard (macOS) through objc2
#[cfg(target_vendor = "apple")]
mod apple;
#[cfg(target_vendor = "apple")]
pub use apple::ClipboardInner;

// Android uses JNI
#[cfg(target_os = "android")]
pub mod android;
#[cfg(target_os = "android")]
pub use android::ClipboardInner;

#[cfg(target_arch = "wasm32")]
mod web;
#[cfg(target_arch = "wasm32")]
pub use web::ClipboardInner;

/// Shutdown handle for the clipboard watcher.
pub struct WatcherShutdown {
    inner: ShutdownInner,
}

impl WatcherShutdown {
    /// Stop the clipboard watcher.
    #[cfg_attr(
        target_arch = "wasm32",
        expect(
            clippy::missing_const_for_fn,
            reason = "the browser's only arm is the never-constructed `Web` shim; every other platform stops its watcher at run time"
        )
    )]
    pub fn stop(&self) {
        match &self.inner {
            // Dropping the guard closes the watcher window and stops the thread.
            #[cfg(target_os = "windows")]
            ShutdownInner::Windows(guard) => drop(take(guard)),
            // Dropping the guard stops the watch.
            #[cfg(target_os = "linux")]
            ShutdownInner::Linux(guard) => drop(take(guard)),
            // Dropping the guard removes the observers (iOS) or stops the poll thread (macOS).
            #[cfg(target_vendor = "apple")]
            ShutdownInner::Apple(guard) => drop(take(guard)),
            #[cfg(target_os = "android")]
            ShutdownInner::Android(session) => {
                if let Some(session) = take(session) {
                    session.stop();
                }
            }
            #[cfg(target_arch = "wasm32")]
            ShutdownInner::Web => {}
        }
    }
}

/// Take the stopper out of `slot`, so that only the first stop runs it.
#[cfg_attr(
    target_arch = "wasm32",
    expect(dead_code, reason = "the browser watcher stops without a slot")
)]
fn take<T>(slot: &Mutex<Option<T>>) -> Option<T> {
    match slot.lock() {
        Ok(mut guard) => guard.take(),
        Err(poisoned) => poisoned.into_inner().take(),
    }
}

/// Platform-specific shutdown mechanism.
enum ShutdownInner {
    #[cfg(target_os = "windows")]
    Windows(Mutex<Option<windows::WindowsWatchGuard>>),
    #[cfg(target_os = "linux")]
    Linux(Mutex<Option<linux::WatchGuard>>),
    #[cfg(target_vendor = "apple")]
    Apple(Mutex<Option<apple::AppleWatchGuard>>),
    #[cfg(target_os = "android")]
    Android(Mutex<Option<android::WatchSession>>),
    #[cfg(target_arch = "wasm32")]
    #[expect(
        dead_code,
        reason = "browser clipboard watching returns Unsupported before constructing a shutdown handle"
    )]
    Web,
}

/// Receiver of a watch's events, and the handle that stops it.
type Watch = (
    async_channel::Receiver<ClipboardEvent>,
    Arc<WatcherShutdown>,
);

/// Start watching for clipboard changes on Windows.
#[cfg(target_os = "windows")]
#[expect(
    clippy::unused_async,
    reason = "the facade calls every platform's backend through the same async signature; this backend registers its watcher synchronously"
)]
pub async fn start_watch(_clipboard: &ClipboardInner) -> Result<Watch, ClipboardError> {
    let (receiver, guard) = windows::start_watch()?;
    Ok((
        receiver,
        Arc::new(WatcherShutdown {
            inner: ShutdownInner::Windows(Mutex::new(Some(guard))),
        }),
    ))
}

/// Start watching for clipboard changes on the display server `clipboard`
/// chose.
#[cfg(target_os = "linux")]
#[expect(
    clippy::unused_async,
    reason = "the facade calls every platform's backend through the same async signature; this backend registers its watcher synchronously"
)]
pub async fn start_watch(clipboard: &ClipboardInner) -> Result<Watch, ClipboardError> {
    let (receiver, guard) = clipboard.watch()?;
    Ok((
        receiver,
        Arc::new(WatcherShutdown {
            inner: ShutdownInner::Linux(Mutex::new(Some(guard))),
        }),
    ))
}

/// Start watching for clipboard changes.
#[cfg(target_arch = "wasm32")]
#[expect(
    clippy::unused_async,
    reason = "the facade calls every platform's backend through the same async signature; this shim has nothing to await"
)]
pub async fn start_watch(_clipboard: &ClipboardInner) -> Result<Watch, ClipboardError> {
    Err(ClipboardError::UnsupportedType("watch".into()))
}

/// Start watching for clipboard changes on Apple platforms.
#[cfg(target_vendor = "apple")]
pub async fn start_watch(_clipboard: &ClipboardInner) -> Result<Watch, ClipboardError> {
    let (receiver, guard) = apple::start_watch().await?;
    Ok((
        receiver,
        Arc::new(WatcherShutdown {
            inner: ShutdownInner::Apple(Mutex::new(Some(guard))),
        }),
    ))
}

/// Start watching for clipboard changes.
#[cfg(target_os = "android")]
#[expect(
    clippy::unused_async,
    reason = "the facade calls every platform's backend through the same async signature; this backend registers its watcher synchronously"
)]
pub async fn start_watch(_clipboard: &ClipboardInner) -> Result<Watch, ClipboardError> {
    let (receiver, session) = android::start_watch()?;
    Ok((
        receiver,
        Arc::new(WatcherShutdown {
            inner: ShutdownInner::Android(Mutex::new(Some(session))),
        }),
    ))
}

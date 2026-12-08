//! Platform implementations.

#[cfg(target_os = "android")]
pub mod android;
#[cfg(target_vendor = "apple")]
pub mod apple;
#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "windows")]
mod windows;

#[cfg(target_os = "android")]
pub(crate) use android::Protector;
#[cfg(target_vendor = "apple")]
pub use apple::Protector;
#[cfg(target_vendor = "apple")]
pub use apple::client::Client;
#[cfg(target_os = "android")]
pub use android::client::Client;
#[cfg(target_os = "linux")]
pub use linux::Protector;
#[cfg(target_os = "linux")]
pub use linux::client::Client;
#[cfg(target_os = "windows")]
pub(crate) use windows::Protector;

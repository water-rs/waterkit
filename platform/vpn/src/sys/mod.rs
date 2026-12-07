//! Platform implementations.

#[cfg(target_os = "android")]
mod android;
#[cfg(target_vendor = "apple")]
mod apple;
#[cfg(target_os = "linux")]
pub(crate) mod linux;
#[cfg(target_os = "windows")]
mod windows;

#[cfg(target_os = "android")]
pub(crate) use android::Protector;
#[cfg(target_vendor = "apple")]
pub(crate) use apple::Protector;
#[cfg(target_os = "linux")]
pub(crate) use linux::Protector;
#[cfg(target_os = "windows")]
pub(crate) use windows::Protector;

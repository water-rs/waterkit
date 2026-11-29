//! Apple clipboard implementations: `UIPasteboard` on iOS and `NSPasteboard`
//! on macOS, both through `objc2`.

#[cfg(target_os = "ios")]
mod ios;
#[cfg(target_os = "ios")]
pub use ios::{AppleWatchGuard, ClipboardInner, start_watch};

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::{AppleWatchGuard, ClipboardInner, start_watch};

use crate::error::ClipboardError;
use std::ffi::CString;
use std::ptr::NonNull;

use objc2::rc::Retained;
use objc2::runtime::Bool;
use objc2_foundation::{NSFileManager, NSString, NSURL};

/// The file URL of `path`, whose bytes it encodes as they are.
///
/// `fileURLWithFileSystemRepresentation:isDirectory:relativeToURL:` keeps
/// the path's bytes verbatim — unlike `fileURLWithPath:`, which converts to
/// the decomposed (NFD) form Darwin's file-system representation uses — so a
/// name written precomposed reads back as the same bytes. Like
/// `fileURLWithPath:`, the URL ends in a slash when `path` is a directory.
///
/// # Errors
///
/// Returns [`ClipboardError::Platform`] when `path` contains an interior NUL
/// byte, which a C file-system representation cannot carry.
pub(super) fn file_url(path: &str) -> Result<Retained<NSURL>, ClipboardError> {
    let mut is_directory = Bool::new(false);
    // SAFETY: `is_directory` points at a live `Bool` for the call's duration.
    let exists = unsafe {
        NSFileManager::defaultManager()
            .fileExistsAtPath_isDirectory(&NSString::from_str(path), &raw mut is_directory)
    };
    let c_path = CString::new(path)
        .map_err(|_| ClipboardError::Platform("path contains an interior NUL".into()))?;
    let c_ptr =
        NonNull::new(c_path.as_ptr().cast_mut()).expect("a CString's pointer is never null");
    // SAFETY: `c_ptr` is a NUL-terminated UTF-8 file-system representation
    // valid for the call's duration.
    Ok(unsafe {
        NSURL::fileURLWithFileSystemRepresentation_isDirectory_relativeToURL(
            c_ptr,
            exists && is_directory.as_bool(),
            None,
        )
    })
}

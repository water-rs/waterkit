//! Windows clipboard implementation through the Win32 clipboard API.

#[cfg(target_os = "windows")]
mod delayed;
mod dib;
mod html;
#[cfg(target_os = "windows")]
mod watch;

#[cfg(target_os = "windows")]
pub use watch::{WindowsWatchGuard, start_watch};

#[cfg(target_os = "windows")]
mod imp {
    use super::delayed::{DelayedRenderHandle, start_delayed_file_promise};
    use super::dib::{decode_dib, encode_dibv5};
    use super::html::{decode_cf_html, encode_cf_html};
    use crate::content::Image;
    use crate::error::ClipboardError;
    use image::{DynamicImage, ImageFormat};
    use std::ffi::OsString;
    use std::io::Cursor;
    use std::mem::size_of;
    use std::os::windows::ffi::{OsStrExt as _, OsStringExt as _};
    use std::path::{Path, PathBuf};
    use std::ptr;
    use std::sync::Mutex;
    use std::thread;
    use std::time::Duration;

    use windows::Win32::Foundation::{
        ERROR_SUCCESS, GlobalFree, HANDLE, HGLOBAL, HWND, POINT, SetLastError,
    };
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable,
        OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
    };
    use windows::Win32::System::Memory::{
        GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
    };
    use windows::Win32::System::Ole::{CF_DIB, CF_DIBV5, CF_HDROP, CF_UNICODETEXT};
    use windows::Win32::UI::Shell::{DROPFILES, DragQueryFileW, HDROP};
    use windows::core::{BOOL, HRESULT, PCWSTR};

    /// Number of attempts to acquire the system clipboard lock when another
    /// application briefly holds it open.
    const OPEN_RETRIES: u32 = 10;
    /// Delay between `OpenClipboard` retry attempts.
    const OPEN_RETRY_DELAY: Duration = Duration::from_millis(10);

    /// RAII guard that closes the Win32 clipboard on drop.
    pub(super) struct ClipboardGuard;

    impl ClipboardGuard {
        pub(super) fn open(owner: Option<HWND>) -> Result<Self, ClipboardError> {
            let mut last_error = None;
            for attempt in 0..OPEN_RETRIES {
                // SAFETY: `OpenClipboard` associates the clipboard with `owner`
                // (or `NULL` for immediate non-delayed reads/writes).
                match unsafe { OpenClipboard(owner) } {
                    Ok(()) => return Ok(Self),
                    Err(error) => {
                        last_error = Some(error);
                        if attempt + 1 < OPEN_RETRIES {
                            thread::sleep(OPEN_RETRY_DELAY);
                        }
                    }
                }
            }
            let detail = last_error.map_or_else(|| "unknown error".into(), |e| e.to_string());
            Err(ClipboardError::Platform(format!(
                "OpenClipboard failed after {OPEN_RETRIES} attempts: {detail}"
            )))
        }
    }

    impl Drop for ClipboardGuard {
        fn drop(&mut self) {
            // SAFETY: `ClipboardGuard` is constructed only after `OpenClipboard` succeeded.
            let _ = unsafe { CloseClipboard() };
        }
    }

    /// RAII guard for a `GlobalLock`'d `HGLOBAL`.
    struct GlobalLockGuard {
        hglobal: HGLOBAL,
        ptr: *mut std::ffi::c_void,
    }

    impl GlobalLockGuard {
        fn lock(hglobal: HGLOBAL) -> Result<Self, ClipboardError> {
            // SAFETY: `SetLastError` resets stale thread error state before locking.
            unsafe { SetLastError(ERROR_SUCCESS) };
            // SAFETY: `hglobal` is a valid global memory handle.
            let ptr = unsafe { GlobalLock(hglobal) };
            if ptr.is_null() {
                let error = windows::core::Error::from_thread();
                return Err(ClipboardError::Platform(format!(
                    "GlobalLock failed: {error}"
                )));
            }
            Ok(Self { hglobal, ptr })
        }

        const fn as_ptr(&self) -> *const u8 {
            self.ptr.cast()
        }

        const fn as_mut_ptr(&self) -> *mut u8 {
            self.ptr.cast()
        }
    }

    impl Drop for GlobalLockGuard {
        fn drop(&mut self) {
            // SAFETY: pairs 1:1 with the `GlobalLock` in `Self::lock`.
            let _ = unsafe { GlobalUnlock(self.hglobal) };
        }
    }

    /// Free an `HGLOBAL` that was NOT transferred to `SetClipboardData`.
    pub(super) fn free_hglobal(hglobal: HGLOBAL) {
        // SAFETY: `hglobal` was allocated by `GlobalAlloc` and not handed to the OS.
        let _ = unsafe { GlobalFree(Some(hglobal)) };
    }

    /// Allocate a `GMEM_MOVEABLE` `HGLOBAL` populated with `bytes`.
    fn alloc_hglobal(bytes: &[u8]) -> Result<HGLOBAL, ClipboardError> {
        // SAFETY: `GMEM_MOVEABLE` is required by `SetClipboardData`.
        let hglobal = unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes.len()) }.map_err(|error| {
            ClipboardError::Platform(format!(
                "GlobalAlloc({} bytes) failed: {error}",
                bytes.len()
            ))
        })?;

        if !bytes.is_empty() {
            let lock_result = GlobalLockGuard::lock(hglobal);
            match lock_result {
                Ok(guard) => {
                    // SAFETY: `hglobal` was allocated with at least `bytes.len()` bytes
                    // and `guard` holds it locked for the duration of the copy.
                    unsafe {
                        ptr::copy_nonoverlapping(bytes.as_ptr(), guard.as_mut_ptr(), bytes.len());
                    }
                }
                Err(error) => {
                    free_hglobal(hglobal);
                    return Err(error);
                }
            }
        }

        Ok(hglobal)
    }

    /// Transfer `hglobal` to the open clipboard; frees `hglobal` if
    /// `SetClipboardData` rejects it.
    pub(super) fn set_clipboard_hglobal(
        format: u32,
        hglobal: HGLOBAL,
    ) -> Result<(), ClipboardError> {
        // SAFETY: clipboard is open and `hglobal` is unlocked `GMEM_MOVEABLE` memory.
        // On success, Windows takes ownership of `hglobal`.
        if let Err(error) = unsafe { SetClipboardData(format, Some(HANDLE(hglobal.0))) } {
            free_hglobal(hglobal);
            return Err(ClipboardError::Platform(format!(
                "SetClipboardData({format}) failed: {error}"
            )));
        }
        Ok(())
    }

    /// Read raw bytes for `format` from the already-open clipboard.
    /// Returns `Ok(None)` when `format` is not currently present.
    fn read_clipboard_bytes(format: u32) -> Result<Option<Vec<u8>>, ClipboardError> {
        if !is_format_available(format)? {
            return Ok(None);
        }
        // SAFETY: clear stale thread error state so an absent format is not
        // misreported as an OS error.
        unsafe { SetLastError(ERROR_SUCCESS) };
        // SAFETY: clipboard is open via `ClipboardGuard`.
        let handle = match unsafe { GetClipboardData(format) } {
            Ok(handle) => handle,
            Err(error)
                if error.code() == HRESULT(0) || error.code() == ERROR_SUCCESS.to_hresult() =>
            {
                return Ok(None);
            }
            Err(error) => {
                return Err(ClipboardError::Platform(format!(
                    "GetClipboardData({format}) failed: {error}"
                )));
            }
        };
        if handle.0.is_null() {
            return Ok(None);
        }

        let hglobal = HGLOBAL(handle.0);
        // SAFETY: `hglobal` is owned by the clipboard while it remains open.
        let size = unsafe { GlobalSize(hglobal) };
        if size == 0 {
            return Ok(Some(Vec::new()));
        }

        let guard = GlobalLockGuard::lock(hglobal)?;
        // SAFETY: `guard` locks `hglobal` whose size is `size` bytes.
        let slice = unsafe { std::slice::from_raw_parts(guard.as_ptr(), size) };
        Ok(Some(slice.to_vec()))
    }

    /// Build a `CF_HDROP` (`DROPFILES` + double-NUL UTF-16 path list) `HGLOBAL`.
    #[expect(
        clippy::cast_possible_truncation,
        reason = "DROPFILES struct size is 20 bytes, always fitting in u32"
    )]
    pub(super) fn alloc_hdrop_hglobal(files: &[PathBuf]) -> Result<HGLOBAL, ClipboardError> {
        let mut wide_paths: Vec<u16> = Vec::new();
        for path in files {
            for unit in path.as_os_str().encode_wide() {
                if unit == 0 {
                    return Err(ClipboardError::Encode(format!(
                        "{} contains an interior NUL",
                        path.display()
                    )));
                }
                wide_paths.push(unit);
            }
            wide_paths.push(0);
        }
        // Double-NUL terminator ending the `DROPFILES` list.
        wide_paths.push(0);

        let header = DROPFILES {
            pFiles: size_of::<DROPFILES>() as u32,
            pt: POINT { x: 0, y: 0 },
            fNC: BOOL(0),
            fWide: BOOL(1),
        };

        let header_bytes = size_of::<DROPFILES>();
        let path_bytes = wide_paths.len() * size_of::<u16>();
        let mut buf = Vec::with_capacity(header_bytes + path_bytes);

        // SAFETY: `DROPFILES` is a plain-old-data `#[repr(C)]` struct with no padding
        // bytes uninitialized (u32, i32, i32, i32, i32 = 20 bytes).
        let header_slice =
            unsafe { std::slice::from_raw_parts((&raw const header).cast::<u8>(), header_bytes) };
        buf.extend_from_slice(header_slice);
        for unit in wide_paths {
            buf.extend_from_slice(&unit.to_le_bytes());
        }

        alloc_hglobal(&buf)
    }

    /// Register a named Win32 clipboard format (idempotent kernel atom lookup).
    pub(super) fn register_format(name: &str) -> Result<u32, ClipboardError> {
        if name.is_empty() || name.contains('\0') {
            return Err(ClipboardError::Encode(format!(
                "invalid clipboard format name: {name:?}"
            )));
        }
        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: `wide` is a valid NUL-terminated UTF-16 string.
        let id = unsafe { RegisterClipboardFormatW(PCWSTR(wide.as_ptr())) };
        if id == 0 {
            let error = windows::core::Error::from_thread();
            return Err(ClipboardError::Platform(format!(
                "RegisterClipboardFormatW({name:?}) failed: {error}"
            )));
        }
        Ok(id)
    }

    pub(super) fn is_format_available(format: u32) -> Result<bool, ClipboardError> {
        // SAFETY: reset stale thread error state because `IsClipboardFormatAvailable`
        // returns FALSE without resetting `LastError` when a format is simply absent.
        unsafe { SetLastError(ERROR_SUCCESS) };
        // SAFETY: stateless query safe without opening the clipboard.
        match unsafe { IsClipboardFormatAvailable(format) } {
            Ok(()) => Ok(true),
            Err(error)
                if error.code() == HRESULT(0) || error.code() == ERROR_SUCCESS.to_hresult() =>
            {
                Ok(false)
            }
            Err(error) => Err(ClipboardError::Platform(format!(
                "IsClipboardFormatAvailable({format}) failed: {error}"
            ))),
        }
    }

    pub(super) fn has_text_available() -> Result<bool, ClipboardError> {
        is_format_available(u32::from(CF_UNICODETEXT.0))
    }

    pub(super) fn has_html_available(cf_html: u32) -> Result<bool, ClipboardError> {
        is_format_available(cf_html)
    }

    pub(super) fn has_files_available() -> Result<bool, ClipboardError> {
        is_format_available(u32::from(CF_HDROP.0))
    }

    pub(super) fn has_image_available(cf_png: u32) -> Result<bool, ClipboardError> {
        Ok(is_format_available(cf_png)?
            || is_format_available(u32::from(CF_DIBV5.0))?
            || is_format_available(u32::from(CF_DIB.0))?)
    }

    /// Windows clipboard handle.
    pub struct ClipboardInner {
        cf_html: u32,
        cf_png: u32,
        delayed: Mutex<Option<DelayedRenderHandle>>,
    }

    impl std::fmt::Debug for ClipboardInner {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("ClipboardInner").finish_non_exhaustive()
        }
    }

    impl ClipboardInner {
        /// Create a new clipboard handle.
        pub fn new() -> Result<Self, ClipboardError> {
            Ok(Self {
                cf_html: register_format("HTML Format")?,
                cf_png: register_format("PNG")?,
                delayed: Mutex::new(None),
            })
        }

        fn set_delayed_handle(&self, next: Option<DelayedRenderHandle>) {
            let mut slot = match self.delayed.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            *slot = next;
        }

        // ========== Query (sync) ==========

        /// Check if text is available.
        #[expect(
            clippy::unused_self,
            reason = "the cross-platform clipboard query is instance-based"
        )]
        pub fn has_text(&self) -> Result<bool, ClipboardError> {
            has_text_available()
        }

        /// Check if HTML is available.
        pub fn has_html(&self) -> Result<bool, ClipboardError> {
            has_html_available(self.cf_html)
        }

        /// Check if files are available.
        #[expect(
            clippy::unused_self,
            reason = "the cross-platform clipboard query is instance-based"
        )]
        pub fn has_files(&self) -> Result<bool, ClipboardError> {
            has_files_available()
        }

        /// Check if image is available.
        pub fn has_image(&self) -> Result<bool, ClipboardError> {
            has_image_available(self.cf_png)
        }

        // ========== Read (sync, called from blocking::unblock) ==========

        /// Get text content.
        #[expect(
            clippy::unused_self,
            reason = "the cross-platform clipboard backend API is instance-based"
        )]
        pub fn get_text(&self) -> Result<Option<String>, ClipboardError> {
            if !has_text_available()? {
                return Ok(None);
            }
            let _guard = ClipboardGuard::open(None)?;
            let Some(bytes) = read_clipboard_bytes(u32::from(CF_UNICODETEXT.0))? else {
                return Ok(None);
            };
            let units: Vec<u16> = bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| u16::from_le_bytes(*pair))
                .take_while(|&unit| unit != 0)
                .collect();
            String::from_utf16(&units)
                .map(Some)
                .map_err(|error| ClipboardError::Decode(format!("invalid UTF-16 text: {error}")))
        }

        /// Get HTML content.
        pub fn get_html(&self) -> Result<Option<String>, ClipboardError> {
            if !has_html_available(self.cf_html)? {
                return Ok(None);
            }
            let _guard = ClipboardGuard::open(None)?;
            let Some(bytes) = read_clipboard_bytes(self.cf_html)? else {
                return Ok(None);
            };
            decode_cf_html(&bytes).map(Some)
        }

        /// Get file paths.
        #[expect(
            clippy::unused_self,
            reason = "the cross-platform clipboard backend API is instance-based"
        )]
        pub fn get_files(&self) -> Result<Vec<PathBuf>, ClipboardError> {
            if !has_files_available()? {
                return Ok(Vec::new());
            }
            let _guard = ClipboardGuard::open(None)?;
            // SAFETY: clear stale thread error state before calling `GetClipboardData`.
            unsafe { SetLastError(ERROR_SUCCESS) };
            // SAFETY: clipboard is open via `ClipboardGuard`.
            let handle = match unsafe { GetClipboardData(u32::from(CF_HDROP.0)) } {
                Ok(handle) => handle,
                Err(error)
                    if error.code() == HRESULT(0) || error.code() == ERROR_SUCCESS.to_hresult() =>
                {
                    return Ok(Vec::new());
                }
                Err(error) => {
                    return Err(ClipboardError::Platform(format!(
                        "GetClipboardData(CF_HDROP) failed: {error}"
                    )));
                }
            };
            if handle.0.is_null() {
                return Ok(Vec::new());
            }

            let hdrop = HDROP(handle.0);
            // SAFETY: passing `u32::MAX` queries the number of dropped files.
            // Do NOT call `DragFinish` on a handle owned by the clipboard.
            let count = unsafe { DragQueryFileW(hdrop, u32::MAX, None) };
            let mut paths = Vec::with_capacity(count as usize);
            for index in 0..count {
                // SAFETY: `None` queries the UTF-16 character length excluding NUL.
                let len = unsafe { DragQueryFileW(hdrop, index, None) };
                if len == 0 {
                    continue;
                }
                let mut buf = vec![0u16; (len as usize) + 1];
                // SAFETY: `buf` has space for `len` UTF-16 code units plus NUL.
                let written = unsafe { DragQueryFileW(hdrop, index, Some(&mut buf)) };
                if written > 0 {
                    let os_str = OsString::from_wide(&buf[..written as usize]);
                    paths.push(PathBuf::from(os_str));
                }
            }
            Ok(paths)
        }

        /// Get image as straight-alpha RGBA.
        pub fn get_image(&self) -> Result<Option<Image>, ClipboardError> {
            if !has_image_available(self.cf_png)? {
                return Ok(None);
            }
            let _guard = ClipboardGuard::open(None)?;

            // Prefer PNG when offered so straight-alpha pixels round-trip losslessly.
            if let Some(png_bytes) = read_clipboard_bytes(self.cf_png)? {
                let decoded = image::load_from_memory_with_format(&png_bytes, ImageFormat::Png)
                    .map_err(|error| {
                        ClipboardError::InvalidImage(format!(
                            "failed to decode PNG from clipboard: {error}"
                        ))
                    })?;
                let rgba = decoded.to_rgba8();
                return Ok(Some(Image::new(
                    rgba.width(),
                    rgba.height(),
                    rgba.into_raw(),
                )));
            }

            if let Some(dib_bytes) = read_clipboard_bytes(u32::from(CF_DIBV5.0))? {
                return decode_dib(&dib_bytes).map(Some);
            }

            if let Some(dib_bytes) = read_clipboard_bytes(u32::from(CF_DIB.0))? {
                return decode_dib(&dib_bytes).map(Some);
            }

            Ok(None)
        }

        /// Get binary data by MIME type.
        #[expect(
            clippy::unused_self,
            reason = "the cross-platform clipboard backend API is instance-based"
        )]
        pub fn get_binary(&self, mime: &str) -> Result<Option<Vec<u8>>, ClipboardError> {
            let format = register_format(mime)?;
            if !is_format_available(format)? {
                return Ok(None);
            }
            let _guard = ClipboardGuard::open(None)?;
            read_clipboard_bytes(format)
        }

        // ========== Write (sync) ==========

        /// Set text content.
        pub fn set_text(&self, text: &str) -> Result<(), ClipboardError> {
            let utf16_bytes = encode_utf16_nul(text);
            let hglobal = alloc_hglobal(&utf16_bytes)?;
            {
                let _guard = ClipboardGuard::open(None)?;
                // SAFETY: clipboard is open.
                if let Err(error) = unsafe { EmptyClipboard() } {
                    free_hglobal(hglobal);
                    return Err(ClipboardError::Platform(format!(
                        "EmptyClipboard failed: {error}"
                    )));
                }
                set_clipboard_hglobal(u32::from(CF_UNICODETEXT.0), hglobal)?;
            }
            self.set_delayed_handle(None);
            Ok(())
        }

        /// Set HTML content, with `alt_text` as its plain-text form.
        pub fn set_html(&self, html: &str, alt_text: Option<&str>) -> Result<(), ClipboardError> {
            let html_bytes = encode_cf_html(html);
            let html_hglobal = alloc_hglobal(&html_bytes)?;
            let text_hglobal = match alt_text {
                Some(alt) => match alloc_hglobal(&encode_utf16_nul(alt)) {
                    Ok(h) => Some(h),
                    Err(error) => {
                        free_hglobal(html_hglobal);
                        return Err(error);
                    }
                },
                None => None,
            };

            {
                let _guard = ClipboardGuard::open(None)?;
                // SAFETY: clipboard is open.
                if let Err(error) = unsafe { EmptyClipboard() } {
                    free_hglobal(html_hglobal);
                    if let Some(h) = text_hglobal {
                        free_hglobal(h);
                    }
                    return Err(ClipboardError::Platform(format!(
                        "EmptyClipboard failed: {error}"
                    )));
                }
                if let Err(error) = set_clipboard_hglobal(self.cf_html, html_hglobal) {
                    if let Some(h) = text_hglobal {
                        free_hglobal(h);
                    }
                    return Err(error);
                }
                if let Some(h) = text_hglobal {
                    set_clipboard_hglobal(u32::from(CF_UNICODETEXT.0), h)?;
                }
            }
            self.set_delayed_handle(None);
            Ok(())
        }

        /// Set file paths.
        pub fn set_files(&self, files: &[PathBuf]) -> Result<(), ClipboardError> {
            if files.is_empty() {
                return self.clear();
            }
            let hglobal = alloc_hdrop_hglobal(files)?;
            {
                let _guard = ClipboardGuard::open(None)?;
                // SAFETY: clipboard is open.
                if let Err(error) = unsafe { EmptyClipboard() } {
                    free_hglobal(hglobal);
                    return Err(ClipboardError::Platform(format!(
                        "EmptyClipboard failed: {error}"
                    )));
                }
                set_clipboard_hglobal(u32::from(CF_HDROP.0), hglobal)?;
            }
            self.set_delayed_handle(None);
            Ok(())
        }

        /// Set image from a file path, writing both `"PNG"` and `CF_DIBV5`.
        pub fn set_image_from_path(&self, path: &Path) -> Result<(), ClipboardError> {
            let decoded = image::open(path).map_err(|error| {
                ClipboardError::InvalidImage(format!("failed to load {}: {error}", path.display()))
            })?;
            let rgba = decoded.to_rgba8();
            let dib_bytes = encode_dibv5(rgba.width(), rgba.height(), rgba.as_raw())?;

            let mut png_bytes = Vec::new();
            DynamicImage::ImageRgba8(rgba)
                .write_to(&mut Cursor::new(&mut png_bytes), ImageFormat::Png)
                .map_err(|error| {
                    ClipboardError::Encode(format!("failed to encode PNG: {error}"))
                })?;

            let png_hglobal = alloc_hglobal(&png_bytes)?;
            let dib_hglobal = match alloc_hglobal(&dib_bytes) {
                Ok(h) => h,
                Err(error) => {
                    free_hglobal(png_hglobal);
                    return Err(error);
                }
            };

            {
                let _guard = ClipboardGuard::open(None)?;
                // SAFETY: clipboard is open.
                if let Err(error) = unsafe { EmptyClipboard() } {
                    free_hglobal(png_hglobal);
                    free_hglobal(dib_hglobal);
                    return Err(ClipboardError::Platform(format!(
                        "EmptyClipboard failed: {error}"
                    )));
                }
                if let Err(error) = set_clipboard_hglobal(self.cf_png, png_hglobal) {
                    free_hglobal(dib_hglobal);
                    return Err(error);
                }
                set_clipboard_hglobal(u32::from(CF_DIBV5.0), dib_hglobal)?;
            }
            self.set_delayed_handle(None);
            Ok(())
        }

        /// Set binary data with MIME type.
        pub fn set_binary(&self, data: &[u8], mime: &str) -> Result<(), ClipboardError> {
            let format = register_format(mime)?;
            let hglobal = alloc_hglobal(data)?;
            {
                let _guard = ClipboardGuard::open(None)?;
                // SAFETY: clipboard is open.
                if let Err(error) = unsafe { EmptyClipboard() } {
                    free_hglobal(hglobal);
                    return Err(ClipboardError::Platform(format!(
                        "EmptyClipboard failed: {error}"
                    )));
                }
                set_clipboard_hglobal(format, hglobal)?;
            }
            self.set_delayed_handle(None);
            Ok(())
        }

        /// Set a lazy file promise using Win32 delayed rendering (`WM_RENDERFORMAT`).
        pub fn set_file_promise(
            &self,
            provider: Box<dyn FnOnce() -> Result<PathBuf, ClipboardError> + Send>,
        ) -> Result<(), ClipboardError> {
            let next = start_delayed_file_promise(provider)?;
            // Install the new handle AFTER `EmptyClipboard` has already fired
            // `WM_DESTROYCLIPBOARD` on any previous delayed-render window.
            self.set_delayed_handle(Some(next));
            Ok(())
        }

        /// Clear clipboard.
        pub fn clear(&self) -> Result<(), ClipboardError> {
            {
                let _guard = ClipboardGuard::open(None)?;
                // SAFETY: clipboard is open.
                unsafe { EmptyClipboard() }.map_err(|error| {
                    ClipboardError::Platform(format!("EmptyClipboard failed: {error}"))
                })?;
            }
            self.set_delayed_handle(None);
            Ok(())
        }
    }

    fn encode_utf16_nul(text: &str) -> Vec<u8> {
        let mut out = Vec::with_capacity((text.len() + 1) * 2);
        for unit in text.encode_utf16().chain(std::iter::once(0)) {
            out.extend_from_slice(&unit.to_le_bytes());
        }
        out
    }
}

#[cfg(target_os = "windows")]
pub use imp::ClipboardInner;
#[cfg(target_os = "windows")]
use imp::{
    ClipboardGuard, alloc_hdrop_hglobal, free_hglobal, has_files_available, has_html_available,
    has_image_available, has_text_available, register_format, set_clipboard_hglobal,
};

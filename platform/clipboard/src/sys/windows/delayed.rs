//! Windows delayed-rendering owner window for [`Clipboard::set_file_promise`].
//!
//! Advertises `CF_HDROP` with a `NULL` data handle so the provider closure runs
//! lazily when a reader requests the files (`WM_RENDERFORMAT`), or when the
//! owner window is destroyed while still holding the clipboard
//! (`WM_RENDERALLFORMATS`). If another write replaces the clipboard first,
//! `WM_DESTROYCLIPBOARD` discards the unused provider and shuts the window
//! down cleanly.

use crate::error::ClipboardError;
use crate::sys::windows::{
    ClipboardGuard, alloc_hdrop_hglobal, free_hglobal, set_clipboard_hglobal,
};
use std::ffi::c_void;
use std::mem::size_of;
use std::path::PathBuf;
use std::sync::mpsc;
use std::thread;

use windows::Win32::Foundation::{
    ERROR_SUCCESS, HINSTANCE, HWND, LPARAM, LRESULT, SetLastError, WPARAM,
};
use windows::Win32::System::DataExchange::{EmptyClipboard, SetClipboardData};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Ole::CF_HDROP;
use windows::Win32::UI::WindowsAndMessaging::{
    CREATESTRUCTW, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GWLP_USERDATA,
    GetMessageW, GetWindowLongPtrW, HWND_MESSAGE, MSG, PostMessageW, PostQuitMessage,
    RegisterClassExW, SetWindowLongPtrW, TranslateMessage, UnregisterClassW, WINDOW_EX_STYLE,
    WINDOW_STYLE, WM_CLOSE, WM_DESTROY, WM_DESTROYCLIPBOARD, WM_NCCREATE, WM_RENDERALLFORMATS,
    WM_RENDERFORMAT, WNDCLASSEXW,
};
use windows::core::{PCWSTR, w};

type FileProvider = Box<dyn FnOnce() -> Result<PathBuf, ClipboardError> + Send>;

struct DelayedState {
    provider: Option<FileProvider>,
}

/// Owns the hidden message-only window serving a delayed `CF_HDROP` promise.
///
/// Dropping the handle posts `WM_CLOSE` to the owner window: if it still owns
/// the clipboard with an unrendered promise, Windows delivers
/// `WM_RENDERALLFORMATS` inside `DestroyWindow`, materializing the file path so
/// the clipboard remains usable after the handle is dropped.
pub struct DelayedRenderHandle {
    hwnd: isize,
    thread: Option<thread::JoinHandle<()>>,
}

impl std::fmt::Debug for DelayedRenderHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DelayedRenderHandle")
            .finish_non_exhaustive()
    }
}

impl Drop for DelayedRenderHandle {
    fn drop(&mut self) {
        if self.hwnd != 0 {
            let hwnd = HWND(self.hwnd as *mut c_void);
            // SAFETY: `PostMessageW` is thread-safe; if `WM_DESTROYCLIPBOARD`
            // already closed the window, Win32 returns an error we ignore.
            let _ = unsafe { PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)) };
        }
        if let Some(handle) = self.thread.take()
            && handle.thread().id() != thread::current().id()
        {
            let _ = handle.join();
        }
    }
}

/// Advertise a delayed `CF_HDROP` promise on the clipboard using a dedicated
/// message-only owner window.
pub fn start_delayed_file_promise(
    provider: FileProvider,
) -> Result<DelayedRenderHandle, ClipboardError> {
    let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<isize, ClipboardError>>(1);
    let handle = thread::Builder::new()
        .name("waterkit-clipboard-delayed".into())
        .spawn(move || run_delayed_loop(provider, &ready_tx))
        .map_err(|error| {
            ClipboardError::Platform(format!(
                "failed to spawn clipboard delayed-render thread: {error}"
            ))
        })?;

    match ready_rx.recv() {
        Ok(Ok(hwnd)) => Ok(DelayedRenderHandle {
            hwnd,
            thread: Some(handle),
        }),
        Ok(Err(error)) => {
            let _ = handle.join();
            Err(error)
        }
        Err(_) => {
            let _ = handle.join();
            Err(ClipboardError::Platform(
                "clipboard delayed-render thread exited before initializing".into(),
            ))
        }
    }
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "WNDCLASSEXW::cbSize is a small constant struct size"
)]
fn run_delayed_loop(
    provider: FileProvider,
    ready_tx: &mpsc::SyncSender<Result<isize, ClipboardError>>,
) {
    // SAFETY: `None` requests the handle of the current executable module.
    let hmodule = match unsafe { GetModuleHandleW(None) } {
        Ok(m) => m,
        Err(error) => {
            let _ = ready_tx.send(Err(ClipboardError::Platform(format!(
                "GetModuleHandleW failed: {error}"
            ))));
            return;
        }
    };
    let hinstance = HINSTANCE(hmodule.0);

    let state = Box::new(DelayedState {
        provider: Some(provider),
    });
    let state_ptr = Box::into_raw(state);

    let class_name: Vec<u16> = format!("WaterkitClipboardDelayed_{state_ptr:p}\0")
        .encode_utf16()
        .collect();
    let class_pcwstr = PCWSTR(class_name.as_ptr());

    let wnd_class = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(delayed_wndproc),
        hInstance: hinstance,
        lpszClassName: class_pcwstr,
        ..Default::default()
    };

    // SAFETY: `wnd_class` points to valid class metadata with a live UTF-16 name.
    if unsafe { RegisterClassExW(&raw const wnd_class) } == 0 {
        let error = windows::core::Error::from_thread();
        // SAFETY: window was never created, so `state_ptr` is uniquely owned here.
        drop(unsafe { Box::from_raw(state_ptr) });
        let _ = ready_tx.send(Err(ClipboardError::Platform(format!(
            "RegisterClassExW failed: {error}"
        ))));
        return;
    }

    // SAFETY: creates a message-only owner window passing `state_ptr` via
    // `lpCreateParams`, which `WM_NCCREATE` stores in `GWLP_USERDATA`.
    let hwnd = match unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class_pcwstr,
            w!(""),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(hinstance),
            Some(state_ptr.cast()),
        )
    } {
        Ok(hwnd) => hwnd,
        Err(error) => {
            // SAFETY: class was registered on this thread and no window exists.
            let _ = unsafe { UnregisterClassW(class_pcwstr, Some(hinstance)) };
            drop(unsafe { Box::from_raw(state_ptr) });
            let _ = ready_tx.send(Err(ClipboardError::Platform(format!(
                "CreateWindowExW failed: {error}"
            ))));
            return;
        }
    };

    let advertise_result = advertise_delayed_hdrop(hwnd);

    if let Err(error) = advertise_result {
        // Clear provider before DestroyWindow so `WM_RENDERALLFORMATS` cannot run.
        // SAFETY: `hwnd` has not entered the message loop yet and belongs to this thread.
        unsafe {
            (*state_ptr).provider = None;
            let _ = DestroyWindow(hwnd);
            let _ = UnregisterClassW(class_pcwstr, Some(hinstance));
            drop(Box::from_raw(state_ptr));
        }
        let _ = ready_tx.send(Err(error));
        return;
    }

    if ready_tx.send(Ok(hwnd.0 as isize)).is_err() {
        // SAFETY: `hwnd` belongs to this thread.
        unsafe {
            (*state_ptr).provider = None;
            let _ = DestroyWindow(hwnd);
            let _ = UnregisterClassW(class_pcwstr, Some(hinstance));
            drop(Box::from_raw(state_ptr));
        }
        return;
    }

    let mut msg = MSG::default();
    // SAFETY: standard Win32 message loop for the delayed-render owner window.
    loop {
        let status = unsafe { GetMessageW(&raw mut msg, None, 0, 0) }.0;
        if status <= 0 {
            break;
        }
        let _ = unsafe { TranslateMessage(&raw const msg) };
        unsafe { DispatchMessageW(&raw const msg) };
    }

    // SAFETY: `hwnd` was destroyed before `WM_QUIT` ended the loop.
    let _ = unsafe { UnregisterClassW(class_pcwstr, Some(hinstance)) };
    drop(unsafe { Box::from_raw(state_ptr) });
}

fn advertise_delayed_hdrop(hwnd: HWND) -> Result<(), ClipboardError> {
    let _guard = ClipboardGuard::open(Some(hwnd))?;
    // SAFETY: clipboard is open and owned by `hwnd`.
    unsafe { EmptyClipboard() }
        .map_err(|error| ClipboardError::Platform(format!("EmptyClipboard failed: {error}")))?;
    // SAFETY: reset stale thread error state before calling `SetClipboardData`;
    // delayed rendering intentionally returns `NULL` on success, so the wrapper
    // can only distinguish failure through `GetLastError`.
    unsafe { SetLastError(ERROR_SUCCESS) };
    // SAFETY: passing `None` advertises `CF_HDROP` for delayed rendering;
    // Windows will send `WM_RENDERFORMAT` to `hwnd` on demand. Note that
    // `SetClipboardData(..., None)` returns `NULL` with `ERROR_SUCCESS` on
    // success, which `windows` 0.62 maps to `Err(HRESULT(0))`.
    match unsafe { SetClipboardData(u32::from(CF_HDROP.0), None) } {
        Ok(_) => Ok(()),
        Err(error) if error.code().0 == 0 => Ok(()),
        Err(error) => Err(ClipboardError::Platform(format!(
            "SetClipboardData(CF_HDROP, NULL) failed: {error}"
        ))),
    }
}

fn render_provider(state: &mut DelayedState, open_clipboard: Option<HWND>) {
    let Some(provider) = state.provider.take() else {
        return;
    };
    let path = match provider() {
        Ok(path) => path,
        Err(error) => {
            tracing::warn!(%error, "clipboard delayed file-promise provider failed");
            return;
        }
    };
    let hglobal = match alloc_hdrop_hglobal(&[path]) {
        Ok(hglobal) => hglobal,
        Err(error) => {
            tracing::warn!(%error, "failed to encode delayed CF_HDROP payload");
            return;
        }
    };

    let _guard = if let Some(hwnd) = open_clipboard {
        match ClipboardGuard::open(Some(hwnd)) {
            Ok(guard) => Some(guard),
            Err(error) => {
                tracing::warn!(%error, "failed to open clipboard during WM_RENDERALLFORMATS");
                free_hglobal(hglobal);
                return;
            }
        }
    } else {
        None
    };

    if let Err(error) = set_clipboard_hglobal(u32::from(CF_HDROP.0), hglobal) {
        tracing::warn!(%error, "SetClipboardData failed during delayed rendering");
    }
}

unsafe extern "system" fn delayed_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_NCCREATE => {
            // SAFETY: `WM_NCCREATE` delivers a valid `*const CREATESTRUCTW` in `lparam`.
            let cs = unsafe { &*(lparam.0 as *const CREATESTRUCTW) };
            // SAFETY: stores `state_ptr` in `hwnd`'s user-data slot.
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize as _);
            }
            // SAFETY: default non-client creation handling.
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_RENDERFORMAT => {
            if wparam.0 == usize::from(CF_HDROP.0) {
                // SAFETY: `state_ptr` is live on this thread until after the loop exits.
                let state_ptr =
                    unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut DelayedState;
                if let Some(state) = unsafe { state_ptr.as_mut() } {
                    // Per MSDN, the clipboard is already open during `WM_RENDERFORMAT`
                    // and the owner MUST NOT call `OpenClipboard` or `CloseClipboard`.
                    render_provider(state, None);
                }
            }
            LRESULT(0)
        }
        WM_RENDERALLFORMATS => {
            // SAFETY: `state_ptr` is live on this thread until after the loop exits.
            let state_ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut DelayedState;
            if let Some(state) = unsafe { state_ptr.as_mut() } {
                // Per MSDN, `WM_RENDERALLFORMATS` must open and close the clipboard itself.
                render_provider(state, Some(hwnd));
            }
            LRESULT(0)
        }
        WM_DESTROYCLIPBOARD => {
            // SAFETY: another write took ownership; discard the unused provider
            // and tear down the hidden window so the thread does not linger.
            let state_ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut DelayedState;
            if let Some(state) = unsafe { state_ptr.as_mut() } {
                state.provider = None;
            }
            let _ = unsafe { DestroyWindow(hwnd) };
            LRESULT(0)
        }
        WM_CLOSE => {
            // SAFETY: `hwnd` belongs to this thread.
            let _ = unsafe { DestroyWindow(hwnd) };
            LRESULT(0)
        }
        WM_DESTROY => {
            // SAFETY: terminate this thread's message loop.
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        _ => {
            // SAFETY: forward all other messages to Win32 default handling.
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
    }
}

//! Windows clipboard change watcher using a hidden message-only window and
//! `AddClipboardFormatListener` / `WM_CLIPBOARDUPDATE`.

use crate::content::ClipboardEvent;
use crate::error::ClipboardError;
use crate::sys::windows::{
    has_files_available, has_html_available, has_image_available, has_text_available,
    register_format,
};
use std::ffi::c_void;
use std::mem::size_of;
use std::sync::mpsc;
use std::thread;

use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::DataExchange::{
    AddClipboardFormatListener, RemoveClipboardFormatListener,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CREATESTRUCTW, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GWLP_USERDATA,
    GetMessageW, GetWindowLongPtrW, HWND_MESSAGE, MSG, PostMessageW, PostQuitMessage,
    RegisterClassExW, SetWindowLongPtrW, TranslateMessage, UnregisterClassW, WINDOW_EX_STYLE,
    WINDOW_STYLE, WM_CLIPBOARDUPDATE, WM_CLOSE, WM_DESTROY, WM_NCCREATE, WNDCLASSEXW,
};
use windows::core::{PCWSTR, w};

struct WatchState {
    sender: async_channel::Sender<ClipboardEvent>,
    cf_html: u32,
    cf_png: u32,
}

/// Owns the hidden message-only window listening for `WM_CLIPBOARDUPDATE`.
///
/// Dropping the guard closes the event channel, posts `WM_CLOSE` to wake the
/// message loop, and waits for the watcher thread to unregister its class and
/// exit.
pub struct WindowsWatchGuard {
    hwnd: isize,
    event_tx: async_channel::Sender<ClipboardEvent>,
    thread: Option<thread::JoinHandle<()>>,
}

impl std::fmt::Debug for WindowsWatchGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WindowsWatchGuard").finish_non_exhaustive()
    }
}

impl Drop for WindowsWatchGuard {
    fn drop(&mut self) {
        self.event_tx.close();
        if self.hwnd != 0 {
            let hwnd = HWND(self.hwnd as *mut c_void);
            // SAFETY: `PostMessageW` is thread-safe; if the window already
            // closed on its own, Win32 simply returns an error we ignore.
            let _ = unsafe { PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)) };
        }
        if let Some(handle) = self.thread.take()
            && handle.thread().id() != thread::current().id()
        {
            let _ = handle.join();
        }
    }
}

/// Start watching clipboard changes via `AddClipboardFormatListener`.
///
/// Waits until the message-only window has registered its clipboard format
/// listener before returning, so changes written immediately afterwards are
/// guaranteed to be observed.
pub fn start_watch()
-> Result<(async_channel::Receiver<ClipboardEvent>, WindowsWatchGuard), ClipboardError> {
    let cf_html = register_format("HTML Format")?;
    let cf_png = register_format("PNG")?;

    let (event_tx, event_rx) = async_channel::unbounded();
    let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<isize, ClipboardError>>(1);
    let thread_event_tx = event_tx.clone();

    let handle = thread::Builder::new()
        .name("waterkit-clipboard-watch".into())
        .spawn(move || run_watcher_loop(thread_event_tx, cf_html, cf_png, ready_tx))
        .map_err(|error| {
            ClipboardError::Platform(format!("failed to spawn clipboard watcher thread: {error}"))
        })?;

    match ready_rx.recv() {
        Ok(Ok(hwnd)) => Ok((
            event_rx,
            WindowsWatchGuard {
                hwnd,
                event_tx,
                thread: Some(handle),
            },
        )),
        Ok(Err(error)) => {
            let _ = handle.join();
            Err(error)
        }
        Err(_) => {
            let _ = handle.join();
            Err(ClipboardError::Platform(
                "clipboard watcher thread exited before initializing".into(),
            ))
        }
    }
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "WNDCLASSEXW::cbSize is a small constant struct size"
)]
fn run_watcher_loop(
    sender: async_channel::Sender<ClipboardEvent>,
    cf_html: u32,
    cf_png: u32,
    ready_tx: mpsc::SyncSender<Result<isize, ClipboardError>>,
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

    let state = Box::new(WatchState {
        sender,
        cf_html,
        cf_png,
    });
    let state_ptr = Box::into_raw(state);

    let class_name: Vec<u16> = format!("WaterkitClipboardWatcher_{state_ptr:p}\0")
        .encode_utf16()
        .collect();
    let class_pcwstr = PCWSTR(class_name.as_ptr());

    let wnd_class = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(watcher_wndproc),
        hInstance: hinstance,
        lpszClassName: class_pcwstr,
        ..Default::default()
    };

    // SAFETY: `wnd_class` points to valid class metadata with a live UTF-16 name.
    if unsafe { RegisterClassExW(&raw const wnd_class) } == 0 {
        let error = windows::core::Error::from_thread();
        // SAFETY: window was never created, so `state_ptr` has no other owner.
        drop(unsafe { Box::from_raw(state_ptr) });
        let _ = ready_tx.send(Err(ClipboardError::Platform(format!(
            "RegisterClassExW failed: {error}"
        ))));
        return;
    }

    // SAFETY: creates a message-only window (`HWND_MESSAGE`) passing `state_ptr`
    // via `lpCreateParams`, which `WM_NCCREATE` stores in `GWLP_USERDATA`.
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
            // SAFETY: window creation failed, so `state_ptr` is uniquely owned here.
            drop(unsafe { Box::from_raw(state_ptr) });
            let _ = ready_tx.send(Err(ClipboardError::Platform(format!(
                "CreateWindowExW failed: {error}"
            ))));
            return;
        }
    };

    // SAFETY: `hwnd` is a valid window owned by this thread.
    if let Err(error) = unsafe { AddClipboardFormatListener(hwnd) } {
        // SAFETY: `hwnd` was created on this thread; destroying it tears down
        // the window before we unregister the class and reclaim `state_ptr`.
        let _ = unsafe { DestroyWindow(hwnd) };
        let _ = unsafe { UnregisterClassW(class_pcwstr, Some(hinstance)) };
        drop(unsafe { Box::from_raw(state_ptr) });
        let _ = ready_tx.send(Err(ClipboardError::Platform(format!(
            "AddClipboardFormatListener failed: {error}"
        ))));
        return;
    }

    if ready_tx.send(Ok(hwnd.0 as isize)).is_err() {
        // Caller dropped before receiving the handle; tear down immediately.
        // SAFETY: `hwnd` belongs to this thread.
        let _ = unsafe { DestroyWindow(hwnd) };
        let _ = unsafe { UnregisterClassW(class_pcwstr, Some(hinstance)) };
        drop(unsafe { Box::from_raw(state_ptr) });
        return;
    }

    let mut msg = MSG::default();
    // SAFETY: standard Win32 message loop for windows owned by this thread.
    // `GetMessageW` returns 0 on `WM_QUIT` and -1 on error.
    loop {
        let status = unsafe { GetMessageW(&raw mut msg, None, 0, 0) }.0;
        if status <= 0 {
            break;
        }
        let _ = unsafe { TranslateMessage(&raw const msg) };
        unsafe { DispatchMessageW(&raw const msg) };
    }

    // SAFETY: the window was destroyed inside `WM_CLOSE`/`WM_DESTROY` before
    // `WM_QUIT` terminated the loop, so `watcher_wndproc` can no longer run.
    let _ = unsafe { UnregisterClassW(class_pcwstr, Some(hinstance)) };
    drop(unsafe { Box::from_raw(state_ptr) });
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "GWLP_USERDATA stores a pointer-sized integer; cast via `as _` matches both 32-bit and 64-bit Windows"
)]
unsafe extern "system" fn watcher_wndproc(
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
        WM_CLIPBOARDUPDATE => {
            // SAFETY: reads the `WatchState` pointer installed by `WM_NCCREATE`,
            // which remains live until after `GetMessageW` exits.
            let state_ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const WatchState;
            if let Some(state) = unsafe { state_ptr.as_ref() } {
                let event = ClipboardEvent::new(
                    has_text_available().unwrap_or(false),
                    has_html_available(state.cf_html).unwrap_or(false),
                    has_files_available().unwrap_or(false),
                    has_image_available(state.cf_png).unwrap_or(false),
                );
                if state.sender.try_send(event).is_err() {
                    // Receiver dropped; destroy window to end the watcher thread.
                    // SAFETY: `hwnd` belongs to this thread.
                    let _ = unsafe { DestroyWindow(hwnd) };
                }
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            // SAFETY: `hwnd` belongs to this thread.
            let _ = unsafe { DestroyWindow(hwnd) };
            LRESULT(0)
        }
        WM_DESTROY => {
            // SAFETY: unregister listener and exit message loop on this thread.
            let _ = unsafe { RemoveClipboardFormatListener(hwnd) };
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        _ => {
            // SAFETY: forward all other messages to Win32 default handling.
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
    }
}

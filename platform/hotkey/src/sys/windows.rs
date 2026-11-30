//! Win32 `RegisterHotKey` / `UnregisterHotKey` implementation.
//!
//! Spawns a dedicated Win32 message-pump thread per registration so shortcut
//! delivery works regardless of whether the host runs a GUI `HWND` loop or a
//! background task.

use std::sync::mpsc;
use std::thread::{self, JoinHandle};

use windows::Win32::Foundation::{ERROR_HOTKEY_ALREADY_REGISTERED, LPARAM, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, RegisterHotKey,
    UnregisterHotKey,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetMessageW, MSG, PM_NOREMOVE, PeekMessageW, PostThreadMessageW, WM_HOTKEY, WM_QUIT,
};

use crate::{Hotkey, HotkeyCapabilities, HotkeyError, HotkeyEvent, Modifiers, keymap};

const HOTKEY_ID: i32 = 1;

fn win32_modifiers(mods: Modifiers) -> HOT_KEY_MODIFIERS {
    let mut flags = MOD_NOREPEAT;
    if mods.contains(Modifiers::CONTROL) {
        flags |= MOD_CONTROL;
    }
    if mods.contains(Modifiers::ALT) {
        flags |= MOD_ALT;
    }
    if mods.contains(Modifiers::SHIFT) {
        flags |= MOD_SHIFT;
    }
    if mods.contains(Modifiers::SUPER) {
        flags |= MOD_WIN;
    }
    flags
}

pub const fn capabilities() -> HotkeyCapabilities {
    HotkeyCapabilities { available: true }
}

pub struct GlobalHotkeyInner {
    thread_id: u32,
    join: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for GlobalHotkeyInner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GlobalHotkeyInner")
            .field("thread_id", &self.thread_id)
            .finish_non_exhaustive()
    }
}

impl GlobalHotkeyInner {
    #[allow(
        clippy::unused_async,
        reason = "matches the cross-platform sys::GlobalHotkeyInner::register signature"
    )]
    pub async fn register(
        hotkey: &Hotkey,
        sender: async_channel::Sender<HotkeyEvent>,
    ) -> Result<Self, HotkeyError> {
        let vk = keymap::windows_virtual_key(hotkey.key())?;
        let fs_modifiers = win32_modifiers(hotkey.modifiers());
        let label = format!("{hotkey:?}");

        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<u32, HotkeyError>>(1);
        let join = thread::Builder::new()
            .name("waterkit-hotkey-win32".to_owned())
            .spawn(move || {
                let mut msg = MSG::default();
                // Ensure the thread owns a Win32 message queue before the
                // parent thread can post `WM_QUIT` on drop.
                let _ = unsafe { PeekMessageW(&raw mut msg, None, 0, 0, PM_NOREMOVE) };
                let thread_id = unsafe { GetCurrentThreadId() };

                if let Err(err) = unsafe { RegisterHotKey(None, HOTKEY_ID, fs_modifiers, vk) } {
                    let already_registered =
                        windows::core::HRESULT::from(ERROR_HOTKEY_ALREADY_REGISTERED);
                    let mapped = if err.code() == already_registered {
                        HotkeyError::AlreadyRegistered(label)
                    } else {
                        HotkeyError::Platform(format!("RegisterHotKey failed: {err}"))
                    };
                    let _ = ready_tx.send(Err(mapped));
                    return;
                }

                if ready_tx.send(Ok(thread_id)).is_err() {
                    let _ = unsafe { UnregisterHotKey(None, HOTKEY_ID) };
                    return;
                }

                loop {
                    let status = unsafe { GetMessageW(&raw mut msg, None, 0, 0) };
                    if status.0 <= 0 || msg.message == WM_QUIT {
                        break;
                    }
                    if msg.message == WM_HOTKEY && sender.send_blocking(HotkeyEvent::now()).is_err()
                    {
                        break;
                    }
                }

                let _ = unsafe { UnregisterHotKey(None, HOTKEY_ID) };
            })
            .map_err(|err| {
                HotkeyError::Platform(format!("failed to spawn Win32 hotkey thread: {err}"))
            })?;

        match ready_rx.recv() {
            Ok(Ok(thread_id)) => Ok(Self {
                thread_id,
                join: Some(join),
            }),
            Ok(Err(err)) => {
                let _ = join.join();
                Err(err)
            }
            Err(err) => {
                let _ = join.join();
                Err(HotkeyError::Platform(format!(
                    "Win32 hotkey thread terminated during setup: {err}"
                )))
            }
        }
    }
}

impl Drop for GlobalHotkeyInner {
    fn drop(&mut self) {
        let _ = unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) };
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

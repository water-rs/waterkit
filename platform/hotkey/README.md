# waterkit-hotkey

System-wide global keyboard shortcut registration for [Waterkit](https://github.com/water-rs/waterkit).

- **macOS:** Carbon `RegisterEventHotKey` / `InstallEventHandler` (`kEventHotKeyPressed`), unregistered via `UnregisterEventHotKey` and `RemoveEventHandler` on drop.
- **Windows:** Win32 `RegisterHotKey` (`MOD_NOREPEAT`) on a dedicated message-pump thread, unregistered via `UnregisterHotKey` on drop.
- **Linux (Wayland):** XDG Desktop Portal `org.freedesktop.portal.GlobalShortcuts` (`CreateSession` + `BindShortcuts` + `Activated`), closing the portal session on drop.
- **Linux (X11):** Root-window `GrabKey` across CapsLock/NumLock modifier masks, woken via `poll(2)` without sleep loops and released via `UngrabKey` on drop.
- **iOS, Android, WebAssembly:** Reports `capabilities().available() == false` and fails `GlobalHotkey::new` with `HotkeyError::Unsupported`.

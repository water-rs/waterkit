//! Cross-platform system-wide global keyboard shortcut registration.
//!
//! [`GlobalHotkey`] registers an OS-level shortcut that fires even while
//! another application holds keyboard focus (drop-down terminals, launchers,
//! capture overlays). Dropping [`GlobalHotkey`] releases the OS registration
//! and closes its [`events`](GlobalHotkey::events) stream.
//!
//! # Platform Backends
//!
//! - **macOS:** Carbon `RegisterEventHotKey` / `InstallEventHandler`
//!   (`kEventHotKeyPressed`).
//! - **Windows:** Win32 `RegisterHotKey` (`MOD_NOREPEAT`) on an isolated
//!   message-pump thread.
//! - **Linux (Wayland):** XDG Desktop Portal
//!   `org.freedesktop.portal.GlobalShortcuts`.
//! - **Linux (X11):** Root-window `GrabKey` across lock-modifier masks with
//!   `poll(2)` wakeup on teardown.
//! - **iOS, Android, WebAssembly:** [`capabilities()`] reports
//!   `available() == false`, and [`GlobalHotkey::new`] returns
//!   [`HotkeyError::Unsupported`].

#![warn(missing_docs)]
#![warn(missing_debug_implementations)]

mod keymap;
mod sys;

use std::fmt;

pub use keyboard_types::{Code, Key, NamedKey};
use waterkit_core::{Capabilities, Timestamp};

/// Key component of a [`Hotkey`]: either a logical W3C `KeyboardEvent.key` or
/// a physical W3C `KeyboardEvent.code` scan position.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum HotkeyKey {
    /// Layout-resolved logical key (`Key::Character("u".into())`,
    /// `Key::Named(NamedKey::F12)`, ...).
    Logical(Key),
    /// Layout-independent physical key position (`Code::KeyU`, `Code::F12`,
    /// `Code::Backquote`, ...).
    Physical(Code),
}

impl From<Key> for HotkeyKey {
    fn from(key: Key) -> Self {
        Self::Logical(key)
    }
}

impl From<NamedKey> for HotkeyKey {
    fn from(key: NamedKey) -> Self {
        Self::Logical(Key::Named(key))
    }
}

impl From<Code> for HotkeyKey {
    fn from(code: Code) -> Self {
        Self::Physical(code)
    }
}

/// Modifier keys held alongside a [`HotkeyKey`].
#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct Modifiers(u8);

impl Modifiers {
    /// The Control key (`⌃` on macOS, `Ctrl` on Windows and Linux).
    pub const CONTROL: Self = Self(0b0001);
    /// The Alt / Option key (`⌥` on macOS, `Alt` on Windows and Linux).
    pub const ALT: Self = Self(0b0010);
    /// The Shift key (`⇧` on macOS, `Shift` on Windows and Linux).
    pub const SHIFT: Self = Self(0b0100);
    /// The Super / Command / Windows key (`⌘` on macOS, `Win` on Windows,
    /// `Super` / `Mod4` on Linux).
    pub const SUPER: Self = Self(0b1000);
    /// Platform command accelerator: [`Self::SUPER`] on macOS and
    /// [`Self::CONTROL`] on Windows and Linux.
    pub const COMMAND: Self = if cfg!(target_os = "macos") {
        Self::SUPER
    } else {
        Self::CONTROL
    };

    /// Empty modifier set (suitable for function-key hotkeys such as `F12`).
    #[must_use]
    pub const fn empty() -> Self {
        Self(0)
    }

    /// Returns `true` when every modifier bit in `other` is present in `self`.
    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// Returns `true` when no modifiers are set.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
}

impl std::ops::BitOr for Modifiers {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

impl std::ops::BitOrAssign for Modifiers {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

impl std::ops::BitAnd for Modifiers {
    type Output = Self;

    fn bitand(self, rhs: Self) -> Self::Output {
        Self(self.0 & rhs.0)
    }
}

impl fmt::Debug for Modifiers {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut first = true;
        for (flag, label) in [
            (Self::CONTROL, "CONTROL"),
            (Self::ALT, "ALT"),
            (Self::SHIFT, "SHIFT"),
            (Self::SUPER, "SUPER"),
        ] {
            if self.contains(flag) {
                if !first {
                    f.write_str(" | ")?;
                }
                first = false;
                f.write_str(label)?;
            }
        }
        if first {
            f.write_str("(empty)")?;
        }
        Ok(())
    }
}

/// System-wide shortcut chord description passed to [`GlobalHotkey::new`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Hotkey {
    pub(crate) key: HotkeyKey,
    pub(crate) modifiers: Modifiers,
    pub(crate) description: Option<String>,
}

impl Hotkey {
    /// Creates a global shortcut chord from `key` and `modifiers`.
    #[must_use]
    pub fn new(key: impl Into<HotkeyKey>, modifiers: Modifiers) -> Self {
        Self {
            key: key.into(),
            modifiers,
            description: None,
        }
    }

    /// Attaches a human-readable action description surfaced by desktop
    /// shortcut settings (such as the XDG `GlobalShortcuts` portal).
    #[must_use]
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Returns the key component of this chord.
    #[must_use]
    pub const fn key(&self) -> &HotkeyKey {
        &self.key
    }

    /// Returns the modifier set of this chord.
    #[must_use]
    pub const fn modifiers(&self) -> Modifiers {
        self.modifiers
    }

    /// Returns the optional human-readable action description.
    #[must_use]
    pub fn description(&self) -> Option<&str> {
        self.description.as_deref()
    }
}

/// One activation of a [`GlobalHotkey`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct HotkeyEvent {
    timestamp: Timestamp,
}

impl HotkeyEvent {
    #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
    #[must_use]
    pub(crate) fn now() -> Self {
        Self {
            timestamp: Timestamp::now(),
        }
    }

    /// Instant at which the shortcut press was delivered by the OS.
    #[must_use]
    pub const fn timestamp(&self) -> Timestamp {
        self.timestamp
    }
}

/// Runtime capability report for global keyboard shortcuts on this host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct HotkeyCapabilities {
    pub(crate) available: bool,
}

impl Capabilities for HotkeyCapabilities {
    fn available(&self) -> bool {
        self.available
    }
}

/// Queries whether the current platform and desktop session can register
/// global shortcuts.
#[must_use]
#[allow(
    clippy::missing_const_for_fn,
    reason = "Linux probes WAYLAND_DISPLAY / DISPLAY environment variables at runtime"
)]
pub fn capabilities() -> HotkeyCapabilities {
    sys::capabilities()
}

/// Errors returned when registering a [`GlobalHotkey`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum HotkeyError {
    /// The current platform or display server does not support global
    /// keyboard shortcuts.
    #[error("global keyboard shortcuts are unsupported on this platform")]
    Unsupported,
    /// The requested key or modifier combination has no representation on the
    /// current platform.
    #[error("hotkey cannot be mapped on this platform: {0}")]
    UnmappableKey(String),
    /// Another application or active registration already owns this shortcut.
    #[error("hotkey is already registered: {0}")]
    AlreadyRegistered(String),
    /// The OS or desktop portal denied permission to register the shortcut.
    #[error("permission denied while registering hotkey: {0}")]
    PermissionDenied(String),
    /// Underlying platform API failure.
    #[error("platform hotkey error: {0}")]
    Platform(String),
}

/// An active OS global shortcut registration.
///
/// Dropping this handle unregisters the shortcut from the operating system and
/// terminates the stream returned by [`Self::events`].
#[derive(Debug)]
pub struct GlobalHotkey {
    hotkey: Hotkey,
    #[expect(
        dead_code,
        reason = "the inner handle exists so its Drop unregisters the OS shortcut"
    )]
    inner: sys::GlobalHotkeyInner,
    events: async_channel::Receiver<HotkeyEvent>,
}

impl GlobalHotkey {
    /// Registers `hotkey` with the operating system.
    ///
    /// # Errors
    ///
    /// Returns [`HotkeyError::Unsupported`] on platforms without system-wide
    /// shortcuts, [`HotkeyError::UnmappableKey`] when `hotkey` has no native
    /// keycode/keysym, [`HotkeyError::AlreadyRegistered`] when another client
    /// owns the chord, [`HotkeyError::PermissionDenied`] when rejected by the
    /// OS or portal, and [`HotkeyError::Platform`] on transport or OS errors.
    pub async fn new(hotkey: Hotkey) -> Result<Self, HotkeyError> {
        let (sender, events) = async_channel::unbounded();
        let inner = sys::GlobalHotkeyInner::register(&hotkey, sender).await?;
        Ok(Self {
            hotkey,
            inner,
            events,
        })
    }

    /// Returns the chord this handle was registered with.
    #[must_use]
    pub const fn hotkey(&self) -> &Hotkey {
        &self.hotkey
    }

    /// Stream of activations for this shortcut.
    ///
    /// Ends automatically when this [`GlobalHotkey`] is dropped.
    pub fn events(&self) -> impl futures::Stream<Item = HotkeyEvent> + Send + 'static {
        self.events.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modifiers_bitwise_algebra_and_debug_format() {
        let empty = Modifiers::empty();
        assert!(empty.is_empty());
        assert_eq!(format!("{empty:?}"), "(empty)");

        let mut mods = Modifiers::CONTROL | Modifiers::ALT;
        mods |= Modifiers::SHIFT;
        assert!(mods.contains(Modifiers::CONTROL));
        assert!(mods.contains(Modifiers::ALT));
        assert!(mods.contains(Modifiers::SHIFT));
        assert!(!mods.contains(Modifiers::SUPER));
        assert_eq!(
            mods & (Modifiers::CONTROL | Modifiers::SUPER),
            Modifiers::CONTROL
        );
        assert_eq!(format!("{mods:?}"), "CONTROL | ALT | SHIFT");
    }

    #[test]
    fn hotkey_builder_preserves_key_modifiers_and_description() {
        let chord = Hotkey::new(NamedKey::F12, Modifiers::empty())
            .with_description("Toggle quick terminal");
        assert_eq!(chord.key(), &HotkeyKey::Logical(Key::Named(NamedKey::F12)));
        assert_eq!(chord.modifiers(), Modifiers::empty());
        assert_eq!(chord.description(), Some("Toggle quick terminal"));

        let physical = Hotkey::new(Code::Backquote, Modifiers::CONTROL | Modifiers::SUPER);
        assert_eq!(physical.key(), &HotkeyKey::Physical(Code::Backquote));
        assert!(physical.description().is_none());
    }

    #[test]
    fn keymap_tables_cover_letters_digits_fkeys_and_navigation() {
        let f12 = Hotkey::new(NamedKey::F12, Modifiers::empty());
        assert_eq!(keymap::macos_virtual_key(f12.key()).unwrap(), 0x6F);
        assert_eq!(keymap::windows_virtual_key(f12.key()).unwrap(), 0x7B);
        assert_eq!(keymap::x11_keysym(f12.key()).unwrap(), 0xFFC9);
        assert_eq!(keymap::portal_trigger(&f12).unwrap(), "F12");

        let chord = Hotkey::new(
            Key::Character("u".into()),
            Modifiers::CONTROL | Modifiers::ALT | Modifiers::SHIFT | Modifiers::SUPER,
        );
        assert_eq!(keymap::macos_virtual_key(chord.key()).unwrap(), 0x20);
        assert_eq!(keymap::windows_virtual_key(chord.key()).unwrap(), 0x55);
        assert_eq!(keymap::x11_keysym(chord.key()).unwrap(), u32::from(b'u'));
        assert_eq!(
            keymap::portal_trigger(&chord).unwrap(),
            "CTRL+ALT+SHIFT+LOGO+u"
        );

        let phys = Hotkey::new(Code::Backquote, Modifiers::CONTROL);
        assert_eq!(keymap::macos_virtual_key(phys.key()).unwrap(), 0x32);
        assert_eq!(keymap::windows_virtual_key(phys.key()).unwrap(), 0xC0);
        assert_eq!(keymap::x11_keysym(phys.key()).unwrap(), u32::from(b'`'));
        assert_eq!(keymap::portal_trigger(&phys).unwrap(), "CTRL+grave");
    }
}

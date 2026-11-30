use crate::{Hotkey, HotkeyCapabilities, HotkeyError, HotkeyEvent};

#[derive(Debug)]
pub struct GlobalHotkeyInner;

pub const fn capabilities() -> HotkeyCapabilities {
    HotkeyCapabilities { available: false }
}

impl GlobalHotkeyInner {
    #[allow(
        clippy::unused_async,
        reason = "matches the cross-platform sys::GlobalHotkeyInner::register signature"
    )]
    pub async fn register(
        _hotkey: &Hotkey,
        _sender: async_channel::Sender<HotkeyEvent>,
    ) -> Result<Self, HotkeyError> {
        Err(HotkeyError::Unsupported)
    }
}

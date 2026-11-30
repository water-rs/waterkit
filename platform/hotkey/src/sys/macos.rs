//! macOS Carbon `RegisterEventHotKey` / `InstallEventHandler` implementation.
//!
//! Each [`GlobalHotkeyInner`] installs its own Carbon event handler carrying a
//! per-registration user-data box and a unique `(signature, id)` pair derived
//! from that box's heap address, returning `eventNotHandledErr` whenever an
//! event targets a different hotkey id so Carbon chains across all active
//! registrations without any global state.

use std::ffi::c_void;
use std::ptr;

use objc2::MainThreadMarker;

use crate::{Hotkey, HotkeyCapabilities, HotkeyError, HotkeyEvent, keymap};

type OSStatus = i32;
type EventTargetRef = *mut c_void;
type EventHandlerCallRef = *mut c_void;
type EventRef = *mut c_void;
type EventHandlerRef = *mut c_void;
type EventHotKeyRef = *mut c_void;
type EventHandlerUPP = unsafe extern "C" fn(EventHandlerCallRef, EventRef, *mut c_void) -> OSStatus;

const NO_ERR: OSStatus = 0;
/// Carbon `CarbonEventsCore.h`: `eventNotHandledErr` — passes the event down
/// the handler chain to other registered hotkey handlers.
const EVENT_NOT_HANDLED_ERR: OSStatus = -9874;
/// Carbon `CarbonEventsCore.h`: `eventHotKeyExistsErr` — another client or
/// registration already owns this `(keyCode, modifiers)` chord.
const EVENT_HOT_KEY_EXISTS_ERR: OSStatus = -9878;

/// `FourCC` `'keyb'` (`kEventClassKeyboard` in `CarbonEvents.h`).
const EVENT_CLASS_KEYBOARD: u32 = u32::from_be_bytes(*b"keyb");
/// `kEventHotKeyPressed` in `CarbonEvents.h`.
const EVENT_HOT_KEY_PRESSED: u32 = 5;
/// `FourCC` `'----'` (`kEventParamDirectObject` in `CarbonEvents.h`).
const EVENT_PARAM_DIRECT_OBJECT: u32 = u32::from_be_bytes(*b"----");
/// `FourCC` `'hkid'` (`typeEventHotKeyID` in `CarbonEvents.h`).
const TYPE_EVENT_HOT_KEY_ID: u32 = u32::from_be_bytes(*b"hkid");
/// `FourCC` `'wkhk'` identifying `waterkit-hotkey` registrations.
const HOTKEY_SIGNATURE: u32 = u32::from_be_bytes(*b"wkhk");

#[repr(C)]
#[derive(Clone, Copy)]
struct EventTypeSpec {
    event_class: u32,
    event_kind: u32,
}

#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq)]
struct EventHotKeyID {
    signature: u32,
    id: u32,
}

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    fn GetApplicationEventTarget() -> EventTargetRef;
    fn InstallEventHandler(
        in_target: EventTargetRef,
        in_handler: EventHandlerUPP,
        in_num_types: usize,
        in_list: *const EventTypeSpec,
        in_user_data: *mut c_void,
        out_ref: *mut EventHandlerRef,
    ) -> OSStatus;
    fn RemoveEventHandler(in_handler_ref: EventHandlerRef) -> OSStatus;
    fn RegisterEventHotKey(
        in_hot_key_code: u32,
        in_hot_key_modifiers: u32,
        in_hot_key_id: EventHotKeyID,
        in_target: EventTargetRef,
        in_options: u32,
        out_ref: *mut EventHotKeyRef,
    ) -> OSStatus;
    fn UnregisterEventHotKey(in_hot_key: EventHotKeyRef) -> OSStatus;
    fn GetEventParameter(
        in_event: EventRef,
        in_name: u32,
        in_desired_type: u32,
        out_actual_type: *mut u32,
        in_buffer_size: usize,
        out_actual_size: *mut usize,
        out_data: *mut c_void,
    ) -> OSStatus;
}

struct HandlerContext {
    expected_id: EventHotKeyID,
    sender: async_channel::Sender<HotkeyEvent>,
}

unsafe extern "C" fn hotkey_event_handler(
    _next_handler: EventHandlerCallRef,
    event: EventRef,
    user_data: *mut c_void,
) -> OSStatus {
    let context = unsafe { &*(user_data.cast::<HandlerContext>()) };
    let mut actual_id = EventHotKeyID {
        signature: 0,
        id: 0,
    };
    let status = unsafe {
        GetEventParameter(
            event,
            EVENT_PARAM_DIRECT_OBJECT,
            TYPE_EVENT_HOT_KEY_ID,
            ptr::null_mut(),
            size_of::<EventHotKeyID>(),
            ptr::null_mut(),
            (&raw mut actual_id).cast::<c_void>(),
        )
    };
    if status != NO_ERR || actual_id != context.expected_id {
        return EVENT_NOT_HANDLED_ERR;
    }
    let _ = context.sender.try_send(HotkeyEvent::now());
    NO_ERR
}

fn run_on_main_thread<R: Send>(f: impl FnOnce() -> R + Send) -> R {
    if MainThreadMarker::new().is_some() {
        f()
    } else {
        dispatch2::run_on_main(|_mtm| f())
    }
}

pub const fn capabilities() -> HotkeyCapabilities {
    HotkeyCapabilities { available: true }
}

pub struct GlobalHotkeyInner {
    hotkey_ref: usize,
    handler_ref: usize,
    context_ptr: usize,
}

impl std::fmt::Debug for GlobalHotkeyInner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GlobalHotkeyInner").finish_non_exhaustive()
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
        let key_code = keymap::macos_virtual_key(hotkey.key())?;
        let modifiers = keymap::macos_modifiers(hotkey.modifiers());
        let label = format!("{hotkey:?}");

        run_on_main_thread(move || {
            // Allocate the context first so its unique address seeds a
            // collision-free 32-bit id (8-byte aligned heap boxes differ in
            // bits 3..35 across live allocations).
            let mut context = Box::new(HandlerContext {
                expected_id: EventHotKeyID {
                    signature: HOTKEY_SIGNATURE,
                    id: 0,
                },
                sender,
            });
            #[expect(
                clippy::cast_possible_truncation,
                reason = "shifted heap address produces a per-live-box Carbon hotkey identifier"
            )]
            let id = ((&raw const *context as usize) >> 3) as u32;
            let expected_id = EventHotKeyID {
                signature: HOTKEY_SIGNATURE,
                id,
            };
            context.expected_id = expected_id;
            let context_raw = Box::into_raw(context);

            let target = unsafe { GetApplicationEventTarget() };
            if target.is_null() {
                drop(unsafe { Box::from_raw(context_raw) });
                return Err(HotkeyError::Platform(
                    "GetApplicationEventTarget returned null".to_owned(),
                ));
            }

            let spec = EventTypeSpec {
                event_class: EVENT_CLASS_KEYBOARD,
                event_kind: EVENT_HOT_KEY_PRESSED,
            };
            let mut handler_ref: EventHandlerRef = ptr::null_mut();
            let install_status = unsafe {
                InstallEventHandler(
                    target,
                    hotkey_event_handler,
                    1,
                    &raw const spec,
                    context_raw.cast::<c_void>(),
                    &raw mut handler_ref,
                )
            };
            if install_status != NO_ERR {
                drop(unsafe { Box::from_raw(context_raw) });
                return Err(HotkeyError::Platform(format!(
                    "InstallEventHandler failed with OSStatus {install_status}"
                )));
            }

            let mut hotkey_ref: EventHotKeyRef = ptr::null_mut();
            let reg_status = unsafe {
                RegisterEventHotKey(
                    key_code,
                    modifiers,
                    expected_id,
                    target,
                    0,
                    &raw mut hotkey_ref,
                )
            };
            if reg_status != NO_ERR {
                let _ = unsafe { RemoveEventHandler(handler_ref) };
                drop(unsafe { Box::from_raw(context_raw) });
                return if reg_status == EVENT_HOT_KEY_EXISTS_ERR {
                    Err(HotkeyError::AlreadyRegistered(label))
                } else {
                    Err(HotkeyError::Platform(format!(
                        "RegisterEventHotKey failed with OSStatus {reg_status}"
                    )))
                };
            }

            Ok(Self {
                hotkey_ref: hotkey_ref as usize,
                handler_ref: handler_ref as usize,
                context_ptr: context_raw as usize,
            })
        })
    }
}

impl Drop for GlobalHotkeyInner {
    fn drop(&mut self) {
        let hotkey_ref = self.hotkey_ref;
        let handler_ref = self.handler_ref;
        let context_ptr = self.context_ptr;
        run_on_main_thread(move || {
            let _ = unsafe { UnregisterEventHotKey(hotkey_ref as EventHotKeyRef) };
            let _ = unsafe { RemoveEventHandler(handler_ref as EventHandlerRef) };
            drop(unsafe { Box::from_raw(context_ptr as *mut HandlerContext) });
        });
    }
}

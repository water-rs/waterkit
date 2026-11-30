//! Linux global shortcuts: XDG Desktop Portal `org.freedesktop.portal.GlobalShortcuts`
//! under Wayland and event-driven X11 root-window `GrabKey` under X11.

use std::collections::HashMap;
use std::os::unix::net::UnixStream;
use std::thread::{self, JoinHandle};

use futures::{FutureExt as _, StreamExt as _};
use rustix::event::{PollFd, PollFlags, poll};
use rustix::io::Errno;
use x11rb::connection::Connection as _;
use x11rb::errors::{ConnectionError, ReplyError};
use x11rb::protocol::ErrorKind;
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{ConnectionExt as _, GrabMode, Keycode, ModMask};
use x11rb::rust_connection::RustConnection;
use zbus::{Connection, ObjectPath, OwnedObjectPath, OwnedVariant};

use crate::{Hotkey, HotkeyCapabilities, HotkeyError, HotkeyEvent, Modifiers, keymap};

const PORTAL_BUS: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const GLOBAL_SHORTCUTS_IFACE: &str = "org.freedesktop.portal.GlobalShortcuts";
const REQUEST_IFACE: &str = "org.freedesktop.portal.Request";
const SESSION_IFACE: &str = "org.freedesktop.portal.Session";
const SHORTCUT_ID: &str = "waterkit-shortcut";

pub fn capabilities() -> HotkeyCapabilities {
    let available =
        std::env::var_os("WAYLAND_DISPLAY").is_some() || std::env::var_os("DISPLAY").is_some();
    HotkeyCapabilities { available }
}

pub enum GlobalHotkeyInner {
    Wayland {
        stop_tx: Option<async_channel::Sender<()>>,
        join: Option<JoinHandle<()>>,
    },
    X11 {
        wake_tx: Option<UnixStream>,
        join: Option<JoinHandle<()>>,
    },
}

impl std::fmt::Debug for GlobalHotkeyInner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GlobalHotkeyInner").finish_non_exhaustive()
    }
}

impl GlobalHotkeyInner {
    pub async fn register(
        hotkey: &Hotkey,
        sender: async_channel::Sender<HotkeyEvent>,
    ) -> Result<Self, HotkeyError> {
        if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            return register_wayland_portal(hotkey, sender).await;
        }
        if std::env::var_os("DISPLAY").is_some() {
            return register_x11(hotkey, sender);
        }
        Err(HotkeyError::Unsupported)
    }
}

impl Drop for GlobalHotkeyInner {
    fn drop(&mut self) {
        match self {
            Self::Wayland { stop_tx, join } => {
                drop(stop_tx.take());
                if let Some(join) = join.take() {
                    let _ = join.join();
                }
            }
            Self::X11 { wake_tx, join } => {
                // Closing `wake_tx` raises `POLLHUP | POLLIN` on `wake_rx`
                // inside the X11 listener thread immediately, with zero sleep
                // polling.
                drop(wake_tx.take());
                if let Some(join) = join.take() {
                    let _ = join.join();
                }
            }
        }
    }
}

// ---- Wayland XDG Desktop Portal (`org.freedesktop.portal.GlobalShortcuts`) ----

fn unique_token(prefix: &str) -> String {
    let nanos = waterkit_core::Timestamp::now()
        .as_nanosecond()
        .unsigned_abs();
    format!("{prefix}_{}_{nanos:x}", std::process::id())
}

fn sender_bus_segment(connection: &Connection) -> Result<String, HotkeyError> {
    let unique = connection.unique_name().ok_or_else(|| {
        HotkeyError::Platform("D-Bus session connection has no unique name".to_owned())
    })?;
    Ok(unique.as_str().trim_start_matches(':').replace('.', "_"))
}

fn predicted_portal_path(
    kind: &str,
    sender_segment: &str,
    token: &str,
) -> Result<OwnedObjectPath, HotkeyError> {
    ObjectPath::try_from(format!(
        "/org/freedesktop/portal/desktop/{kind}/{sender_segment}/{token}"
    ))
    .map(OwnedObjectPath::from)
    .map_err(|err| HotkeyError::Platform(format!("invalid portal {kind} path: {err}")))
}

fn variant_str(value: &str) -> Result<OwnedVariant, HotkeyError> {
    zbus::Variant::from(value)
        .try_to_owned()
        .map_err(|err| HotkeyError::Platform(format!("failed to build string variant: {err}")))
}

async fn await_portal_response(
    mut responses: zbus::SignalStream<'_>,
    action: &str,
) -> Result<HashMap<String, OwnedVariant>, HotkeyError> {
    let signal = responses.next().await.ok_or_else(|| {
        HotkeyError::Platform(format!(
            "XDG GlobalShortcuts {action} request stream closed before response"
        ))
    })?;
    let (code, results): (u32, HashMap<String, OwnedVariant>) =
        signal.body().deserialize().map_err(|err| {
            HotkeyError::Platform(format!(
                "failed to decode XDG GlobalShortcuts {action} response: {err}"
            ))
        })?;
    match code {
        0 => Ok(results),
        1 => Err(HotkeyError::PermissionDenied(format!(
            "user cancelled XDG GlobalShortcuts {action}"
        ))),
        other => Err(HotkeyError::Platform(format!(
            "XDG GlobalShortcuts {action} failed with response code {other}"
        ))),
    }
}

#[allow(
    clippy::too_many_lines,
    reason = "XDG GlobalShortcuts session creation, shortcut binding, and signal pump run as one transactional sequence"
)]
async fn register_wayland_portal(
    hotkey: &Hotkey,
    sender: async_channel::Sender<HotkeyEvent>,
) -> Result<GlobalHotkeyInner, HotkeyError> {
    let trigger = keymap::portal_trigger(hotkey)?;
    let description = hotkey
        .description()
        .unwrap_or("Global keyboard shortcut")
        .to_owned();

    let connection = Connection::session().await.map_err(|err| {
        HotkeyError::Platform(format!("failed to connect to session D-Bus: {err}"))
    })?;

    // Probe `org.freedesktop.portal.GlobalShortcuts.version` so Wayland
    // compositors without the portal fail fast with `HotkeyError::Unsupported`.
    let version_probe = connection
        .call_method(
            Some(PORTAL_BUS),
            PORTAL_PATH,
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &(GLOBAL_SHORTCUTS_IFACE, "version"),
        )
        .await;
    if version_probe.is_err() {
        return Err(HotkeyError::Unsupported);
    }

    let sender_seg = sender_bus_segment(&connection)?;

    // 1. CreateSession
    let create_req_token = unique_token("wk_hk_create");
    let session_token = unique_token("wk_hk_sess");
    let create_req_path = predicted_portal_path("request", &sender_seg, &create_req_token)?;
    let create_req_proxy = zbus::Proxy::new(
        &connection,
        PORTAL_BUS,
        create_req_path.as_str(),
        REQUEST_IFACE,
    )
    .await
    .map_err(|err| HotkeyError::Platform(format!("failed to build Request proxy: {err}")))?;
    let create_responses = create_req_proxy
        .receive_signal("Response")
        .await
        .map_err(|err| HotkeyError::Platform(format!("failed to subscribe to Response: {err}")))?;

    let mut create_opts = HashMap::new();
    create_opts.insert("handle_token".to_owned(), variant_str(&create_req_token)?);
    create_opts.insert(
        "session_handle_token".to_owned(),
        variant_str(&session_token)?,
    );

    connection
        .call_method(
            Some(PORTAL_BUS),
            PORTAL_PATH,
            Some(GLOBAL_SHORTCUTS_IFACE),
            "CreateSession",
            &(create_opts,),
        )
        .await
        .map_err(|err| HotkeyError::Platform(format!("CreateSession call failed: {err}")))?;

    let create_results = await_portal_response(create_responses, "CreateSession").await?;
    let session_path = if let Some(handle) = create_results.get("session_handle") {
        if let Ok(path_str) = <&str>::try_from(handle) {
            ObjectPath::try_from(path_str)
                .map(OwnedObjectPath::from)
                .map_err(|err| HotkeyError::Platform(format!("invalid session_handle: {err}")))?
        } else if let Ok(path) = handle.downcast_ref::<ObjectPath>() {
            path.to_owned().into()
        } else {
            predicted_portal_path("session", &sender_seg, &session_token)?
        }
    } else {
        predicted_portal_path("session", &sender_seg, &session_token)?
    };

    // 2. Subscribe to `Activated` before calling `BindShortcuts` so an immediate
    // press is never missed.
    let shortcuts_proxy =
        zbus::Proxy::new(&connection, PORTAL_BUS, PORTAL_PATH, GLOBAL_SHORTCUTS_IFACE)
            .await
            .map_err(|err| {
                HotkeyError::Platform(format!("failed to create GlobalShortcuts proxy: {err}"))
            })?;
    let mut activated_stream = shortcuts_proxy
        .receive_signal("Activated")
        .await
        .map_err(|err| HotkeyError::Platform(format!("failed to subscribe to Activated: {err}")))?;

    // 3. BindShortcuts
    let bind_req_token = unique_token("wk_hk_bind");
    let bind_req_path = predicted_portal_path("request", &sender_seg, &bind_req_token)?;
    let bind_req_proxy = zbus::Proxy::new(
        &connection,
        PORTAL_BUS,
        bind_req_path.as_str(),
        REQUEST_IFACE,
    )
    .await
    .map_err(|err| HotkeyError::Platform(format!("failed to build Bind Request proxy: {err}")))?;
    let bind_responses = bind_req_proxy
        .receive_signal("Response")
        .await
        .map_err(|err| {
            HotkeyError::Platform(format!("failed to subscribe to Bind Response: {err}"))
        })?;

    let mut shortcut_meta = HashMap::new();
    shortcut_meta.insert("description".to_owned(), variant_str(&description)?);
    shortcut_meta.insert("preferred_trigger".to_owned(), variant_str(&trigger)?);
    let shortcuts_arg = vec![(SHORTCUT_ID.to_owned(), shortcut_meta)];

    let mut bind_opts = HashMap::new();
    bind_opts.insert("handle_token".to_owned(), variant_str(&bind_req_token)?);

    connection
        .call_method(
            Some(PORTAL_BUS),
            PORTAL_PATH,
            Some(GLOBAL_SHORTCUTS_IFACE),
            "BindShortcuts",
            &(session_path.as_ref(), shortcuts_arg, "", bind_opts),
        )
        .await
        .map_err(|err| HotkeyError::Platform(format!("BindShortcuts call failed: {err}")))?;

    if let Err(err) = await_portal_response(bind_responses, "BindShortcuts").await {
        let _ = connection
            .call_method(
                Some(PORTAL_BUS),
                session_path.as_str(),
                Some(SESSION_IFACE),
                "Close",
                &(),
            )
            .await;
        return Err(err);
    }

    let (stop_tx, stop_rx) = async_channel::bounded::<()>(1);
    let join = thread::Builder::new()
        .name("waterkit-hotkey-portal".to_owned())
        .spawn(move || {
            futures::executor::block_on(async move {
                loop {
                    futures::select! {
                        _ = stop_rx.recv().fuse() => break,
                        maybe_sig = activated_stream.next().fuse() => {
                            let Some(sig) = maybe_sig else {
                                break;
                            };
                            let Ok((sig_session, shortcut_id, _ts, _opts)) = sig
                                .body()
                                .deserialize::<(OwnedObjectPath, String, u64, HashMap<String, OwnedVariant>)>()
                            else {
                                continue;
                            };
                            if sig_session == session_path
                                && shortcut_id == SHORTCUT_ID
                                && sender.send(HotkeyEvent::now()).await.is_err()
                            {
                                break;
                            }
                        }
                    }
                }
                let _ = connection
                    .call_method(
                        Some(PORTAL_BUS),
                        session_path.as_str(),
                        Some(SESSION_IFACE),
                        "Close",
                        &(),
                    )
                    .await;
            });
        })
        .map_err(|err| {
            HotkeyError::Platform(format!("failed to spawn portal listener thread: {err}"))
        })?;

    Ok(GlobalHotkeyInner::Wayland {
        stop_tx: Some(stop_tx),
        join: Some(join),
    })
}

// ---- X11 root-window `GrabKey` ----

fn x11_mod_mask(mods: Modifiers) -> ModMask {
    let mut bits = ModMask::default();
    if mods.contains(Modifiers::SHIFT) {
        bits |= ModMask::SHIFT;
    }
    if mods.contains(Modifiers::CONTROL) {
        bits |= ModMask::CONTROL;
    }
    if mods.contains(Modifiers::ALT) {
        bits |= ModMask::M1;
    }
    if mods.contains(Modifiers::SUPER) {
        bits |= ModMask::M4;
    }
    bits
}

fn keysym_to_keycode(conn: &RustConnection, keysym: u32) -> Result<Option<Keycode>, HotkeyError> {
    let setup = conn.setup();
    let min = setup.min_keycode;
    let max = setup.max_keycode;
    let count = max.wrapping_sub(min).wrapping_add(1);
    let reply = conn
        .get_keyboard_mapping(min, count)
        .map_err(|err| HotkeyError::Platform(format!("X11 GetKeyboardMapping send failed: {err}")))?
        .reply()
        .map_err(|err| {
            HotkeyError::Platform(format!("X11 GetKeyboardMapping reply failed: {err}"))
        })?;
    let per = usize::from(reply.keysyms_per_keycode).max(1);
    for (idx, chunk) in reply.keysyms.chunks(per).enumerate() {
        if chunk.contains(&keysym) {
            #[expect(
                clippy::cast_possible_truncation,
                reason = "X11 keycodes are u8 indices bounded by max_keycode - min_keycode <= 255"
            )]
            return Ok(Some(min.wrapping_add(idx as u8)));
        }
    }
    Ok(None)
}

fn register_x11(
    hotkey: &Hotkey,
    sender: async_channel::Sender<HotkeyEvent>,
) -> Result<GlobalHotkeyInner, HotkeyError> {
    let keysym = keymap::x11_keysym(hotkey.key())?;
    let base_mask = x11_mod_mask(hotkey.modifiers());
    let label = format!("{hotkey:?}");

    let (conn, screen_num) = RustConnection::connect(None)
        .map_err(|err| HotkeyError::Platform(format!("X11 connect failed: {err}")))?;
    let root = conn
        .setup()
        .roots
        .get(screen_num)
        .ok_or_else(|| HotkeyError::Platform(format!("X11 screen {screen_num} missing")))?
        .root;

    let Some(keycode) = keysym_to_keycode(&conn, keysym)? else {
        return Err(HotkeyError::UnmappableKey(format!(
            "keysym {keysym:#x} is not present in the active X11 keymap"
        )));
    };

    // Grab across CapsLock (`LOCK`) and NumLock (`M2`) combinations so toggling
    // lock state never suppresses the global hotkey.
    let masks = [
        base_mask,
        base_mask | ModMask::LOCK,
        base_mask | ModMask::M2,
        base_mask | ModMask::LOCK | ModMask::M2,
    ];
    let mut grabbed: Vec<ModMask> = Vec::with_capacity(masks.len());
    for mask in masks {
        let check = conn
            .grab_key(false, root, mask, keycode, GrabMode::ASYNC, GrabMode::ASYNC)
            .map_err(|err| HotkeyError::Platform(format!("X11 GrabKey send failed: {err}")))?
            .check();
        if let Err(err) = check {
            for prev in grabbed {
                let _ = conn.ungrab_key(keycode, root, prev);
            }
            let _ = conn.flush();
            return match err {
                ReplyError::X11Error(xerr) if xerr.error_kind == ErrorKind::Access => {
                    Err(HotkeyError::AlreadyRegistered(label))
                }
                other => Err(HotkeyError::Platform(format!(
                    "X11 GrabKey failed: {other}"
                ))),
            };
        }
        grabbed.push(mask);
    }
    conn.flush()
        .map_err(|err| HotkeyError::Platform(format!("X11 flush failed: {err}")))?;

    let (wake_tx, wake_rx) = UnixStream::pair().map_err(|err| {
        for mask in &masks {
            let _ = conn.ungrab_key(keycode, root, *mask);
        }
        let _ = conn.flush();
        HotkeyError::Platform(format!("failed to create X11 wakeup socket pair: {err}"))
    })?;

    let join = thread::Builder::new()
        .name("waterkit-hotkey-x11".to_owned())
        .spawn(move || {
            'pump: loop {
                loop {
                    match conn.poll_for_event() {
                        Ok(Some(Event::KeyPress(ev))) if ev.detail == keycode => {
                            if sender.send_blocking(HotkeyEvent::now()).is_err() {
                                break 'pump;
                            }
                        }
                        Ok(Some(_)) => {}
                        Ok(None) => break,
                        Err(ConnectionError::IoError(_) | _) => break 'pump,
                    }
                }

                let mut fds = [
                    PollFd::new(conn.stream(), PollFlags::IN),
                    PollFd::new(&wake_rx, PollFlags::IN | PollFlags::HUP),
                ];
                match poll(&mut fds, None) {
                    Ok(_) => {
                        if !fds[1].revents().is_empty() {
                            break;
                        }
                    }
                    Err(Errno::INTR) => {}
                    Err(_) => break,
                }
            }

            for mask in masks {
                let _ = conn.ungrab_key(keycode, root, mask);
            }
            let _ = conn.flush();
        })
        .map_err(|err| {
            HotkeyError::Platform(format!("failed to spawn X11 hotkey thread: {err}"))
        })?;

    Ok(GlobalHotkeyInner::X11 {
        wake_tx: Some(wake_tx),
        join: Some(join),
    })
}

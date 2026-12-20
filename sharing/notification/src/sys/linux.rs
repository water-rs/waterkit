//! Linux notification implementation over the freedesktop D-Bus protocol.

use std::{collections::HashMap, sync::Arc};

use futures::{
    StreamExt as _,
    future::{AbortHandle, abortable},
    lock::Mutex,
};
use url::Url;
use zbus::{Connection, Message, Proxy, Variant, proxy::SignalStream};

use crate::{Action, Icon, InterruptionLevel, Notification, NotificationError, Sound, Timeout};

const SERVICE: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";

/// Handle to a shown notification: the server-allocated ID and the listener a
/// replacement retires. Shared by a handle and every `update()` it spawns.
#[derive(Clone, Debug, Default)]
pub struct NotificationHandleInner(Arc<Mutex<Delivery>>);

#[derive(Debug, Default)]
struct Delivery {
    id: u32,
    listener: Option<AbortHandle>,
}

fn platform(error: impl std::fmt::Display) -> NotificationError {
    NotificationError::Platform(error.to_string())
}

// freedesktop Notifications.Notify uses -1 for server policy and 0 for no expiry.
fn expiry(timeout: Timeout) -> Result<i32, NotificationError> {
    match timeout {
        Timeout::Default => Ok(-1),
        Timeout::Never => Ok(0),
        Timeout::Milliseconds(ms) => i32::try_from(ms).map_err(|_| {
            NotificationError::Unsupported(
                "the notification timeout exceeds the D-Bus signed millisecond range".into(),
            )
        }),
    }
}

fn hints(notification: &Notification) -> HashMap<&'static str, Variant<'_>> {
    // The freedesktop urgency hint is a byte: low, normal or critical.
    let urgency = match notification.interruption_level {
        InterruptionLevel::Passive => 0_u8,
        InterruptionLevel::Active => 1,
        InterruptionLevel::TimeSensitive | InterruptionLevel::Critical => 2,
    };
    let mut values = HashMap::from([("urgency", Variant::from(urgency))]);
    match &notification.sound {
        Some(Sound::Theme(name)) => {
            values.insert("sound-name", Variant::from(name.as_str()));
        }
        Some(Sound::File(path)) => {
            values.insert("sound-file", Variant::from(path.display().to_string()));
        }
        Some(Sound::Suppress) => {
            values.insert("suppress-sound", Variant::from(true));
        }
        Some(Sound::Default) | None => {}
    }
    values
}

/// Show a notification through the session notification service.
///
/// A `Notification` produced by `NotificationHandle::update()` carries the
/// shown notification's handle, so the server ID replaces the live entry; the
/// lock serializes replacements of one notification while the server can still
/// reassign IDs, and the previous action listener is retired after the new ID
/// is known.
pub async fn show_notification(
    notification: &Notification,
) -> Result<NotificationHandleInner, NotificationError> {
    if !notification.text_input_actions.is_empty() {
        return Err(NotificationError::Unsupported(
            "freedesktop notifications do not support text input actions".into(),
        ));
    }
    let timeout = expiry(notification.timeout)?;
    let app = match &notification.app_name {
        Some(name) => name.clone(),
        None => std::env::current_exe()
            .map_err(platform)?
            .file_name()
            .ok_or_else(|| platform("the executable has no file name"))?
            .to_string_lossy()
            .into_owned(),
    };
    let icon = match &notification.icon {
        Some(Icon::Theme(name)) => name.clone(),
        Some(Icon::File(path)) => Url::from_file_path(std::path::absolute(path).map_err(platform)?)
            .map_err(|()| platform("invalid notification icon path"))?
            .to_string(),
        None => String::new(),
    };
    // Each action's D-Bus key is its URL, so a signal maps straight back to the
    // locally supplied URL without consulting anything global.
    let actions: Vec<_> = notification
        .actions
        .iter()
        .flat_map(|action| [action.url(), action.label()])
        .collect();
    let handle = notification.replacement.clone().unwrap_or_default();
    let connection = Connection::session().await.map_err(platform)?;
    let proxy = Proxy::new(&connection, SERVICE, PATH, SERVICE)
        .await
        .map_err(platform)?;
    let mut delivery = handle.0.lock().await;
    let signals = if actions.is_empty() {
        None
    } else {
        Some(proxy.receive_all_signals().await.map_err(platform)?)
    };
    let id: u32 = proxy
        .call(
            "Notify",
            &(
                app,
                delivery.id,
                icon,
                &notification.title,
                &notification.body,
                actions,
                hints(notification),
                timeout,
            ),
        )
        .await
        .map_err(platform)?;
    if let Some(old) = delivery.listener.take() {
        old.abort();
    }
    delivery.id = id;
    if let Some(signals) = signals {
        let (listener, cancel) = abortable(listen(signals, id, notification.actions.clone()));
        delivery.listener = Some(cancel);
        // A caller can discard the handle and still use the visible actions.
        smol::spawn(async move {
            if let Ok(Err(error)) = listener.await {
                tracing::error!(%error, "notification action failed");
            }
        })
        .detach();
    }
    drop(delivery);
    Ok(handle)
}

async fn listen(
    mut signals: SignalStream<'static>,
    id: u32,
    actions: Vec<Action>,
) -> Result<(), NotificationError> {
    while let Some(message) = signals.next().await {
        match event(&message, id, &actions).map_err(platform)? {
            Event::Ignore => {}
            Event::Closed => return Ok(()),
            Event::Open(url) => {
                return smol::unblock(move || open::that(url))
                    .await
                    .map_err(platform);
            }
        }
    }
    Err(NotificationError::ServiceUnavailable)
}

#[derive(Debug, PartialEq, Eq)]
enum Event {
    Ignore,
    Closed,
    Open(String),
}

fn event(message: &Message, id: u32, actions: &[Action]) -> zbus::Result<Event> {
    match message
        .header()
        .member()
        .map(zbus::names::MemberName::as_str)
    {
        Some("ActionInvoked") => {
            let (target, key): (u32, String) = message.body().deserialize()?;
            if target == id
                && let Some(action) = actions.iter().find(|action| action.url() == key)
            {
                return Ok(Event::Open(action.url().to_owned()));
            }
        }
        Some("NotificationClosed") => {
            let (target, _): (u32, u32) = message.body().deserialize()?;
            if target == id {
                return Ok(Event::Closed);
            }
        }
        _ => {}
    }
    Ok(Event::Ignore)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::NotificationHandle;

    #[test]
    fn an_invoked_action_opens_only_its_own_url() {
        let actions = [
            Action::new("Open", "waterkit://open"),
            Action::new("Dismiss", "waterkit://dismiss"),
        ];
        let message = Message::signal(PATH, SERVICE, "ActionInvoked")
            .build(&(42_u32, "waterkit://open"))
            .unwrap();
        assert_eq!(
            event(&message, 42, &actions).unwrap(),
            Event::Open("waterkit://open".into())
        );
        let wrong_id = Message::signal(PATH, SERVICE, "ActionInvoked")
            .build(&(7_u32, "waterkit://open"))
            .unwrap();
        assert_eq!(event(&wrong_id, 42, &actions).unwrap(), Event::Ignore);
        let wrong_key = Message::signal(PATH, SERVICE, "ActionInvoked")
            .build(&(42_u32, "waterkit://unknown"))
            .unwrap();
        assert_eq!(event(&wrong_key, 42, &actions).unwrap(), Event::Ignore);
    }

    #[test]
    fn a_close_signal_for_another_notification_is_ignored() {
        let actions = [Action::new("Open", "waterkit://open")];
        let closed = Message::signal(PATH, SERVICE, "NotificationClosed")
            .build(&(42_u32, 2_u32))
            .unwrap();
        assert_eq!(event(&closed, 42, &actions).unwrap(), Event::Closed);
        let other = Message::signal(PATH, SERVICE, "NotificationClosed")
            .build(&(7_u32, 2_u32))
            .unwrap();
        assert_eq!(event(&other, 42, &actions).unwrap(), Event::Ignore);
    }

    #[test]
    fn expiry_stays_inside_the_signed_millisecond_range() {
        assert_eq!(expiry(Timeout::Default).unwrap(), -1);
        assert_eq!(expiry(Timeout::Never).unwrap(), 0);
        assert_eq!(expiry(Timeout::Milliseconds(1200)).unwrap(), 1200);
        assert!(expiry(Timeout::Milliseconds(u32::MAX)).is_err());
    }

    #[test]
    fn an_update_shares_its_notification_delivery_cell() {
        let handle = NotificationHandle {
            inner: NotificationHandleInner::default(),
            id: String::from("test"),
        };
        let update = handle.update();
        assert!(Arc::ptr_eq(
            &update.replacement.as_ref().unwrap().0,
            &handle.inner.0
        ));
        let independent = NotificationHandleInner::default();
        assert!(!Arc::ptr_eq(&independent.0, &handle.inner.0));
    }

    #[test]
    fn hints_carry_urgency_and_sound_flags() {
        let notification = Notification {
            interruption_level: InterruptionLevel::Critical,
            sound: Some(Sound::Suppress),
            ..Notification::new()
        };
        let values = hints(&notification);
        assert_eq!(values["urgency"], Variant::from(2_u8));
        assert_eq!(values["suppress-sound"], Variant::from(true));
    }
}

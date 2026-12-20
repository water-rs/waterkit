//! macOS notification implementation.
//!
//! For bundled apps: Uses `UserNotifications` framework (supports actions).
//! For CLI/unbundled apps: Uses mac-notification-sys (no actions support).

use mac_notification_sys::Notification as DesktopNotification;

use crate::{Notification, NotificationError};

/// Handle to a shown notification.
pub use super::apple::NotificationHandleInner;

/// Check if running in a bundled macOS app.
///
/// A macOS app bundle has the structure: `Foo.app/Contents/MacOS/executable`.
/// This checks if the current executable is inside a `.app` directory with an `Info.plist`.
fn is_bundled_app() -> bool {
    let Some(exe_path) = std::env::current_exe().ok() else {
        return false;
    };

    // Navigate up: executable -> MacOS -> Contents -> Foo.app
    let Some(contents_dir) = exe_path.parent().and_then(|p| p.parent()) else {
        return false;
    };

    // Check if parent ends with .app and has Info.plist
    let Some(app_dir) = contents_dir.parent() else {
        return false;
    };

    app_dir.extension().is_some_and(|ext| ext == "app") && contents_dir.join("Info.plist").exists()
}

/// Show a notification on macOS.
pub async fn show_notification(
    notification: &Notification,
) -> Result<NotificationHandleInner, NotificationError> {
    // Native UserNotifications is reachable only inside an app bundle.
    if is_bundled_app() {
        return super::apple::show_notification(notification).await;
    }

    unbundled_notification(notification)?
        .send()
        .map_err(|error| NotificationError::Platform(error.to_string()))?;
    Ok(NotificationHandleInner)
}

/// The `NSUserNotificationCenter` request for a CLI/unbundled app, which cannot
/// carry actions or text input actions.
fn unbundled_notification(
    notification: &Notification,
) -> Result<DesktopNotification<'_>, NotificationError> {
    if !notification.actions.is_empty() || !notification.text_input_actions.is_empty() {
        return Err(NotificationError::Platform(
            "notification actions require a bundled macOS app; \
             run from an .app bundle or remove actions"
                .into(),
        ));
    }
    let mut request = DesktopNotification::default();
    request
        .title(&notification.title)
        .message(&notification.body)
        .maybe_subtitle(notification.subtitle.as_deref())
        .asynchronous(true);
    Ok(request)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Action, TextInputAction};

    #[test]
    fn unbundled_apps_can_post_text_but_cannot_offer_actions() {
        let note = Notification::new()
            .title("Download")
            .subtitle("Images")
            .body("Complete");
        assert!(unbundled_notification(&note).is_ok());
        for interactive in [
            note.clone().action(Action::new("Show", "waterkit://show")),
            note.text_input_action(TextInputAction::new("reply", "Reply")),
        ] {
            assert!(
                matches!(unbundled_notification(&interactive), Err(NotificationError::Platform(message)) if message.contains("bundled macOS app"))
            );
        }
    }
}

//! Apple platform (iOS/macOS) secure storage implementation.

use crate::SecretError;
use security_framework::base::Error;
use security_framework::passwords::{self, PasswordOptions};
use security_framework_sys::base::errSecItemNotFound;

/// `errSecMissingEntitlement` (`Security/SecBase.h`): the item's access group
/// is not among the app's `keychain-access-groups` entitlement.
const ERR_SEC_MISSING_ENTITLEMENT: i32 = -34018;

/// A generic-password query for `service` and `account`, scoped to `group`
/// when one is given.
///
/// On macOS a grouped item lives in the data-protection keychain: the
/// file-based login keychain has no access groups.
fn options(service: &str, account: &str, group: Option<&str>) -> PasswordOptions {
    let mut options = PasswordOptions::new_generic_password(service, account);
    if let Some(group) = group {
        options.set_access_group(group);
        #[cfg(target_os = "macos")]
        options.use_protected_keychain();
    }
    options
}

fn platform_error(error: Error) -> SecretError {
    if error.code() == ERR_SEC_MISSING_ENTITLEMENT {
        SecretError::PermissionDenied
    } else {
        SecretError::Platform(error.to_string())
    }
}

/// Saves a secret to the Keychain, in `group` when one is given.
///
/// # Errors
/// Returns `SecretError::PermissionDenied` when `group` is not entitled, or
/// `SecretError::Platform` if the keychain operation fails.
#[allow(clippy::unused_async)]
pub async fn set_in(
    service: &str,
    account: &str,
    password: &str,
    group: Option<&str>,
) -> Result<(), SecretError> {
    passwords::set_generic_password_options(password.as_bytes(), options(service, account, group))
        .map_err(platform_error)
}

/// Retrieves a secret from the Keychain, in `group` when one is given.
///
/// # Errors
/// Returns `SecretError::NotFound` if the secret doesn't exist,
/// `SecretError::PermissionDenied` when `group` is not entitled, or
/// `SecretError::Platform` if the keychain operation fails.
#[allow(clippy::unused_async)]
pub async fn get_in(
    service: &str,
    account: &str,
    group: Option<&str>,
) -> Result<String, SecretError> {
    match passwords::generic_password(options(service, account, group)) {
        Ok(password) => String::from_utf8(password)
            .map_err(|e| SecretError::Platform(format!("keychain item was not UTF-8: {e}"))),
        Err(e) if e.code() == errSecItemNotFound => Err(SecretError::NotFound),
        Err(e) => Err(platform_error(e)),
    }
}

/// Deletes a secret from the Keychain, in `group` when one is given.
///
/// # Errors
/// Returns `SecretError::PermissionDenied` when `group` is not entitled, or
/// `SecretError::Platform` if the keychain operation fails. Deleting a
/// non-existent secret is considered success.
#[allow(clippy::unused_async)]
pub async fn delete_in(
    service: &str,
    account: &str,
    group: Option<&str>,
) -> Result<(), SecretError> {
    match passwords::delete_generic_password_options(options(service, account, group)) {
        Ok(()) => Ok(()),
        Err(e) if e.code() == errSecItemNotFound => Ok(()), // Deleting non-existent is success
        Err(e) => Err(platform_error(e)),
    }
}

/// Save a secret to the Apple Keychain.
///
/// # Errors
/// Returns a `SecretError::Platform` if the keychain operation fails.
pub async fn set(service: &str, account: &str, password: &str) -> Result<(), SecretError> {
    set_in(service, account, password, None).await
}

/// Retrieve a secret from the Apple Keychain.
///
/// # Errors
/// Returns `SecretError::NotFound` if the secret doesn't exist,
/// or `SecretError::Platform` if the keychain operation fails.
pub async fn get(service: &str, account: &str) -> Result<String, SecretError> {
    get_in(service, account, None).await
}

/// Delete a secret from the Apple Keychain.
///
/// # Errors
/// Returns a `SecretError::Platform` if the keychain operation fails.
/// Deleting a non-existent secret is considered success.
pub async fn delete(service: &str, account: &str) -> Result<(), SecretError> {
    delete_in(service, account, None).await
}

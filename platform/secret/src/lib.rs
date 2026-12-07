//! Cross-platform secure storage.
//!
//! Provides a unified API for storing secrets securely across iOS, macOS,
//! Android, Windows, and Linux.

#![warn(missing_docs)]
#![warn(missing_debug_implementations)]

mod sys;

/// Android-specific JNI helpers that require an explicit `Env` and `Context`.
#[cfg(target_os = "android")]
pub mod android {
    pub use crate::sys::android::{delete_with_context, get_with_context, set_with_context};
}

/// Keychain access groups, which let an app and its extensions — such as a
/// Network Extension packet tunnel provider or a widget — share secrets
/// across processes.
#[cfg(any(target_os = "ios", target_os = "macos"))]
pub mod apple {
    use crate::{SecretError, validate_identifiers};

    /// A Keychain access group (`kSecAttrAccessGroup`).
    ///
    /// Every process that shares the group is signed with it in its
    /// `keychain-access-groups` entitlement, written with the team's App ID
    /// prefix (`TEAMID.com.example.shared`). On macOS the group's items live
    /// in the data-protection keychain.
    ///
    /// An operation on a group the calling process is not entitled to fails
    /// with [`SecretError::PermissionDenied`].
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct AccessGroup(String);

    impl AccessGroup {
        /// The group named `name`, including its App ID prefix.
        ///
        /// # Errors
        ///
        /// Returns [`SecretError::InvalidInput`] if `name` is empty.
        pub fn new(name: impl Into<String>) -> Result<Self, SecretError> {
            let name = name.into();
            if name.is_empty() {
                return Err(SecretError::InvalidInput(
                    "access group cannot be empty".into(),
                ));
            }
            Ok(Self(name))
        }

        /// The group's name.
        #[must_use]
        pub fn name(&self) -> &str {
            &self.0
        }

        /// Stores `password` in this group.
        ///
        /// # Errors
        ///
        /// Returns [`SecretError::InvalidInput`] for an empty service or
        /// account, [`SecretError::PermissionDenied`] when the process is not
        /// entitled to the group, or [`SecretError::Platform`] when the
        /// Keychain fails.
        pub async fn set(
            &self,
            service: &str,
            account: &str,
            password: &str,
        ) -> Result<(), SecretError> {
            validate_identifiers(service, account)?;
            crate::sys::apple::set_in(service, account, password, Some(&self.0)).await
        }

        /// Reads a secret from this group.
        ///
        /// # Errors
        ///
        /// Returns [`SecretError::NotFound`] when the group has no such
        /// secret, and otherwise fails as [`set`](Self::set) does.
        pub async fn get(&self, service: &str, account: &str) -> Result<String, SecretError> {
            validate_identifiers(service, account)?;
            crate::sys::apple::get_in(service, account, Some(&self.0)).await
        }

        /// Deletes a secret from this group. Deleting a missing secret
        /// succeeds.
        ///
        /// # Errors
        ///
        /// Fails as [`set`](Self::set) does.
        pub async fn delete(&self, service: &str, account: &str) -> Result<(), SecretError> {
            validate_identifiers(service, account)?;
            crate::sys::apple::delete_in(service, account, Some(&self.0)).await
        }
    }
}

/// Errors that can occur when accessing secrets.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum SecretError {
    /// The secret could not be found.
    #[error("secret not found")]
    NotFound,
    /// Permission was denied.
    #[error("permission denied")]
    PermissionDenied,
    /// Platform-level failure (keychain, credential manager, libsecret, …).
    #[error("platform error: {0}")]
    Platform(String),
    /// Invalid input (e.g. empty service/account).
    #[error("invalid input: {0}")]
    InvalidInput(String),
}

/// A manager for secure secret storage.
#[derive(Debug)]
pub struct SecretManager;

fn validate_identifiers(service: &str, account: &str) -> Result<(), SecretError> {
    if service.is_empty() {
        return Err(SecretError::InvalidInput("service cannot be empty".into()));
    }
    if account.is_empty() {
        return Err(SecretError::InvalidInput("account cannot be empty".into()));
    }
    Ok(())
}

impl SecretManager {
    /// Save a secret.
    ///
    /// # Errors
    /// Returns a `SecretError` if:
    /// - The service name is empty.
    /// - The account name is empty.
    /// - The underlying system storage fails.
    pub async fn set(service: &str, account: &str, password: &str) -> Result<(), SecretError> {
        validate_identifiers(service, account)?;
        sys::set(service, account, password).await
    }

    /// Retrieve a secret.
    ///
    /// # Errors
    /// Returns a `SecretError` if:
    /// - The service name is empty.
    /// - The account name is empty.
    /// - The secret is not found.
    /// - The underlying system storage fails.
    pub async fn get(service: &str, account: &str) -> Result<String, SecretError> {
        validate_identifiers(service, account)?;
        sys::get(service, account).await
    }

    /// Delete a secret.
    ///
    /// # Errors
    /// Returns a `SecretError` if:
    /// - The service name is empty.
    /// - The account name is empty.
    /// - The underlying system storage fails.
    pub async fn delete(service: &str, account: &str) -> Result<(), SecretError> {
        validate_identifiers(service, account)?;
        sys::delete(service, account).await
    }
}

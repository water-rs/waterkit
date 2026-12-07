# Waterkit Secret

Secure storage for sensitive data (passwords, tokens).

## Features

- **Unified API**: One `SecretManager` API across desktop and mobile.
- **Hardware-backed security on Android**: Encrypts with Android Keystore AES keys.
- **Native secure stores on desktop/Apple**: Uses platform keyring backends.

## Installation

```toml
[dependencies]
waterkit-secret = "0.1"
```

## Platform Support

| Platform | Backend |
| :--- | :--- |
| **macOS/iOS** | `Keychain` |
| **Android** | `AndroidKeyStore` (AES-GCM key) + encrypted payload in `SharedPreferences` |
| **Windows** | `Credential Locker` |
| **Linux** | `linux-keyutils` (kernel keyring) |

## Usage

```rust
use waterkit_secret::SecretManager;

async fn manage_secrets() {
    SecretManager::set("com.myapp.service", "api_token", "secret_value_123")
        .await
        .unwrap();

    let token = SecretManager::get("com.myapp.service", "api_token")
        .await
        .unwrap();

    SecretManager::delete("com.myapp.service", "api_token")
        .await
        .unwrap();

    let _ = token;
}
```

## Sharing secrets with app extensions (Apple)

An app and its extensions, such as a Network Extension packet tunnel provider
or a widget, run in separate processes. They share Keychain items through an
access group that every one of them is signed with in its
`keychain-access-groups` entitlement:

```rust
use waterkit_secret::apple::AccessGroup;

async fn share_token() -> Result<(), waterkit_secret::SecretError> {
    let group = AccessGroup::new("TEAMID.com.myapp.shared")?;
    group.set("com.myapp.vpn", "token", "secret_value_123").await?;
    let token = group.get("com.myapp.vpn", "token").await?;
    let _ = token;
    Ok(())
}
```

A group the process is not entitled to fails with
`SecretError::PermissionDenied`. On macOS the group's items live in the
data-protection keychain, the only macOS keychain with access groups.

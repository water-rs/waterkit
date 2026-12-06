# Waterkit System

System information and status monitoring.

## Features

- **Connectivity**: Active connection type (Wi-Fi, cellular, Ethernet, ...),
  followed as it changes.
- **Thermal**: Thermal state (nominal, fair, serious, critical), where the
  device reports one.
- **Load**: CPU usage, where the platform exposes it, and memory usage.

Every query returns `SystemError` when the platform bridge fails; a value the
device does not offer is `None`.

## Installation

```toml
[dependencies]
waterkit-system = "0.1"
```

## Platform Support

| Platform | Backend |
| :--- | :--- |
| **macOS/iOS** | `ProcessInfo`, `NWPathMonitor`, Mach host statistics |
| **Android** | `ConnectivityManager`, `PowerManager`, `ActivityManager` |
| **Linux** | NetworkManager over D-Bus, or the kernel's interface and route tables where NetworkManager does not run; `sysinfo` |
| **Windows** | Network List Manager, IP Helper adapter table; `sysinfo` |

On Android, `connectivity()` and `connectivity_changes()` need
`android.permission.ACCESS_NETWORK_STATE` in the application manifest, and CPU usage is `None`: applications cannot read
system-wide CPU statistics since Android 8.

## Usage

```rust
use futures::StreamExt;
use waterkit_system::{SystemError, connectivity, connectivity_changes, thermal_state};

// In a waterui app: a Subscribed view that follows every change.
async fn follow_in_ui() -> Result<(), SystemError> {
    let connectivity = connectivity().await?;
    let network = connectivity.current().snapshot();
    println!("Network: {:?}", network.connection_type()); // e.g., Wifi
    Ok(())
}

// Anywhere, including background services: a Send stream, current state first.
async fn follow_in_background() -> Result<(), SystemError> {
    let mut changes = Box::pin(connectivity_changes());
    while let Some(change) = changes.next().await {
        println!("Network: {:?}", change?.connection_type());
    }
    match thermal_state()? {
        Some(thermal) => println!("Thermal: {thermal:?}"), // e.g., Nominal
        None => println!("Thermal state not reported by this device"),
    }
    Ok(())
}
```

| Platform | Change notifications |
| :--- | :--- |
| **macOS/iOS** | `NWPathMonitor` update handler |
| **Android** | `ConnectivityManager.registerDefaultNetworkCallback` |
| **Linux** | NetworkManager `PropertiesChanged`, or rtnetlink link, address and route groups |
| **Windows** | IP Helper interface, route and connectivity-hint notifications |

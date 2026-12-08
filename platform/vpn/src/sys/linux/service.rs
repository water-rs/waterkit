//! The systemd service: it listens on a control socket in its runtime
//! directory, authorizes each client through polkit, and runs one tunnel at
//! a time on the shared host.

use std::path::PathBuf;

use tokio::net::UnixListener;

use super::platform::LinuxPlatform;
use crate::host::Shape;
use crate::service::{Authorize, Host};

/// The service name the crate declares in
/// `[[package.metadata.waterui.service]]`; the runtime directory and the
/// polkit action are named `<bundle id>.vpn` after it.
pub const SERVICE_NAME: &str = "vpn";

/// The control socket's name inside the runtime directory.
pub const SOCKET_NAME: &str = "control.sock";

/// The app's bundle identifier, which `water` exposes to every crate it
/// builds.
pub fn bundle_id() -> Result<&'static str, String> {
    option_env!("WATERUI_BUNDLE_ID").ok_or_else(|| {
        "waterkit-vpn was built outside `water`, which supplies WATERUI_BUNDLE_ID".to_owned()
    })
}

/// Runs the service for a [`Tunnel`](crate::Tunnel); the exit status
/// `export!`'s entry returns.
#[must_use]
pub fn tunnel_main<T: crate::Tunnel>() -> i32 {
    main::<crate::host::AsTunnel<T>>()
}

/// Runs the service for a [`Datagram`](crate::Datagram); the exit status
/// `export!`'s entry returns.
#[must_use]
pub fn datagram_main<D: crate::Datagram>() -> i32 {
    main::<crate::host::AsDatagram<D>>()
}

fn main<S: Shape>() -> i32 {
    // The service is its process's entry point, so it owns the subscriber;
    // systemd sends stderr to the journal, which stamps each line itself.
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .without_time()
        .with_ansi(false)
        .with_writer(std::io::stderr)
        .init();
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            tracing::error!(%error, "the VPN service could not start its runtime");
            return 1;
        }
    };
    match runtime.block_on(serve::<S>()) {
        Ok(()) => 0,
        Err(error) => {
            tracing::error!(%error, "the VPN service stopped");
            1
        }
    }
}

async fn serve<S: Shape>() -> Result<(), String> {
    let action = format!("{}.{SERVICE_NAME}", bundle_id()?);
    let directory = std::env::var_os("RUNTIME_DIRECTORY")
        .map(PathBuf::from)
        .ok_or(
            "RUNTIME_DIRECTORY is unset: the service runs under the unit its package installs",
        )?;
    let socket = directory.join(SOCKET_NAME);
    let _ = std::fs::remove_file(&socket);
    let listener = UnixListener::bind(&socket).map_err(|error| error.to_string())?;
    // Every local user may connect; polkit decides what each may do.
    std::fs::set_permissions(&socket, std::os::unix::fs::PermissionsExt::from_mode(0o666))
        .map_err(|error| error.to_string())?;
    let polkit = Polkit {
        bus: zbus::Connection::system()
            .await
            .map_err(|error| error.to_string())?,
        action,
    };
    let host = Host::start::<S, LinuxPlatform>();
    loop {
        let (stream, _) = listener.accept().await.map_err(|error| error.to_string())?;
        let credentials = match stream.peer_cred() {
            Ok(credentials) => credentials,
            Err(error) => {
                tracing::warn!(%error, "a control client has no credentials");
                continue;
            }
        };
        let host = host.clone();
        let polkit = polkit.clone();
        tokio::spawn(async move {
            let (read, write) = stream.into_split();
            host.serve(read, write, credentials, polkit).await;
        });
    }
}

/// Asks polkit whether the client's process may run the action.
#[derive(Clone)]
struct Polkit {
    bus: zbus::Connection,
    action: String,
}

impl Authorize for Polkit {
    type Peer = tokio::net::unix::UCred;

    async fn authorize(&self, credentials: &Self::Peer) -> Result<(), String> {
        let pid = credentials
            .pid()
            .ok_or("the control client's process id is unknown")?;
        match super::polkit::authorized(&self.bus, &self.action, pid, credentials.uid()).await {
            Ok(true) => Ok(()),
            Ok(false) => Err(format!("polkit denied `{}`", self.action)),
            Err(error) => Err(format!("polkit failed: {error}")),
        }
    }
}

//! The systemd service: it listens on a control socket in its runtime
//! directory, authorizes each client through polkit, and runs one tunnel at
//! a time on the shared host.

use std::path::PathBuf;
use std::sync::Arc;

use futures::{Stream, StreamExt};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot, watch};

use super::platform::LinuxPlatform;
use crate::control::{Answer, Envelope, Event, Request};
use crate::host::{Counters, HostEvent, Report};
use crate::profile::ProfileOptions;
use crate::{Disconnect, TunnelError, VpnStatus};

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

/// A protocol shape the service runs: [`Tunnel`](crate::Tunnel) or
/// [`Datagram`](crate::Datagram).
pub trait Shape: Send + 'static {
    /// The protocol's config.
    type Config: serde::de::DeserializeOwned + Send + Sync + 'static;

    /// Runs one tunnel until it stops.
    fn run(
        config: &Self::Config,
        platform: &mut LinuxPlatform,
        events: &mut (impl Stream<Item = HostEvent> + Unpin + Send),
        report: &Report,
    ) -> impl std::future::Future<Output = Disconnect> + Send;
}

/// What the supervisor is asked to do.
enum Command {
    Connect {
        config: serde_json::Value,
        secret: Option<Vec<u8>>,
        options: ProfileOptions,
        outcome: oneshot::Sender<Answer>,
    },
    /// Stop, answering once the tunnel is torn down.
    Disconnect(oneshot::Sender<()>),
}

/// Runs the service for a [`Tunnel`](crate::Tunnel); the exit status
/// `export!`'s entry returns.
#[must_use]
pub fn tunnel_main<T: crate::Tunnel>() -> i32 {
    main::<super::AsTunnel<T>>()
}

/// Runs the service for a [`Datagram`](crate::Datagram); the exit status
/// `export!`'s entry returns.
#[must_use]
pub fn datagram_main<D: crate::Datagram>() -> i32 {
    main::<super::AsDatagram<D>>()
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
    let bus = zbus::Connection::system()
        .await
        .map_err(|error| error.to_string())?;
    let (status, _) = watch::channel(VpnStatus::Disconnected(None));
    let counters = Arc::new(Counters::default());
    let (commands, commands_rx) = mpsc::unbounded_channel();
    tokio::spawn(supervise::<S>(
        commands_rx,
        status.clone(),
        Arc::clone(&counters),
    ));
    loop {
        let (stream, _) = listener.accept().await.map_err(|error| error.to_string())?;
        tokio::spawn(client(
            stream,
            bus.clone(),
            action.clone(),
            commands.clone(),
            status.subscribe(),
            Arc::clone(&counters),
        ));
    }
}

/// Runs one tunnel at a time: a connect replaces the running tunnel.
async fn supervise<S: Shape>(
    mut commands: mpsc::UnboundedReceiver<Command>,
    status: watch::Sender<VpnStatus>,
    counters: Arc<Counters>,
) {
    let mut running: Option<(
        mpsc::UnboundedSender<HostEvent>,
        tokio::task::JoinHandle<()>,
    )> = None;
    while let Some(command) = commands.recv().await {
        if let Some((stop, task)) = running.take() {
            let _ = stop.send(HostEvent::Stop(Disconnect::User));
            let _ = task.await;
        }
        let (config, secret, options, outcome) = match command {
            Command::Disconnect(stopped) => {
                let _ = stopped.send(());
                continue;
            }
            Command::Connect {
                config,
                secret,
                options,
                outcome,
            } => (config, secret, options, outcome),
        };
        let config: S::Config = match serde_json::from_value(config) {
            Ok(config) => config,
            Err(error) => {
                let reason = Disconnect::Failed(TunnelError::Config(error.to_string()));
                status.send_replace(VpnStatus::Disconnected(Some(reason.clone())));
                let _ = outcome.send(Answer::Stopped(reason));
                continue;
            }
        };
        // A fresh `Connecting` hides the previous connection's end from the
        // outcome below.
        status.send_replace(VpnStatus::Connecting);
        let mut settled = status.subscribe();
        tokio::spawn(async move {
            let answer = match settled
                .wait_for(|status| {
                    matches!(
                        status,
                        VpnStatus::Connected { .. } | VpnStatus::Disconnected(_)
                    )
                })
                .await
                .map(|status| status.clone())
            {
                Ok(VpnStatus::Disconnected(Some(reason))) => Answer::Stopped(reason),
                Ok(VpnStatus::Disconnected(None)) | Err(_) => Answer::Stopped(Disconnect::System),
                Ok(_) => Answer::Done,
            };
            let _ = outcome.send(answer);
        });
        let (events, events_rx) = mpsc::unbounded_channel();
        let report = Report {
            status: status.clone(),
            counters: Arc::clone(&counters),
        };
        let task = tokio::spawn(run_one::<S>(config, secret, options, events_rx, report));
        running = Some((events, task));
    }
}

async fn run_one<S: Shape>(
    config: S::Config,
    secret: Option<Vec<u8>>,
    options: ProfileOptions,
    stop: mpsc::UnboundedReceiver<HostEvent>,
    report: Report,
) {
    let mut changes = Box::pin(waterkit_system::connectivity_changes());
    let path = match changes.next().await {
        Some(Ok(path)) => path,
        Some(Err(error)) => {
            return finish(
                &report,
                Disconnect::Failed(TunnelError::Platform(error.to_string())),
            );
        }
        None => return finish(&report, Disconnect::System),
    };
    let (path_tx, path) = watch::channel(path);
    let unit = match bundle_id() {
        Ok(bundle_id) => format!("{bundle_id}.{SERVICE_NAME}"),
        Err(error) => return finish(&report, Disconnect::Failed(TunnelError::Platform(error))),
    };
    let mut platform = match LinuxPlatform::new(path, secret, options, unit).await {
        Ok(platform) => platform,
        Err(error) => return finish(&report, Disconnect::Failed(error)),
    };
    let stop = futures::stream::poll_fn({
        let mut stop = stop;
        move |cx| stop.poll_recv(cx)
    });
    let paths = changes.filter_map(move |change| {
        std::future::ready(match change {
            Ok(path) => {
                path_tx.send_replace(path);
                Some(HostEvent::PathChanged)
            }
            Err(error) => {
                tracing::warn!(%error, "reading the network path failed");
                None
            }
        })
    });
    let mut events = Box::pin(futures::stream::select(stop, paths));
    let reason = S::run(&config, &mut platform, &mut events, &report).await;
    platform.teardown().await;
    finish(&report, reason);
}

fn finish(report: &Report, reason: Disconnect) {
    report
        .status
        .send_replace(VpnStatus::Disconnected(Some(reason)));
}

/// Serves one control client: forwards every status change, and carries
/// out each request, concurrently, once polkit allows it.
async fn client(
    stream: UnixStream,
    bus: zbus::Connection,
    action: String,
    commands: mpsc::UnboundedSender<Command>,
    mut status: watch::Receiver<VpnStatus>,
    counters: Arc<Counters>,
) {
    let credentials = match stream.peer_cred() {
        Ok(credentials) => credentials,
        Err(error) => {
            tracing::warn!(%error, "a control client has no credentials");
            return;
        }
    };
    let (read, mut write) = stream.into_split();
    let mut lines = BufReader::new(read).lines();
    let (answers, mut answers_rx) = mpsc::unbounded_channel::<Event>();
    let current = status.borrow_and_update().clone();
    if send(&mut write, &Event::Status(current)).await.is_err() {
        return;
    }
    loop {
        let event = tokio::select! {
            changed = status.changed() => {
                if changed.is_err() {
                    return;
                }
                Event::Status(status.borrow_and_update().clone())
            }
            Some(answer) = answers_rx.recv() => answer,
            line = lines.next_line() => {
                let Ok(Some(line)) = line else { return };
                let Envelope { id, request } = match serde_json::from_str::<Envelope>(&line) {
                    Ok(envelope) => envelope,
                    Err(error) => {
                        tracing::warn!(%error, "a control client sent a malformed request");
                        return;
                    }
                };
                tokio::spawn(answer(
                    id,
                    request,
                    credentials,
                    bus.clone(),
                    action.clone(),
                    commands.clone(),
                    Arc::clone(&counters),
                    answers.clone(),
                ));
                continue;
            }
        };
        if send(&mut write, &event).await.is_err() {
            return;
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "one request's whole context, moved into its task"
)]
async fn answer(
    id: u64,
    request: Request,
    credentials: tokio::net::unix::UCred,
    bus: zbus::Connection,
    action: String,
    commands: mpsc::UnboundedSender<Command>,
    counters: Arc<Counters>,
    answers: mpsc::UnboundedSender<Event>,
) {
    let answer = if request == Request::Traffic {
        Answer::Traffic(counters.traffic())
    } else {
        match authorize(&bus, &action, credentials).await {
            Err(refusal) => Answer::Refused(refusal),
            Ok(()) => match request {
                Request::Connect {
                    config,
                    secret,
                    options,
                } => {
                    let (outcome, settled) = oneshot::channel();
                    let _ = commands.send(Command::Connect {
                        config,
                        secret,
                        options,
                        outcome,
                    });
                    settled.await.unwrap_or(Answer::Stopped(Disconnect::System))
                }
                Request::Disconnect | Request::Traffic => {
                    let (stopped, torn_down) = oneshot::channel();
                    let _ = commands.send(Command::Disconnect(stopped));
                    let _ = torn_down.await;
                    Answer::Done
                }
            },
        }
    };
    let _ = answers.send(Event::Answer { id, answer });
}

async fn authorize(
    bus: &zbus::Connection,
    action: &str,
    credentials: tokio::net::unix::UCred,
) -> Result<(), String> {
    let pid = credentials
        .pid()
        .ok_or("the control client's process id is unknown")?;
    match super::polkit::authorized(bus, action, pid, credentials.uid()).await {
        Ok(true) => Ok(()),
        Ok(false) => Err(format!("polkit denied `{action}`")),
        Err(error) => Err(format!("polkit failed: {error}")),
    }
}

async fn send(stream: &mut tokio::net::unix::OwnedWriteHalf, event: &Event) -> std::io::Result<()> {
    let mut line = serde_json::to_vec(event).map_err(std::io::Error::other)?;
    line.push(b'\n');
    stream.write_all(&line).await
}

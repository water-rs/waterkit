//! The out-of-process host the desktop platforms share: a service that runs
//! one tunnel at a time and serves control clients over a byte stream, one
//! JSON value per line. Each platform supplies the stream's listener, how a
//! client is authorized, and the platform the tunnel runs on.

use std::future::Future;
use std::sync::Arc;

use futures::StreamExt;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot, watch};
use waterkit_system::ConnectivityInfo;

use crate::control::{Answer, Envelope, Event, Request};
use crate::host::{Counters, HostEvent, Platform, Report, Shape};
use crate::profile::ProfileOptions;
use crate::{Disconnect, TunnelError, VpnStatus};

/// A platform the service creates for each connection and tears down after
/// it.
pub trait ServicePlatform: Platform + Sized + 'static {
    /// Prepares the platform for a tunnel following `path`.
    fn open(
        path: watch::Receiver<ConnectivityInfo>,
        secret: Option<String>,
        options: ProfileOptions,
    ) -> impl Future<Output = Result<Self, TunnelError>> + Send;

    /// Removes everything the platform installed.
    fn teardown(&mut self) -> impl Future<Output = ()> + Send;
}

/// Decides whether a control client may change the tunnel; reading the
/// traffic needs no authorization.
pub trait Authorize: Clone + Send + Sync + 'static {
    /// Who the client is, as the transport reports it.
    type Peer: Clone + Send + Sync + 'static;

    /// Allows `peer`, or returns why not.
    fn authorize(&self, peer: &Self::Peer) -> impl Future<Output = Result<(), String>> + Send;
}

/// What the supervisor is asked to do.
enum Command {
    Connect {
        config: serde_json::Value,
        secret: Option<String>,
        options: ProfileOptions,
        outcome: oneshot::Sender<Answer>,
    },
    /// Stop, answering once the tunnel is torn down.
    Disconnect(oneshot::Sender<()>),
}

/// The tunnel the service runs and what its clients share.
#[derive(Clone)]
pub struct Host {
    commands: mpsc::UnboundedSender<Command>,
    status: watch::Receiver<VpnStatus>,
    counters: Arc<Counters>,
}

impl Host {
    /// Starts the supervisor for shape `S` on platform `P`; call inside the
    /// service's runtime.
    #[must_use]
    pub fn start<S: Shape, P: ServicePlatform>() -> Self {
        let (status, receiver) = watch::channel(VpnStatus::Disconnected(None));
        let counters = Arc::new(Counters::default());
        let (commands, queue) = mpsc::unbounded_channel();
        tokio::spawn(supervise::<S, P>(queue, status, Arc::clone(&counters)));
        Self {
            commands,
            status: receiver,
            counters,
        }
    }

    /// Serves one control client on `read` and `write`: forwards every
    /// status change, and carries out each request, concurrently, once
    /// `authorizer` allows `peer`.
    pub async fn serve<A: Authorize>(
        &self,
        read: impl AsyncRead + Unpin + Send,
        mut write: impl AsyncWrite + Unpin + Send,
        peer: A::Peer,
        authorizer: A,
    ) {
        let mut status = self.status.clone();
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
                        peer.clone(),
                        authorizer.clone(),
                        self.clone(),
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
}

/// Runs one tunnel at a time: a connect replaces the running tunnel.
async fn supervise<S: Shape, P: ServicePlatform>(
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
        let task = tokio::spawn(run_one::<S, P>(config, secret, options, events_rx, report));
        running = Some((events, task));
    }
}

async fn run_one<S: Shape, P: ServicePlatform>(
    config: S::Config,
    secret: Option<String>,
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
    let mut platform = match P::open(path, secret, options).await {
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

async fn answer<A: Authorize>(
    id: u64,
    request: Request,
    peer: A::Peer,
    authorizer: A,
    host: Host,
    answers: mpsc::UnboundedSender<Event>,
) {
    let answer = if request == Request::Traffic {
        Answer::Traffic(host.counters.traffic())
    } else {
        match authorizer.authorize(&peer).await {
            Err(refusal) => Answer::Refused(refusal),
            Ok(()) => match request {
                Request::Connect {
                    config,
                    secret,
                    options,
                } => {
                    let (outcome, settled) = oneshot::channel();
                    let _ = host.commands.send(Command::Connect {
                        config,
                        secret,
                        options,
                        outcome,
                    });
                    settled.await.unwrap_or(Answer::Stopped(Disconnect::System))
                }
                Request::Disconnect | Request::Traffic => {
                    let (stopped, torn_down) = oneshot::channel();
                    let _ = host.commands.send(Command::Disconnect(stopped));
                    let _ = torn_down.await;
                    Answer::Done
                }
            },
        }
    };
    let _ = answers.send(Event::Answer { id, answer });
}

async fn send(stream: &mut (impl AsyncWrite + Unpin), event: &Event) -> std::io::Result<()> {
    let mut line = serde_json::to_vec(event).map_err(std::io::Error::other)?;
    line.push(b'\n');
    stream.write_all(&line).await
}

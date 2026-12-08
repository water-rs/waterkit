//! The app's side of the control socket.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::mpsc;

use futures::channel::oneshot;
use waterkit_core::{Subscribed, SubscribedSink, subscribed};

use super::service::{SERVICE_NAME, SOCKET_NAME, bundle_id};
use crate::VpnError;
use crate::VpnStatus;
use crate::control::{Answer, Envelope, Event, Request};

type Pending = (u64, oneshot::Sender<Answer>);

/// A connection to the VPN service.
#[derive(Debug)]
pub struct Client {
    requests: mpsc::Sender<(Request, oneshot::Sender<Answer>)>,
    status: Subscribed<VpnStatus>,
}

fn socket_path() -> Result<PathBuf, VpnError> {
    let bundle_id = bundle_id().map_err(VpnError::HostUnavailable)?;
    Ok(PathBuf::from(format!("/run/{bundle_id}.{SERVICE_NAME}")).join(SOCKET_NAME))
}

impl Client {
    pub fn connect() -> Result<Self, VpnError> {
        let path = socket_path()?;
        let stream = UnixStream::connect(&path).map_err(|error| {
            VpnError::HostUnavailable(format!(
                "the VPN service's socket {} is unreachable: {error}",
                path.display()
            ))
        })?;
        let reader = stream
            .try_clone()
            .map_err(|error| VpnError::Platform(error.to_string()))?;
        let (status, sink) = subscribed(VpnStatus::Disconnected(None));
        let (requests, requests_rx) = mpsc::channel();
        let (pending, pending_rx) = mpsc::channel();
        spawn("waterkit-vpn control writer", move || {
            write(stream, &requests_rx, &pending)
        })?;
        spawn("waterkit-vpn control reader", move || {
            read(reader, &sink, &pending_rx)
        })?;
        Ok(Self { requests, status })
    }

    pub async fn request(&self, request: Request) -> Result<Answer, VpnError> {
        let (answer, answered) = oneshot::channel();
        self.requests
            .send((request, answer))
            .map_err(|_| closed())?;
        answered.await.map_err(|_| closed())
    }

    pub fn status(&self) -> Subscribed<VpnStatus> {
        self.status.clone()
    }
}

fn closed() -> VpnError {
    VpnError::HostUnavailable("the VPN service closed the control socket".to_owned())
}

fn spawn(name: &str, body: impl FnOnce() + Send + 'static) -> Result<(), VpnError> {
    std::thread::Builder::new()
        .name(name.to_owned())
        .spawn(body)
        .map(drop)
        .map_err(|error| VpnError::Platform(error.to_string()))
}

/// Numbers each request, registers its answer with the reader before the
/// request can be answered, and writes it.
fn write(
    mut stream: UnixStream,
    requests: &mpsc::Receiver<(Request, oneshot::Sender<Answer>)>,
    pending: &mpsc::Sender<Pending>,
) {
    for (id, (request, answer)) in (0..).zip(requests.iter()) {
        if pending.send((id, answer)).is_err() {
            return;
        }
        let line = serde_json::to_vec(&Envelope { id, request }).map(|mut line| {
            line.push(b'\n');
            line
        });
        let written = line
            .map_err(std::io::Error::other)
            .and_then(|line| stream.write_all(&line));
        if let Err(error) = written {
            tracing::error!(%error, "writing to the VPN service failed");
            return;
        }
    }
}

/// Publishes each status and hands each answer to its request.
fn read(stream: UnixStream, sink: &SubscribedSink<VpnStatus>, pending: &mpsc::Receiver<Pending>) {
    let mut waiting = HashMap::new();
    for line in BufReader::new(stream).lines() {
        let event = match line.map(|line| serde_json::from_str::<Event>(&line)) {
            Ok(Ok(event)) => event,
            Ok(Err(error)) => {
                tracing::error!(%error, "the VPN service sent a malformed event");
                return;
            }
            Err(error) => {
                tracing::error!(%error, "reading from the VPN service failed");
                return;
            }
        };
        match event {
            Event::Status(status) => sink.set(status),
            Event::Answer { id, answer } => {
                waiting.extend(pending.try_iter());
                match waiting.remove(&id) {
                    Some(sender) => {
                        let _ = sender.send(answer);
                    }
                    None => tracing::error!(id, "the VPN service answered an unknown request"),
                }
            }
        }
    }
}

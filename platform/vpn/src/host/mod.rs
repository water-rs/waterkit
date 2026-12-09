//! The host every platform shares: it connects the protocol, applies its
//! settings to the device, forwards packets, reconnects once when the
//! network changes or the connection fails, and counts traffic.

use std::future::Future;
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use futures::{Stream, StreamExt};
use tokio::sync::watch;
use waterkit_core::Timestamp;

use crate::protocol::{Effects, Io};
use crate::{
    Datagram, Disconnect, Network, Traffic, Tunnel, TunnelError, TunnelSettings, VpnStatus,
};

// The Android `Protector` needs the running `VpnService`, which host tests
// have no JVM to create.
#[cfg(all(test, not(target_os = "android")))]
mod tests;

/// The largest IP packet: the IPv4 total-length and IPv6 payload-length
/// fields are 16 bits (RFC 791, RFC 8200; jumbograms are not carried).
const MAX_PACKET: usize = 65_535;

/// The platform's virtual interface.
pub trait Device: Clone + Send + Sync + 'static {
    /// Reads one IP packet the device sent.
    fn recv(&self, buf: &mut [u8]) -> impl Future<Output = io::Result<usize>> + Send;
    /// Writes one IP packet to the device.
    fn send(&self, packet: &[u8]) -> impl Future<Output = io::Result<()>> + Send;
}

/// What a platform gives the host.
pub trait Platform: Send {
    /// The platform's device.
    type Device: Device;

    /// Creates the device with `settings`, or reconfigures it when it
    /// exists.
    fn establish(
        &mut self,
        settings: &TunnelSettings,
    ) -> impl Future<Output = Result<Self::Device, TunnelError>> + Send;

    /// The underlying network as it is now.
    fn network(&self) -> Network;
}

/// Something that interrupts a running tunnel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostEvent {
    /// Stop, for this reason.
    Stop(Disconnect),
    /// The underlying network changed.
    PathChanged,
}

/// The tunnel's traffic counters, shared with whoever reports them.
#[derive(Debug, Default)]
pub struct Counters {
    rx: AtomicU64,
    tx: AtomicU64,
}

impl Counters {
    fn received(&self, bytes: usize) {
        self.rx.fetch_add(bytes as u64, Ordering::Relaxed);
    }

    fn sent(&self, bytes: usize) {
        self.tx.fetch_add(bytes as u64, Ordering::Relaxed);
    }

    /// The bytes carried so far.
    pub(crate) fn traffic(&self) -> Traffic {
        Traffic {
            rx: self.rx.load(Ordering::Relaxed),
            tx: self.tx.load(Ordering::Relaxed),
        }
    }
}

/// Where the host reports to.
#[derive(Debug, Clone)]
pub struct Report {
    pub(crate) status: watch::Sender<VpnStatus>,
    pub(crate) counters: Arc<Counters>,
}

/// How one connection ended.
enum Ended {
    Stopped(Disconnect),
    Lost,
}

async fn next_event(events: &mut (impl Stream<Item = HostEvent> + Unpin)) -> HostEvent {
    // Every platform keeps its event source open while the tunnel runs;
    // one ending is the platform stopping the host.
    events
        .next()
        .await
        .unwrap_or(HostEvent::Stop(Disconnect::System))
}

/// Runs a [`Tunnel`] until it stops, returning why.
pub async fn run_tunnel<T: Tunnel, P: Platform>(
    config: &T::Config,
    platform: &mut P,
    events: &mut (impl Stream<Item = HostEvent> + Unpin + Send),
    report: &Report,
) -> Disconnect {
    let mut reconnecting = false;
    loop {
        report.status.send_replace(if reconnecting {
            VpnStatus::Reconnecting
        } else {
            VpnStatus::Connecting
        });
        let network = platform.network();
        let connected = tokio::select! {
            connected = T::connect(config, &network) => connected,
            event = next_event(events) => match event {
                HostEvent::Stop(reason) => return stopped(report, reason),
                HostEvent::PathChanged => continue,
            },
        };
        let (tunnel, settings) = match connected {
            Ok(connected) => connected,
            Err(error) => return failed(error),
        };
        let device = match platform.establish(&settings).await {
            Ok(device) => device,
            Err(error) => return failed(error),
        };
        report.status.send_replace(VpnStatus::Connected {
            since: Timestamp::now(),
        });
        let ended = tokio::select! {
            result = forward_out(&device, &tunnel, &report.counters) => lost(result),
            result = forward_in(&device, &tunnel, &report.counters) => lost(result),
            result = tunnel.drive() => lost(result),
            event = next_event(events) => match event {
                HostEvent::Stop(reason) => Ended::Stopped(reason),
                HostEvent::PathChanged => {
                    tracing::info!("the underlying network changed; reconnecting");
                    Ended::Lost
                }
            },
        };
        match ended {
            Ended::Stopped(reason) => return stopped(report, reason),
            Ended::Lost => reconnecting = true,
        }
    }
}

fn lost(result: io::Result<()>) -> Ended {
    if let Err(error) = result {
        tracing::warn!(%error, "the tunnel connection failed; reconnecting");
    }
    Ended::Lost
}

fn stopped(report: &Report, reason: Disconnect) -> Disconnect {
    report.status.send_replace(VpnStatus::Disconnecting);
    reason
}

fn io_failure(context: &str, error: &io::Error) -> TunnelError {
    TunnelError::Io(format!("{context}: {error}"))
}

fn failed(error: TunnelError) -> Disconnect {
    tracing::error!(%error, "the tunnel could not connect");
    Disconnect::Failed(error)
}

async fn forward_out<T: Tunnel, D: Device>(
    device: &D,
    tunnel: &T,
    counters: &Counters,
) -> io::Result<()> {
    let mut buf = vec![0; MAX_PACKET];
    loop {
        let length = device.recv(&mut buf).await?;
        tunnel.send(&buf[..length]).await?;
        counters.sent(length);
    }
}

async fn forward_in<T: Tunnel, D: Device>(
    device: &D,
    tunnel: &T,
    counters: &Counters,
) -> io::Result<()> {
    let mut buf = vec![0; MAX_PACKET];
    loop {
        let length = tunnel.recv(&mut buf).await?;
        device.send(&buf[..length]).await?;
        counters.received(length);
    }
}

/// One [`Datagram`] connection: the state machine, its socket and the
/// device once established.
struct DatagramSession<D: Datagram, V: Device> {
    machine: D,
    socket: tokio::net::UdpSocket,
    device: Option<V>,
    effects: Effects,
}

/// What applying a call's effects found.
enum Applied {
    Running,
    Failed(TunnelError),
}

impl<D: Datagram, V: Device> DatagramSession<D, V> {
    async fn apply<P: Platform<Device = V>>(
        &mut self,
        platform: &mut P,
        report: &Report,
    ) -> Applied {
        if let Some(settings) = self.effects.establish.take() {
            match platform.establish(&settings).await {
                Ok(device) => {
                    if self.device.is_none() {
                        report.status.send_replace(VpnStatus::Connected {
                            since: Timestamp::now(),
                        });
                    }
                    self.device = Some(device);
                }
                Err(error) => return Applied::Failed(error),
            }
        }
        for datagram in self.effects.transmit.iter() {
            if let Err(error) = self.socket.send(datagram).await {
                return Applied::Failed(io_failure("sending to the peer", &error));
            }
        }
        if let Some(device) = &self.device {
            for packet in self.effects.deliver.iter() {
                if let Err(error) = device.send(packet).await {
                    return Applied::Failed(io_failure("writing to the device", &error));
                }
                report.counters.received(packet.len());
            }
        }
        let outcome = self
            .effects
            .failure
            .take()
            .map_or(Applied::Running, Applied::Failed);
        self.effects.clear();
        outcome
    }
}

async fn recv_device<V: Device>(device: Option<&V>, buf: &mut [u8]) -> io::Result<usize> {
    match device {
        Some(device) => device.recv(buf).await,
        None => std::future::pending().await,
    }
}

async fn sleep_until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline.into()).await,
        None => std::future::pending().await,
    }
}

/// Runs a [`Datagram`] state machine until it stops, returning why.
pub async fn run_datagram<D: Datagram, P: Platform>(
    config: &D::Config,
    platform: &mut P,
    events: &mut (impl Stream<Item = HostEvent> + Unpin + Send),
    report: &Report,
) -> Disconnect {
    let mut reconnecting = false;
    loop {
        report.status.send_replace(if reconnecting {
            VpnStatus::Reconnecting
        } else {
            VpnStatus::Connecting
        });
        let network = platform.network();
        let mut effects = Effects::default();
        let (machine, peer) = match D::new(config, &mut Io::new(&mut effects, Instant::now())) {
            Ok(created) => created,
            Err(error) => return failed(error),
        };
        let socket = match connect_udp(&network, peer).await {
            Ok(socket) => socket,
            Err(error) => {
                return failed(io_failure(
                    &format!("connecting to the peer {peer}"),
                    &error,
                ));
            }
        };
        let mut session = DatagramSession::<D, P::Device> {
            machine,
            socket,
            device: None,
            effects,
        };
        let mut device_buf = vec![0; MAX_PACKET];
        let mut socket_buf = vec![0; MAX_PACKET];
        let ended = loop {
            if let Applied::Failed(error) = session.apply(platform, report).await {
                if session.device.is_none() {
                    return failed(error);
                }
                tracing::warn!(%error, "the tunnel connection failed; reconnecting");
                break Ended::Lost;
            }
            let deadline = session.machine.deadline();
            tokio::select! {
                read = recv_device(session.device.as_ref(), &mut device_buf) => match read {
                    Ok(length) => {
                        report.counters.sent(length);
                        session.machine.outbound(
                            &device_buf[..length],
                            &mut Io::new(&mut session.effects, Instant::now()),
                        );
                    }
                    Err(error) => break lost(Err(error)),
                },
                read = session.socket.recv(&mut socket_buf) => match read {
                    Ok(length) => session.machine.inbound(
                        &socket_buf[..length],
                        &mut Io::new(&mut session.effects, Instant::now()),
                    ),
                    Err(error) => break lost(Err(error)),
                },
                () = sleep_until(deadline) => {
                    let now = Instant::now();
                    session.machine.on_timer(now, &mut Io::new(&mut session.effects, now));
                }
                event = next_event(events) => match event {
                    HostEvent::Stop(reason) => break Ended::Stopped(reason),
                    HostEvent::PathChanged => {
                        tracing::info!("the underlying network changed; reconnecting");
                        break Ended::Lost;
                    }
                },
            }
        };
        match ended {
            Ended::Stopped(reason) => return stopped(report, reason),
            Ended::Lost => reconnecting = true,
        }
    }
}

async fn connect_udp(network: &Network, peer: SocketAddr) -> io::Result<tokio::net::UdpSocket> {
    let bind = match peer {
        SocketAddr::V4(_) => SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
        SocketAddr::V6(_) => SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)),
    };
    let socket = network.udp(bind)?;
    socket.connect(peer).await?;
    Ok(socket)
}

/// A protocol shape a host runs: [`Tunnel`] or [`Datagram`].
pub trait Shape: Send + 'static {
    /// The protocol's config.
    type Config: serde::de::DeserializeOwned + Send + Sync + 'static;

    /// Runs one tunnel on `platform` until it stops.
    fn run<P: Platform>(
        config: &Self::Config,
        platform: &mut P,
        events: &mut (impl Stream<Item = HostEvent> + Unpin + Send),
        report: &Report,
    ) -> impl Future<Output = Disconnect> + Send;
}

/// Runs a [`Tunnel`] in a host.
pub struct AsTunnel<T>(std::marker::PhantomData<T>);

impl<T> std::fmt::Debug for AsTunnel<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AsTunnel")
    }
}

/// Runs a [`Datagram`] in a host.
pub struct AsDatagram<D>(std::marker::PhantomData<D>);

impl<D> std::fmt::Debug for AsDatagram<D> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AsDatagram")
    }
}

impl<T: Tunnel> Shape for AsTunnel<T> {
    type Config = T::Config;

    async fn run<P: Platform>(
        config: &T::Config,
        platform: &mut P,
        events: &mut (impl Stream<Item = HostEvent> + Unpin + Send),
        report: &Report,
    ) -> Disconnect {
        run_tunnel::<T, P>(config, platform, events, report).await
    }
}

impl<D: Datagram> Shape for AsDatagram<D> {
    type Config = D::Config;

    async fn run<P: Platform>(
        config: &D::Config,
        platform: &mut P,
        events: &mut (impl Stream<Item = HostEvent> + Unpin + Send),
        report: &Report,
    ) -> Disconnect {
        run_datagram::<D, P>(config, platform, events, report).await
    }
}

//! The shared host against an in-memory device and a loopback peer that
//! decrypts each datagram and sends the packet back encrypted, so a packet
//! the device sends returns to it.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use futures::StreamExt;
use tokio::sync::{Mutex, mpsc};

use super::*;
use crate::Protocol;
use crate::sys::Protector;

/// The test cipher's key: XOR with one byte.
const KEY: u8 = 0x5a;

fn xor(data: &[u8]) -> Vec<u8> {
    data.iter().map(|byte| byte ^ KEY).collect()
}

/// A peer that answers each datagram with itself and counts keepalives
/// (an empty datagram) without answering them.
async fn peer() -> (SocketAddr, Arc<AtomicUsize>) {
    let socket = tokio::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("peer socket");
    let addr = socket.local_addr().expect("peer address");
    let keepalives = Arc::new(AtomicUsize::new(0));
    let counted = keepalives.clone();
    tokio::spawn(async move {
        let mut buf = vec![0; MAX_PACKET];
        loop {
            let (length, from) = socket.recv_from(&mut buf).await.expect("peer recv");
            if length == 0 {
                counted.fetch_add(1, Ordering::Relaxed);
            } else {
                socket
                    .send_to(&buf[..length], from)
                    .await
                    .expect("peer send");
            }
        }
    });
    (addr, keepalives)
}

#[derive(Clone)]
struct MemoryDevice {
    from_device: Arc<Mutex<mpsc::Receiver<Vec<u8>>>>,
    to_device: mpsc::Sender<Vec<u8>>,
}

impl Device for MemoryDevice {
    async fn recv(&self, buf: &mut [u8]) -> io::Result<usize> {
        let packet = self
            .from_device
            .lock()
            .await
            .recv()
            .await
            .ok_or_else(|| io::Error::from(io::ErrorKind::BrokenPipe))?;
        buf[..packet.len()].copy_from_slice(&packet);
        Ok(packet.len())
    }

    async fn send(&self, packet: &[u8]) -> io::Result<()> {
        self.to_device
            .send(packet.to_vec())
            .await
            .map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))
    }
}

struct MemoryPlatform {
    device: MemoryDevice,
    established: Arc<std::sync::Mutex<Vec<TunnelSettings>>>,
    path: waterkit_system::ConnectivityInfo,
}

impl Platform for MemoryPlatform {
    type Device = MemoryDevice;

    async fn establish(&mut self, settings: &TunnelSettings) -> Result<MemoryDevice, TunnelError> {
        self.established
            .lock()
            .expect("settings log")
            .push(settings.clone());
        Ok(self.device.clone())
    }

    fn network(&self) -> Network {
        Network::new(Protector::for_tests(), self.path.clone(), None)
    }
}

struct Harness {
    platform: MemoryPlatform,
    into_device: mpsc::Sender<Vec<u8>>,
    out_of_device: mpsc::Receiver<Vec<u8>>,
    established: Arc<std::sync::Mutex<Vec<TunnelSettings>>>,
}

async fn harness() -> Harness {
    let (into_device, from_device) = mpsc::channel(16);
    let (to_device, out_of_device) = mpsc::channel(16);
    let established = Arc::default();
    let path = std::pin::pin!(waterkit_system::connectivity_changes())
        .next()
        .await
        .expect("an initial connectivity snapshot")
        .expect("connectivity reads");
    Harness {
        platform: MemoryPlatform {
            device: MemoryDevice {
                from_device: Arc::new(Mutex::new(from_device)),
                to_device,
            },
            established: Arc::clone(&established),
            path,
        },
        into_device,
        out_of_device,
        established,
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct PeerConfig {
    peer: SocketAddr,
}

fn settings(peer: SocketAddr) -> TunnelSettings {
    TunnelSettings::new(peer.ip())
        .address(Ipv4Addr::new(10, 64, 0, 2))
        .default_route()
}

struct XorTunnel {
    socket: tokio::net::UdpSocket,
}

impl Protocol for XorTunnel {
    type Config = PeerConfig;
}

impl Tunnel for XorTunnel {
    async fn connect(
        config: &PeerConfig,
        net: &Network,
    ) -> Result<(Self, TunnelSettings), TunnelError> {
        let socket = net.udp(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))?;
        socket.connect(config.peer).await?;
        Ok((Self { socket }, settings(config.peer)))
    }

    async fn send(&self, packet: &[u8]) -> io::Result<()> {
        self.socket.send(&xor(packet)).await.map(drop)
    }

    async fn recv(&self, buf: &mut [u8]) -> io::Result<usize> {
        let length = self.socket.recv(buf).await?;
        let plain = xor(&buf[..length]);
        buf[..length].copy_from_slice(&plain);
        Ok(length)
    }
}

/// The test keepalive period.
const KEEPALIVE: Duration = Duration::from_millis(50);

struct XorDatagram {
    next_keepalive: Instant,
}

impl Protocol for XorDatagram {
    type Config = PeerConfig;
}

impl Datagram for XorDatagram {
    fn new(config: &PeerConfig, io: &mut Io<'_>) -> Result<(Self, SocketAddr), TunnelError> {
        io.establish(settings(config.peer));
        Ok((
            Self {
                next_keepalive: io.now() + KEEPALIVE,
            },
            config.peer,
        ))
    }

    fn outbound(&mut self, packet: &[u8], io: &mut Io<'_>) {
        io.transmit(&xor(packet));
    }

    fn inbound(&mut self, datagram: &[u8], io: &mut Io<'_>) {
        io.deliver(&xor(datagram));
    }

    fn deadline(&self) -> Option<Instant> {
        Some(self.next_keepalive)
    }

    fn on_timer(&mut self, now: Instant, io: &mut Io<'_>) {
        io.transmit(&[]);
        self.next_keepalive = now + KEEPALIVE;
    }
}

async fn wait_for(status: &mut watch::Receiver<VpnStatus>, want: fn(&VpnStatus) -> bool) {
    tokio::time::timeout(Duration::from_secs(5), status.wait_for(want))
        .await
        .expect("the status arrives in time")
        .expect("the host is running");
}

/// Connect, carry a packet both ways, reconnect on a path change, stop.
async fn exercise<F, Fut>(run: F)
where
    F: FnOnce(PeerConfig, MemoryPlatform, mpsc::UnboundedReceiver<HostEvent>, Report) -> Fut,
    Fut: Future<Output = Disconnect> + Send + 'static,
{
    let (peer, _) = peer().await;
    let mut harness = harness().await;
    let (events, events_rx) = mpsc::unbounded_channel();
    let (status, mut status_rx) = watch::channel(VpnStatus::Disconnected(None));
    let report = Report {
        status,
        counters: Arc::default(),
    };
    let counters = Arc::clone(&report.counters);
    let host = tokio::spawn(run(
        PeerConfig { peer },
        harness.platform,
        events_rx,
        report,
    ));

    wait_for(&mut status_rx, |s| matches!(s, VpnStatus::Connected { .. })).await;
    let packet = b"\x45 an IPv4 packet".to_vec();
    harness
        .into_device
        .send(packet.clone())
        .await
        .expect("device open");
    let echoed = tokio::time::timeout(Duration::from_secs(5), harness.out_of_device.recv())
        .await
        .expect("the packet returns in time");
    assert_eq!(echoed.as_deref(), Some(packet.as_slice()));
    let traffic = counters.traffic();
    assert_eq!(
        (traffic.tx, traffic.rx),
        (packet.len() as u64, packet.len() as u64)
    );

    events.send(HostEvent::PathChanged).expect("host running");
    wait_for(&mut status_rx, |s| *s == VpnStatus::Reconnecting).await;
    wait_for(&mut status_rx, |s| matches!(s, VpnStatus::Connected { .. })).await;
    assert_eq!(harness.established.lock().expect("settings log").len(), 2);

    events
        .send(HostEvent::Stop(Disconnect::User))
        .expect("host running");
    assert_eq!(host.await.expect("host task"), Disconnect::User);
    assert_eq!(*status_rx.borrow(), VpnStatus::Disconnecting);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tunnel_carries_traffic_reconnects_and_stops() {
    exercise(|config, mut platform, events, report| async move {
        let mut events = tokio_stream_from(events);
        run_tunnel::<XorTunnel, _>(&config, &mut platform, &mut events, &report).await
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_datagram_carries_traffic_reconnects_and_stops() {
    exercise(|config, mut platform, events, report| async move {
        let mut events = tokio_stream_from(events);
        run_datagram::<XorDatagram, _>(&config, &mut platform, &mut events, &report).await
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_datagram_timer_fires() {
    let (peer, keepalives) = peer().await;
    let mut harness = harness().await;
    let (events, events_rx) = mpsc::unbounded_channel();
    let (status, _status_rx) = watch::channel(VpnStatus::Disconnected(None));
    let report = Report {
        status,
        counters: Arc::default(),
    };
    let host = tokio::spawn(async move {
        let mut events = tokio_stream_from(events_rx);
        run_datagram::<XorDatagram, _>(
            &PeerConfig { peer },
            &mut harness.platform,
            &mut events,
            &report,
        )
        .await
    });
    tokio::time::sleep(KEEPALIVE * 6).await;
    assert!(
        keepalives.load(Ordering::Relaxed) >= 2,
        "keepalives: {keepalives:?}"
    );
    events
        .send(HostEvent::Stop(Disconnect::User))
        .expect("host running");
    assert_eq!(host.await.expect("host task"), Disconnect::User);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_first_connect_fails_without_retrying() {
    let mut harness = harness().await;
    let (_events, events_rx) = mpsc::unbounded_channel::<HostEvent>();
    let (status, _) = watch::channel(VpnStatus::Disconnected(None));
    let report = Report {
        status,
        counters: Arc::default(),
    };
    struct Refused;
    impl Protocol for Refused {
        type Config = ();
    }
    impl Tunnel for Refused {
        async fn connect((): &(), _: &Network) -> Result<(Self, TunnelSettings), TunnelError> {
            Err(TunnelError::Protocol("refused".to_owned()))
        }
        async fn send(&self, _: &[u8]) -> io::Result<()> {
            unreachable!("never connects")
        }
        async fn recv(&self, _: &mut [u8]) -> io::Result<usize> {
            unreachable!("never connects")
        }
    }
    let mut events = tokio_stream_from(events_rx);
    let ended = run_tunnel::<Refused, _>(&(), &mut harness.platform, &mut events, &report).await;
    assert_eq!(
        ended,
        Disconnect::Failed(TunnelError::Protocol("refused".to_owned()))
    );
    assert!(harness.established.lock().expect("settings log").is_empty());
}

fn tokio_stream_from(
    mut receiver: mpsc::UnboundedReceiver<HostEvent>,
) -> impl Stream<Item = HostEvent> + Unpin + Send {
    Box::pin(futures::stream::poll_fn(move |cx| receiver.poll_recv(cx)))
}

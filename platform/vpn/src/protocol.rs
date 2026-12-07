//! The contracts a protocol implements: [`Tunnel`] for libraries that own
//! their I/O, [`Datagram`] for sans-IO state machines.

use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::time::Instant;

use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::{Network, TunnelError, TunnelSettings};

/// What both protocol shapes share: the configuration persisted with the
/// profile, so a start the system initiates (on demand, always-on, the
/// system settings) has it too.
pub trait Protocol: Send + Sized + 'static {
    /// The protocol's configuration.
    type Config: Serialize + DeserializeOwned + Send + Sync + 'static;
}

/// A protocol whose library owns its sockets, such as quinn, s2n-quic or
/// shadowsocks.
///
/// `send` and `recv` take `&self`, so the host runs both directions at
/// once. `drive` runs the protocol's background work (keepalives); it plays
/// the role of the connection future hyper's `handshake` returns.
pub trait Tunnel: Protocol + Sync {
    /// Connects through `net`, whose sockets bypass the tunnel, and returns
    /// the connected tunnel with the interface it needs.
    fn connect(
        config: &Self::Config,
        net: &Network,
    ) -> impl Future<Output = Result<(Self, TunnelSettings), TunnelError>> + Send;

    /// Sends one IP packet from the device to the peer.
    fn send(&self, packet: &[u8]) -> impl Future<Output = io::Result<()>> + Send;

    /// Receives one IP packet for the device into `buf`, returning its
    /// length.
    fn recv(&self, buf: &mut [u8]) -> impl Future<Output = io::Result<usize>> + Send;

    /// Runs the protocol's background work. It never completes by default;
    /// an error ends the connection.
    fn drive(&self) -> impl Future<Output = io::Result<()>> + Send {
        std::future::pending()
    }
}

/// A sans-IO protocol state machine, such as boringtun's `Tunn` or
/// quinn-proto's `Connection`.
///
/// The host owns the UDP socket to the peer, the device and the timer, and
/// drives the state machine from one task, so it needs no lock. Each call
/// writes its output through [`Io`].
pub trait Datagram: Protocol {
    /// Creates the state machine and returns the peer's address. It may
    /// call [`Io::establish`] now or once the handshake completes.
    ///
    /// # Errors
    ///
    /// Returns an error when the configuration cannot start a connection.
    fn new(config: &Self::Config, io: &mut Io<'_>) -> Result<(Self, SocketAddr), TunnelError>;

    /// Handles one IP packet from the device.
    fn outbound(&mut self, packet: &[u8], io: &mut Io<'_>);

    /// Handles one UDP datagram from the peer.
    fn inbound(&mut self, datagram: &[u8], io: &mut Io<'_>);

    /// When [`on_timer`](Self::on_timer) is next due; `None` when no timer
    /// is pending.
    fn deadline(&self) -> Option<Instant>;

    /// Handles the timer at [`deadline`](Self::deadline).
    fn on_timer(&mut self, now: Instant, io: &mut Io<'_>);
}

/// Packets queued in one reused buffer.
#[derive(Debug, Default)]
pub(crate) struct Outbox {
    bytes: Vec<u8>,
    ends: Vec<usize>,
}

impl Outbox {
    fn push(&mut self, packet: &[u8]) {
        self.bytes.extend_from_slice(packet);
        self.ends.push(self.bytes.len());
    }

    /// The queued packets, in order.
    pub(crate) fn iter(&self) -> impl Iterator<Item = &[u8]> {
        let mut start = 0;
        self.ends.iter().map(move |&end| {
            let packet = &self.bytes[start..end];
            start = end;
            packet
        })
    }

    pub(crate) fn clear(&mut self) {
        self.bytes.clear();
        self.ends.clear();
    }
}

/// What a [`Datagram`] call produced.
#[derive(Debug, Default)]
pub(crate) struct Effects {
    pub(crate) transmit: Outbox,
    pub(crate) deliver: Outbox,
    pub(crate) establish: Option<TunnelSettings>,
    pub(crate) failure: Option<TunnelError>,
}

impl Effects {
    pub(crate) fn clear(&mut self) {
        self.transmit.clear();
        self.deliver.clear();
        self.establish = None;
        self.failure = None;
    }
}

/// The output side of a [`Datagram`] call.
#[derive(Debug)]
pub struct Io<'a> {
    effects: &'a mut Effects,
    now: Instant,
}

impl<'a> Io<'a> {
    pub(crate) const fn new(effects: &'a mut Effects, now: Instant) -> Self {
        Self { effects, now }
    }

    /// Sends a datagram to the peer.
    pub fn transmit(&mut self, datagram: &[u8]) {
        self.effects.transmit.push(datagram);
    }

    /// Delivers an IP packet to the device.
    pub fn deliver(&mut self, packet: &[u8]) {
        self.effects.deliver.push(packet);
    }

    /// Applies the interface settings. The first call marks the tunnel
    /// connected; a later one reconfigures the interface.
    pub fn establish(&mut self, settings: TunnelSettings) {
        self.effects.establish = Some(settings);
    }

    /// Ends the connection; the host reconnects once.
    pub fn fail(&mut self, error: TunnelError) {
        self.effects.failure = Some(error);
    }

    /// The time of this call.
    #[must_use]
    pub const fn now(&self) -> Instant {
        self.now
    }
}

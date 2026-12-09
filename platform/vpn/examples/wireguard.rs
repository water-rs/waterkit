//! A `WireGuard` protocol for waterkit-vpn, written as a [`Datagram`] over
//! boringtun's sans-IO `Tunn`.
//!
//! The app exports it with `waterkit_vpn::export!(datagram: WireGuard)`,
//! which `water package` turns into the platform's tunnel host. Run as a
//! program, the example is the app side: it connects with the config in the
//! JSON file named by its first argument, reports the status and the
//! traffic, and disconnects on Enter. `--block-outside-tunnel` and
//! `--allow-lan` set the profile's options of the same names.

use std::io;
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use boringtun::noise::errors::WireGuardError;
use boringtun::noise::{Tunn, TunnResult};
use boringtun::x25519::{PublicKey, StaticSecret};
use serde::{Deserialize, Serialize};
use waterkit_vpn::ipnet::IpNet;
use waterkit_vpn::{AppFilter, Datagram, Io, Profile, Protocol, TunnelError, TunnelSettings, Vpn};

/// boringtun's own device calls `update_timers` every 250 ms
/// (`device/mod.rs`, `register_timers`).
const TIMER_TICK: Duration = Duration::from_millis(250);

/// The largest datagram `Tunn` writes: an IP packet plus `WireGuard`'s 32-byte
/// data header and 16-byte tag (the `WireGuard` paper, section 5.4.6).
const BUFFER: usize = 65_535 + 32 + 16;

/// A `WireGuard` peer, the way `wg-quick` configures one.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    /// This side's private key, base64.
    pub private_key: String,
    /// The peer's public key, base64.
    pub peer_public_key: String,
    /// The peer's address.
    pub endpoint: SocketAddr,
    /// This side's interface addresses.
    pub addresses: Vec<IpNet>,
    /// The networks routed to the peer.
    pub allowed_ips: Vec<IpNet>,
    /// DNS servers reached through the tunnel.
    pub dns: Vec<IpAddr>,
    /// Seconds between keepalives, when set.
    pub persistent_keepalive: Option<u16>,
    /// The apps whose traffic the tunnel carries; every app when unset.
    #[serde(default)]
    pub apps: Option<AppFilter>,
}

/// A `WireGuard` session.
pub struct WireGuard {
    tunn: Tunn,
    buf: Box<[u8]>,
    next_tick: Instant,
}

impl std::fmt::Debug for WireGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WireGuard")
            .field("next_tick", &self.next_tick)
            .finish_non_exhaustive()
    }
}

impl Protocol for WireGuard {
    type Config = Config;
}

fn key(name: &str, encoded: &str) -> Result<[u8; 32], TunnelError> {
    STANDARD
        .decode(encoded)
        .ok()
        .and_then(|bytes| <[u8; 32]>::try_from(bytes).ok())
        .ok_or_else(|| TunnelError::Config(format!("{name} is not a base64 32-byte key")))
}

impl Datagram for WireGuard {
    fn new(config: &Config, io: &mut Io<'_>) -> Result<(Self, SocketAddr), TunnelError> {
        let private = StaticSecret::from(key("private_key", &config.private_key)?);
        let peer = PublicKey::from(key("peer_public_key", &config.peer_public_key)?);
        let mut settings = TunnelSettings::new(config.endpoint.ip());
        for address in &config.addresses {
            settings = settings.address(*address);
        }
        for network in &config.allowed_ips {
            settings = settings.route(*network);
        }
        if !config.dns.is_empty() {
            settings = settings.dns(config.dns.clone());
        }
        if let Some(apps) = &config.apps {
            settings = settings.apps(apps.clone());
        }
        io.establish(settings);
        let mut session = Self {
            tunn: Tunn::new(private, peer, None, config.persistent_keepalive, 0, None),
            buf: vec![0; BUFFER].into_boxed_slice(),
            next_tick: io.now() + TIMER_TICK,
        };
        if let TunnResult::WriteToNetwork(initiation) = session
            .tunn
            .format_handshake_initiation(&mut session.buf, false)
        {
            io.transmit(initiation);
        }
        Ok((session, config.endpoint))
    }

    fn outbound(&mut self, packet: &[u8], io: &mut Io<'_>) {
        match self.tunn.encapsulate(packet, &mut self.buf) {
            TunnResult::WriteToNetwork(datagram) => io.transmit(datagram),
            TunnResult::Err(error) => tracing::warn!(?error, "encapsulating a packet failed"),
            _ => {}
        }
    }

    fn inbound(&mut self, datagram: &[u8], io: &mut Io<'_>) {
        let mut result = self.tunn.decapsulate(None, datagram, &mut self.buf);
        loop {
            match result {
                // A handshake reply can release packets queued behind it;
                // boringtun hands them out on repeated empty calls.
                TunnResult::WriteToNetwork(reply) => {
                    io.transmit(reply);
                    result = self.tunn.decapsulate(None, &[], &mut self.buf);
                }
                TunnResult::WriteToTunnelV4(packet, _) | TunnResult::WriteToTunnelV6(packet, _) => {
                    io.deliver(packet);
                    return;
                }
                TunnResult::Err(error) => {
                    tracing::warn!(?error, "decapsulating a datagram failed");
                    return;
                }
                TunnResult::Done => return,
            }
        }
    }

    fn deadline(&self) -> Option<Instant> {
        Some(self.next_tick)
    }

    fn on_timer(&mut self, now: Instant, io: &mut Io<'_>) {
        match self.tunn.update_timers(&mut self.buf) {
            TunnResult::WriteToNetwork(datagram) => io.transmit(datagram),
            TunnResult::Err(WireGuardError::ConnectionExpired) => {
                io.fail(TunnelError::Protocol(
                    "the WireGuard session expired".to_owned(),
                ));
            }
            TunnResult::Err(error) => tracing::warn!(?error, "a WireGuard timer failed"),
            _ => {}
        }
        self.next_tick = now + TIMER_TICK;
    }
}

waterkit_vpn::export!(datagram: WireGuard);

fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt::init();
    let mut args = std::env::args().skip(1);
    let path = args
        .next()
        .ok_or("usage: wireguard <config.json> [--block-outside-tunnel] [--allow-lan]")?;
    let config: Config = serde_json::from_str(&std::fs::read_to_string(path)?)?;
    let mut profile = Profile::new("WireGuard example", config);
    for flag in args {
        profile = match flag.as_str() {
            "--block-outside-tunnel" => profile.block_outside_tunnel(),
            "--allow-lan" => profile.allow_lan(),
            other => return Err(format!("unknown flag {other}").into()),
        };
    }
    futures::executor::block_on(async {
        let vpn = Vpn::<WireGuard>::open(profile).await?;
        vpn.connect().await?;
        tracing::info!("connected; press Enter to disconnect");
        io::stdin().read_line(&mut String::new())?;
        tracing::info!(traffic = ?vpn.traffic().await?, "disconnecting");
        vpn.disconnect().await?;
        Ok(())
    })
}

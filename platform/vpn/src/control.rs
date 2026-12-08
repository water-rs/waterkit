//! The messages an app and an out-of-process tunnel host exchange, one JSON
//! value per line. Requests carry an id their answer repeats, so a
//! disconnect can overtake a connect still waiting for its handshake.

use serde::{Deserialize, Serialize};

#[cfg(any(target_os = "linux", target_os = "windows"))]
use crate::VpnStatus;
use crate::profile::ProfileOptions;
use crate::{Disconnect, Traffic};

/// A request and the id its answer carries, on the desktop control stream.
#[cfg(any(target_os = "linux", target_os = "windows"))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Envelope {
    pub id: u64,
    pub request: Request,
}

/// What the app asks the host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    /// Connect with this config, replacing a running tunnel; answered once
    /// the tunnel connects or ends.
    Connect {
        config: serde_json::Value,
        secret: Option<String>,
        options: ProfileOptions,
    },
    /// Stop the tunnel.
    Disconnect,
    /// Report the traffic so far.
    Traffic,
}

/// What the host tells the app: every status change, unprompted, and an
/// answer to each request.
#[cfg(any(target_os = "linux", target_os = "windows"))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Event {
    /// The tunnel's status changed.
    Status(VpnStatus),
    /// The answer to request `id`.
    Answer { id: u64, answer: Answer },
}

/// The answer to one request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Answer {
    /// Carried out; for a connect, the tunnel connected.
    Done,
    /// The traffic so far.
    Traffic(Traffic),
    /// The connect ended before the tunnel connected.
    Stopped(Disconnect),
    /// The request was refused.
    Refused(String),
}

//! The messages an app and an out-of-process tunnel host exchange, one JSON
//! value per line.

use serde::{Deserialize, Serialize};

use crate::profile::ProfileOptions;
use crate::{Traffic, VpnStatus};

/// What the app asks the host.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) enum Request {
    /// Connect with this config, replacing a running tunnel.
    Connect {
        config: serde_json::Value,
        secret: Option<Vec<u8>>,
        options: ProfileOptions,
    },
    /// Stop the tunnel.
    Disconnect,
    /// Report the traffic so far.
    Traffic,
}

/// What the host tells the app: every status change, unprompted, and an
/// answer to each request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) enum Event {
    /// The tunnel's status changed.
    Status(VpnStatus),
    /// The traffic so far, answering [`Request::Traffic`].
    Traffic(Traffic),
    /// The request was carried out.
    Done,
    /// The request was refused.
    Refused(String),
}

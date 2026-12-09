//! The provider as the host's platform.

use block2::RcBlock;
use objc2::rc::Retained;
use objc2_foundation::NSError;
use objc2_network_extension::NEPacketTunnelProvider;
use tokio::sync::{oneshot, watch};
use waterkit_system::ConnectivityInfo;

use super::Protector;
use super::device::FlowDevice;
use crate::host::Platform;
use crate::{Network, TunnelError, TunnelSettings};

/// Packets buffered between the packet flow and the host.
const QUEUE: usize = 256;

/// The running provider.
pub struct ApplePlatform {
    provider: Retained<NEPacketTunnelProvider>,
    device: Option<FlowDevice>,
    path: watch::Receiver<ConnectivityInfo>,
    secret: Option<String>,
}

// SAFETY: Network Extension calls a provider's methods from any thread; the
// host only applies settings and reads its packet flow through it.
#[expect(
    clippy::non_send_fields_in_send_ty,
    reason = "NEPacketTunnelProvider is documented as usable from any thread; see SAFETY"
)]
unsafe impl Send for ApplePlatform {}
// SAFETY: as above; shared access only reads the provider's packet flow
// and applies settings, both callable from any thread.
unsafe impl Sync for ApplePlatform {}

impl ApplePlatform {
    pub const fn new(
        provider: Retained<NEPacketTunnelProvider>,
        path: watch::Receiver<ConnectivityInfo>,
        secret: Option<String>,
    ) -> Self {
        Self {
            provider,
            device: None,
            path,
            secret,
        }
    }

    /// Asks the system to apply `settings`; the receiver resolves with its
    /// error, if any. The Objective-C values stay in this synchronous call
    /// so the host's future stays `Send`.
    fn request(&self, settings: &TunnelSettings) -> oneshot::Receiver<Option<String>> {
        let (done, applied) = oneshot::channel::<Option<String>>();
        let done = std::sync::Mutex::new(Some(done));
        let handler = RcBlock::new(move |error: *mut NSError| {
            // SAFETY: the system passes null or a valid error.
            let error =
                unsafe { error.as_ref() }.map(|error| error.localizedDescription().to_string());
            if let Some(done) = done.lock().ok().and_then(|mut done| done.take()) {
                let _ = done.send(error);
            }
        });
        let network = super::settings::network_settings(settings);
        // SAFETY: the provider copies the block and calls it once.
        unsafe {
            self.provider
                .setTunnelNetworkSettings_completionHandler(Some(&network), Some(&handler));
        }
        applied
    }

    /// Applies `settings`, resolving once the system has.
    async fn apply(&self, settings: &TunnelSettings) -> Result<(), TunnelError> {
        match self.request(settings).await {
            Ok(None) => Ok(()),
            Ok(Some(error)) => Err(TunnelError::Platform(format!(
                "Network Extension refused the tunnel settings: {error}"
            ))),
            Err(_) => Err(TunnelError::Platform(
                "Network Extension dropped the tunnel settings request".to_owned(),
            )),
        }
    }
}

impl Platform for ApplePlatform {
    type Device = FlowDevice;

    async fn establish(&mut self, settings: &TunnelSettings) -> Result<FlowDevice, TunnelError> {
        self.apply(settings).await?;
        let provider = &self.provider;
        // SAFETY: the packet flow is valid once settings are applied.
        Ok(self
            .device
            .get_or_insert_with(|| FlowDevice::new(unsafe { provider.packetFlow() }, QUEUE))
            .clone())
    }

    fn network(&self) -> Network {
        Network::new(Protector, self.path.borrow().clone(), self.secret.clone())
    }
}

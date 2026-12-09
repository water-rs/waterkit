//! The packet tunnel provider. Network Extension instantiates the class
//! [`export!`](crate::export) defines and calls its start, stop and
//! app-message methods; each becomes a command to a supervisor task, which
//! owns the running tunnel.

use std::sync::Arc;

use block2::RcBlock;
use futures::StreamExt;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2_foundation::{NSData, NSDictionary, NSError, NSLocalizedDescriptionKey, NSString};
use objc2_network_extension::{NEPacketTunnelProvider, NETunnelProviderProtocol};
use tokio::sync::{mpsc, watch};

use super::platform::ApplePlatform;
use super::{CONFIG_KEY, PROFILE_KEY};
use crate::host::{Counters, HostEvent, Report, Shape};
use crate::{Disconnect, VpnStatus};

/// The error domain of the errors the provider reports to the system.
const ERROR_DOMAIN: &str = "dev.waterui.waterkit-vpn";

/// A block the system passed, called from the supervisor's workers.
struct Callback<F: ?Sized>(RcBlock<F>);

// SAFETY: Network Extension's completion handlers may be called from any
// thread, and each is called once, by one task.
#[expect(
    clippy::non_send_fields_in_send_ty,
    reason = "Network Extension's completion handlers may be called from any thread; see SAFETY"
)]
unsafe impl<F: ?Sized> Send for Callback<F> {}

/// The provider object, used from the supervisor's workers.
struct Shared(Retained<NEPacketTunnelProvider>);

// SAFETY: Network Extension calls a provider from any thread; the host only
// applies settings to it, reads its packet flow and cancels it.
#[expect(
    clippy::non_send_fields_in_send_ty,
    reason = "NEPacketTunnelProvider is documented as usable from any thread; see SAFETY"
)]
unsafe impl Send for Shared {}

/// What the system asks the provider.
enum Command {
    Start {
        provider: Shared,
        done: Callback<dyn Fn(*mut NSError)>,
    },
    Stop {
        done: Callback<dyn Fn()>,
    },
    Traffic {
        reply: Callback<dyn Fn(*mut NSData)>,
    },
}

/// The state of the class [`export!`](crate::export) defines: the runtime
/// the tunnel runs on and the supervisor's command queue.
pub struct Provider {
    commands: mpsc::UnboundedSender<Command>,
    _runtime: tokio::runtime::Runtime,
}

impl std::fmt::Debug for Provider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Provider").finish_non_exhaustive()
    }
}

impl Provider {
    /// Starts the supervisor for protocol shape `S`.
    ///
    /// # Panics
    ///
    /// When the process cannot start the tunnel's runtime threads.
    #[must_use]
    pub fn new<S: Shape>() -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("the packet tunnel provider cannot start its runtime");
        let (commands, queue) = mpsc::unbounded_channel();
        runtime.spawn(supervise::<S>(queue));
        Self {
            commands,
            _runtime: runtime,
        }
    }

    fn send(&self, command: Command) {
        if self.commands.send(command).is_err() {
            tracing::error!("the packet tunnel supervisor has stopped");
        }
    }

    /// `startTunnelWithOptions:completionHandler:`.
    pub fn start(
        &self,
        provider: Retained<NEPacketTunnelProvider>,
        done: &block2::DynBlock<dyn Fn(*mut NSError)>,
    ) {
        self.send(Command::Start {
            provider: Shared(provider),
            done: Callback(done.copy()),
        });
    }

    /// `stopTunnelWithReason:completionHandler:`.
    pub fn stop(&self, done: &block2::DynBlock<dyn Fn()>) {
        self.send(Command::Stop {
            done: Callback(done.copy()),
        });
    }

    /// `handleAppMessage:completionHandler:`: any message asks for the
    /// traffic so far, answered as JSON.
    pub fn message(&self, reply: Option<&block2::DynBlock<dyn Fn(*mut NSData)>>) {
        if let Some(reply) = reply {
            self.send(Command::Traffic {
                reply: Callback(reply.copy()),
            });
        }
    }
}

fn ns_error(message: &str) -> Retained<NSError> {
    // SAFETY: the key is Foundation's constant, the value a string.
    unsafe {
        let info = NSDictionary::<NSString, AnyObject>::from_retained_objects(
            &[NSLocalizedDescriptionKey],
            &[Retained::into_super(Retained::into_super(
                NSString::from_str(message),
            ))],
        );
        NSError::errorWithDomain_code_userInfo(&NSString::from_str(ERROR_DOMAIN), 1, Some(&info))
    }
}

fn fail(done: &Callback<dyn Fn(*mut NSError)>, message: &str) {
    let error = ns_error(message);
    done.0.call((Retained::as_ptr(&error).cast_mut(),));
}

/// The profile the app saved with this configuration. Its routing options
/// live in the protocol configuration itself (`includeAllNetworks`,
/// `excludeLocalNetworks`), which the system applies.
struct Saved<C> {
    name: String,
    config: C,
}

fn read_saved<C: serde::de::DeserializeOwned>(
    provider: &NEPacketTunnelProvider,
) -> Result<Saved<C>, String> {
    // SAFETY: a running provider has a protocol configuration.
    let protocol = unsafe { provider.protocolConfiguration() };
    let protocol = protocol
        .downcast::<NETunnelProviderProtocol>()
        .map_err(|_| "the configuration is not a tunnel provider configuration".to_owned())?;
    // SAFETY: a property read.
    let saved = unsafe { protocol.providerConfiguration() }
        .ok_or_else(|| "the configuration carries no provider configuration".to_owned())?;
    let field = |key: &str| {
        saved
            .objectForKey(&NSString::from_str(key))
            .and_then(|value| value.downcast::<NSString>().ok())
            .map(|value| value.to_string())
            .ok_or_else(|| format!("the provider configuration has no `{key}` string"))
    };
    Ok(Saved {
        name: field(PROFILE_KEY)?,
        config: serde_json::from_str(&field(CONFIG_KEY)?)
            .map_err(|error| format!("the saved config does not decode: {error}"))?,
    })
}

async fn supervise<S: Shape>(mut queue: mpsc::UnboundedReceiver<Command>) {
    let counters = Arc::new(Counters::default());
    let (status, _) = watch::channel(VpnStatus::Disconnected(None));
    let mut running: Option<(
        mpsc::UnboundedSender<HostEvent>,
        tokio::task::JoinHandle<()>,
    )> = None;
    while let Some(command) = queue.recv().await {
        match command {
            Command::Start { provider, done } => {
                let (events, events_rx) = mpsc::unbounded_channel();
                let report = Report {
                    status: status.clone(),
                    counters: Arc::clone(&counters),
                };
                let task = tokio::spawn(tunnel::<S>(provider, done, events_rx, report));
                running = Some((events, task));
            }
            Command::Stop { done } => {
                if let Some((events, task)) = running.take() {
                    let _ = events.send(HostEvent::Stop(Disconnect::User));
                    if let Err(error) = task.await {
                        tracing::error!(%error, "the tunnel task failed");
                    }
                }
                done.0.call(());
            }
            Command::Traffic { reply } => {
                let traffic = counters.traffic();
                match serde_json::to_vec(&traffic) {
                    Ok(json) => {
                        let data = NSData::with_bytes(&json);
                        reply.0.call((Retained::as_ptr(&data).cast_mut(),));
                    }
                    Err(error) => {
                        tracing::error!(%error, "encoding the traffic failed");
                        reply.0.call((std::ptr::null_mut(),));
                    }
                }
            }
        }
    }
}

/// The secret the app stored for profile `name` in the App Group's
/// Keychain access group.
async fn read_secret(name: &str) -> Result<Option<String>, String> {
    let group = super::app_group()?;
    match group.get(super::SECRET_SERVICE, name).await {
        Ok(secret) => Ok(Some(secret)),
        Err(waterkit_secret::SecretError::NotFound) => Ok(None),
        Err(error) => Err(format!("reading the profile's secret failed: {error}")),
    }
}

async fn tunnel<S: Shape>(
    provider: Shared,
    done: Callback<dyn Fn(*mut NSError)>,
    stop: mpsc::UnboundedReceiver<HostEvent>,
    report: Report,
) {
    let saved = match read_saved::<S::Config>(&provider.0) {
        Ok(saved) => saved,
        Err(message) => return fail(&done, &message),
    };
    let secret = match read_secret(&saved.name).await {
        Ok(secret) => secret,
        Err(message) => return fail(&done, &message),
    };
    let mut changes = Box::pin(waterkit_system::connectivity_changes());
    let path = match changes.next().await {
        Some(Ok(path)) => path,
        Some(Err(error)) => {
            return fail(&done, &format!("reading the network path failed: {error}"));
        }
        None => return fail(&done, "the network path monitor ended"),
    };
    let (path_tx, path) = watch::channel(path);
    let mut platform = ApplePlatform::new(Retained::clone(&provider.0), path, secret);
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
    let mut status = report.status.subscribe();
    let run = S::run(&saved.config, &mut platform, &mut events, &report);
    tokio::pin!(run);
    let mut pending = Some(done);
    let reason = loop {
        tokio::select! {
            reason = &mut run => break reason,
            update = status.changed(), if pending.is_some() => {
                if update.is_ok()
                    && matches!(*status.borrow_and_update(), VpnStatus::Connected { .. })
                    && let Some(done) = pending.take()
                {
                    done.0.call((std::ptr::null_mut(),));
                }
            }
        }
    };
    report
        .status
        .send_replace(VpnStatus::Disconnected(Some(reason.clone())));
    let message = match &reason {
        Disconnect::Failed(error) => Some(error.to_string()),
        Disconnect::User | Disconnect::Revoked | Disconnect::System => None,
    };
    match (pending, message) {
        (Some(done), message) => fail(
            &done,
            message
                .as_deref()
                .unwrap_or("the tunnel stopped before it connected"),
        ),
        // SAFETY: cancelling ends the tunnel the system started.
        (None, Some(message)) => unsafe {
            provider.0.cancelTunnelWithError(Some(&ns_error(&message)));
        },
        (None, None) => {}
    }
}

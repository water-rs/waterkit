//! The app's side: the profile as a `NETunnelProviderManager` in the
//! system's VPN preferences, started and stopped through its connection.
//!
//! Every request loads the preferences afresh, as Network Extension
//! requires before changing a configuration another process may have
//! changed; the profile's manager is the one whose provider configuration
//! names it. The Objective-C work runs inside the system's completion
//! handlers, so the futures here hold only channels and stay `Send`.

use std::cell::Cell;
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;

use block2::RcBlock;
use futures::channel::oneshot;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObjectProtocol, ProtocolObject};
use objc2_foundation::{
    NSArray, NSBundle, NSData, NSDictionary, NSError, NSNotification, NSNotificationCenter,
    NSOperationQueue, NSString,
};
use objc2_network_extension::{
    NEOnDemandRule, NEOnDemandRuleConnect, NEOnDemandRuleDisconnect, NEOnDemandRuleInterfaceType,
    NETunnelProviderManager, NETunnelProviderProtocol, NETunnelProviderSession, NEVPNConnection,
    NEVPNManager, NEVPNStatus, NEVPNStatusDidChangeNotification,
};
use tokio::sync::watch;
use waterkit_core::{Subscribed, SubscribedSink, subscribed};

use super::{CONFIG_KEY, PROFILE_KEY, SECRET_SERVICE};
use crate::control::{Answer, Request};
use crate::profile::{OnDemandRule, ProfileOptions};
use crate::{Disconnect, Traffic, TunnelError, VpnError, VpnStatus};

/// The provider's bundle identifier under the app's, as `water` packages it.
const PROVIDER_SUFFIX: &str = ".tunnel";

fn platform(context: &str, error: impl std::fmt::Display) -> VpnError {
    VpnError::Platform(format!("{context}: {error}"))
}

fn ns_error_text(error: *mut NSError) -> Option<String> {
    // SAFETY: the system passes null or a valid error.
    unsafe { error.as_ref() }.map(|error| error.localizedDescription().to_string())
}

/// Calls `then` once with what a completion block is first called with.
fn once<T: 'static>(then: impl FnOnce(T) + 'static) -> impl Fn(T) + 'static {
    let then = Cell::new(Some(then));
    move |value| {
        if let Some(then) = then.take() {
            then(value);
        }
    }
}

/// The name the provider configuration of `manager` gives its profile.
fn profile_of(manager: &NEVPNManager) -> Option<String> {
    // SAFETY: property reads.
    let protocol = unsafe { manager.protocolConfiguration() }?;
    let protocol = protocol.downcast::<NETunnelProviderProtocol>().ok()?;
    // SAFETY: a property read.
    let saved = unsafe { protocol.providerConfiguration() }?;
    saved
        .objectForKey(&NSString::from_str(PROFILE_KEY))
        .and_then(|value| value.downcast::<NSString>().ok())
        .map(|value| value.to_string())
}

/// Loads the preferences and calls `then` with profile `name`'s manager,
/// or with the error loading them failed with.
fn with_manager(
    name: String,
    then: impl FnOnce(Result<Option<Retained<NETunnelProviderManager>>, String>) + 'static,
) {
    let then = once(then);
    let block = RcBlock::new(
        move |managers: *mut NSArray<NETunnelProviderManager>, error: *mut NSError| {
            if let Some(error) = ns_error_text(error) {
                return then(Err(error));
            }
            // SAFETY: on success the system passes a valid array, or null
            // when nothing is saved.
            let managers = unsafe { Retained::retain(managers) };
            then(Ok(managers.and_then(|managers| {
                managers
                    .iter()
                    .find(|manager| profile_of(manager).as_deref() == Some(name.as_str()))
            })));
        },
    );
    // SAFETY: the class copies the block and calls it once.
    unsafe { NETunnelProviderManager::loadAllFromPreferencesWithCompletionHandler(&block) };
}

/// When `connection` connected, from its `connectedDate`.
fn connected_since(connection: &NEVPNConnection) -> waterkit_core::Timestamp {
    // SAFETY: a property read.
    let date = unsafe { connection.connectedDate() };
    date.and_then(|date| {
        let seconds = date.timeIntervalSince1970();
        #[expect(clippy::cast_possible_truncation, reason = "dates fit i64 seconds")]
        let whole = seconds.trunc() as i64;
        #[expect(clippy::cast_possible_truncation, reason = "below one second")]
        let nanos = (seconds.fract() * 1e9) as i32;
        waterkit_core::Timestamp::new(whole, nanos).ok()
    })
    .unwrap_or_else(waterkit_core::Timestamp::now)
}

/// What the status thread hears.
enum Message {
    Status(VpnStatus),
    Sink(SubscribedSink<VpnStatus>),
}

/// Reports `connection`'s state to `statuses`, fetching the reason a
/// disconnection carries; `stopping` says the app asked for it.
fn observe(connection: &NEVPNConnection, statuses: &mpsc::Sender<Message>, stopping: &AtomicBool) {
    // SAFETY: a property read.
    let status = match unsafe { connection.status() } {
        NEVPNStatus::Connecting => VpnStatus::Connecting,
        NEVPNStatus::Connected => VpnStatus::Connected {
            since: connected_since(connection),
        },
        NEVPNStatus::Reasserting => VpnStatus::Reconnecting,
        NEVPNStatus::Disconnecting => VpnStatus::Disconnecting,
        NEVPNStatus::Disconnected => {
            let user = stopping.swap(false, Ordering::Relaxed);
            let statuses = statuses.clone();
            let block = RcBlock::new(once(move |error: *mut NSError| {
                let reason = match ns_error_text(error) {
                    Some(error) => Disconnect::Failed(TunnelError::Platform(error)),
                    None if user => Disconnect::User,
                    None => Disconnect::System,
                };
                let _ = statuses.send(Message::Status(VpnStatus::Disconnected(Some(reason))));
            }));
            // SAFETY: the connection copies the block and calls it once.
            unsafe { connection.fetchLastDisconnectErrorWithCompletionHandler(&block) };
            return;
        }
        // `Invalid`: the configuration no longer exists.
        _ => VpnStatus::Disconnected(None),
    };
    let _ = statuses.send(Message::Status(status));
}

/// The status observer's registration with the notification center.
struct Observer(Retained<ProtocolObject<dyn NSObjectProtocol>>);

// SAFETY: the token is only handed back to `NSNotificationCenter`, which
// Foundation documents as thread-safe.
#[expect(
    clippy::non_send_fields_in_send_ty,
    reason = "the token is only passed to the thread-safe notification center; see SAFETY"
)]
unsafe impl Send for Observer {}
// SAFETY: as above.
unsafe impl Sync for Observer {}

impl Drop for Observer {
    fn drop(&mut self) {
        // SAFETY: the token the center returned.
        unsafe {
            NSNotificationCenter::defaultCenter().removeObserver(ProtocolObject::as_ref(&*self.0));
        };
    }
}

/// A connection to the profile's configuration in the system.
#[derive(Debug)]
pub struct Client {
    profile: String,
    latest: watch::Receiver<VpnStatus>,
    statuses: mpsc::Sender<Message>,
    stopping: Arc<AtomicBool>,
    _observer: Observer,
}

impl std::fmt::Debug for Observer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Observer")
    }
}

fn bundle_id() -> Result<String, String> {
    NSBundle::mainBundle()
        .bundleIdentifier()
        .map(|id| id.to_string())
        .ok_or_else(|| "the app bundle has no identifier".to_owned())
}

fn on_demand_rules(rules: &[OnDemandRule]) -> Retained<NSArray<NEOnDemandRule>> {
    let ssids = |ssids: &[String]| {
        let names: Vec<_> = ssids.iter().map(|ssid| NSString::from_str(ssid)).collect();
        NSArray::from_retained_slice(&names)
    };
    let mut converted: Vec<Retained<NEOnDemandRule>> = Vec::new();
    // SAFETY: rules are plain configuration objects.
    unsafe {
        for rule in rules {
            match rule {
                OnDemandRule::Connect => {
                    converted.push(Retained::into_super(NEOnDemandRuleConnect::new()));
                }
                OnDemandRule::ConnectExceptOnWifi(names) => {
                    let skip = NEOnDemandRuleDisconnect::new();
                    skip.setInterfaceTypeMatch(NEOnDemandRuleInterfaceType::WiFi);
                    skip.setSSIDMatch(Some(&ssids(names)));
                    converted.push(Retained::into_super(skip));
                    converted.push(Retained::into_super(NEOnDemandRuleConnect::new()));
                }
                OnDemandRule::DisconnectOnWifi(names) => {
                    let stop = NEOnDemandRuleDisconnect::new();
                    stop.setInterfaceTypeMatch(NEOnDemandRuleInterfaceType::WiFi);
                    stop.setSSIDMatch(Some(&ssids(names)));
                    converted.push(Retained::into_super(stop));
                }
            }
        }
    }
    NSArray::from_retained_slice(&converted)
}

/// Writes profile `name` into `manager`.
fn configure(
    manager: &NETunnelProviderManager,
    name: &str,
    config: &str,
    options: &ProfileOptions,
) -> Result<(), String> {
    let saved = NSDictionary::<NSString, AnyObject>::from_retained_objects(
        &[
            &*NSString::from_str(PROFILE_KEY),
            &*NSString::from_str(CONFIG_KEY),
        ],
        &[
            Retained::into_super(Retained::into_super(NSString::from_str(name))),
            Retained::into_super(Retained::into_super(NSString::from_str(config))),
        ],
    );
    let provider = NSString::from_str(&format!("{}{PROVIDER_SUFFIX}", bundle_id()?));
    // SAFETY: configuration setters on objects this call owns.
    unsafe {
        let protocol = NETunnelProviderProtocol::new();
        protocol.setProviderBundleIdentifier(Some(&provider));
        protocol.setServerAddress(Some(&NSString::from_str(name)));
        protocol.setProviderConfiguration(Some(&saved));
        protocol.setIncludeAllNetworks(options.block_outside_tunnel);
        protocol.setExcludeLocalNetworks(options.allow_lan);
        manager.setProtocolConfiguration(Some(&protocol));
        manager.setLocalizedDescription(Some(&NSString::from_str(name)));
        manager.setEnabled(true);
        manager.setOnDemandRules(Some(&on_demand_rules(&options.on_demand)));
        manager.setOnDemandEnabled(!options.on_demand.is_empty());
    }
    Ok(())
}

/// Saves profile `name` with `config` and `options`, reloads it as Network
/// Extension requires before starting it, and starts it.
fn save_and_start(
    name: String,
    config: String,
    options: ProfileOptions,
    done: impl FnOnce(Result<(), String>) + 'static,
) {
    with_manager(name.clone(), move |found| {
        let manager = match found {
            Ok(Some(manager)) => manager,
            // SAFETY: a fresh manager.
            Ok(None) => unsafe { NETunnelProviderManager::new() },
            Err(error) => return done(Err(format!("loading the VPN preferences failed: {error}"))),
        };
        if let Err(error) = configure(&manager, &name, &config, &options) {
            return done(Err(error));
        }
        let saved = Retained::clone(&manager);
        let on_saved = RcBlock::new(once(move |error: *mut NSError| {
            if let Some(error) = ns_error_text(error) {
                return done(Err(format!("saving the VPN configuration failed: {error}")));
            }
            let started = Retained::clone(&saved);
            let on_loaded = RcBlock::new(once(move |error: *mut NSError| {
                if let Some(error) = ns_error_text(error) {
                    return done(Err(format!(
                        "reloading the VPN configuration failed: {error}"
                    )));
                }
                // SAFETY: the saved and reloaded manager's connection.
                let result = unsafe { started.connection().startVPNTunnelAndReturnError() };
                done(result.map_err(|error| error.localizedDescription().to_string()));
            }));
            // SAFETY: the manager copies the block and calls it once.
            unsafe { saved.loadFromPreferencesWithCompletionHandler(&on_loaded) };
        }));
        // SAFETY: the manager copies the block and calls it once.
        unsafe { manager.saveToPreferencesWithCompletionHandler(Some(&on_saved)) };
    });
}

/// Spawns the thread that owns the subscribers.
fn spawn_status(latest: watch::Sender<VpnStatus>) -> Result<mpsc::Sender<Message>, VpnError> {
    let (statuses, heard) = mpsc::channel();
    std::thread::Builder::new()
        .name("waterkit-vpn status".to_owned())
        .spawn(move || {
            let mut sinks: Vec<SubscribedSink<VpnStatus>> = Vec::new();
            for message in heard {
                match message {
                    Message::Status(status) => {
                        for sink in &sinks {
                            sink.set(status.clone());
                        }
                        latest.send_replace(status);
                    }
                    Message::Sink(sink) => {
                        sink.set(latest.borrow().clone());
                        sinks.push(sink);
                    }
                }
            }
        })
        .map_err(|error| platform("starting the status thread failed", error))?;
    Ok(statuses)
}

impl Client {
    /// Observes profile `name`'s configuration, starting from its current
    /// state; nothing is saved until the first `Connect`.
    pub fn connect(name: &str) -> Result<Self, VpnError> {
        let (latest_tx, latest) = watch::channel(VpnStatus::Disconnected(None));
        let statuses = spawn_status(latest_tx)?;
        let stopping = Arc::new(AtomicBool::new(false));
        let block = RcBlock::new({
            let profile = name.to_owned();
            let statuses = statuses.clone();
            let stopping = Arc::clone(&stopping);
            move |notification: NonNull<NSNotification>| {
                // SAFETY: the center passes a valid notification.
                let notification = unsafe { notification.as_ref() };
                let Some(connection) = notification
                    .object()
                    .and_then(|object| object.downcast::<NEVPNConnection>().ok())
                else {
                    return;
                };
                // SAFETY: a property read.
                let manager = unsafe { connection.manager() };
                if profile_of(&manager).as_deref() == Some(profile.as_str()) {
                    observe(&connection, &statuses, &stopping);
                }
            }
        });
        // SAFETY: the token is removed when the client drops.
        let observer = unsafe {
            NSNotificationCenter::defaultCenter().addObserverForName_object_queue_usingBlock(
                Some(NEVPNStatusDidChangeNotification),
                None,
                Some(&NSOperationQueue::mainQueue()),
                &block,
            )
        };
        with_manager(name.to_owned(), {
            let statuses = statuses.clone();
            let stopping = Arc::clone(&stopping);
            move |found| match found {
                // SAFETY: a property read.
                Ok(Some(manager)) => {
                    observe(&*unsafe { manager.connection() }, &statuses, &stopping);
                }
                Ok(None) => {}
                Err(error) => tracing::warn!(%error, "loading the VPN preferences failed"),
            }
        });
        Ok(Self {
            profile: name.to_owned(),
            latest,
            statuses,
            stopping,
            _observer: Observer(observer),
        })
    }

    /// Waits until the status is connected or disconnected.
    async fn settled(&self) -> Answer {
        let mut latest = self.latest.clone();
        loop {
            let current = latest.borrow_and_update().clone();
            match current {
                VpnStatus::Connected { .. } => return Answer::Done,
                VpnStatus::Disconnected(Some(reason)) => return Answer::Stopped(reason),
                _ => {}
            }
            if latest.changed().await.is_err() {
                return Answer::Stopped(Disconnect::System);
            }
        }
    }

    /// Waits until the status is disconnected.
    async fn stopped(&self) {
        let mut latest = self.latest.clone();
        while !matches!(*latest.borrow_and_update(), VpnStatus::Disconnected(_)) {
            if latest.changed().await.is_err() {
                return;
            }
        }
    }

    async fn store_secret(&self, secret: Option<&str>) -> Result<(), VpnError> {
        let group = super::app_group().map_err(VpnError::HostUnavailable)?;
        match secret {
            Some(secret) => group.set(SECRET_SERVICE, &self.profile, secret).await,
            None => group.delete(SECRET_SERVICE, &self.profile).await,
        }
        .map_err(|error| platform("storing the profile's secret failed", error))
    }

    pub async fn request(&self, request: Request) -> Result<Answer, VpnError> {
        match request {
            Request::Connect {
                config,
                secret,
                options,
            } => {
                self.store_secret(secret.as_deref()).await?;
                let (done, started) = oneshot::channel();
                save_and_start(
                    self.profile.clone(),
                    config.to_string(),
                    options,
                    move |result| {
                        let _ = done.send(result);
                    },
                );
                match started.await {
                    Ok(Ok(())) => Ok(self.settled().await),
                    Ok(Err(error)) => Err(VpnError::Refused(error)),
                    Err(_) => Err(platform("starting the VPN failed", "no answer")),
                }
            }
            Request::Disconnect => {
                let (done, sent) = oneshot::channel();
                let stopping = Arc::clone(&self.stopping);
                with_manager(self.profile.clone(), move |found| {
                    let _ = done.send(found.map(|manager| {
                        manager.is_some_and(|manager| {
                            stopping.store(true, Ordering::Relaxed);
                            // SAFETY: stopping a configuration's connection.
                            unsafe { manager.connection().stopVPNTunnel() };
                            true
                        })
                    }));
                });
                match sent.await {
                    Ok(Ok(true)) => self.stopped().await,
                    Ok(Ok(false)) => {}
                    Ok(Err(error)) => {
                        return Err(platform("loading the VPN preferences failed", error));
                    }
                    Err(_) => return Err(platform("stopping the VPN failed", "no answer")),
                }
                Ok(Answer::Done)
            }
            Request::Traffic => self.traffic().await.map(Answer::Traffic),
        }
    }

    async fn traffic(&self) -> Result<Traffic, VpnError> {
        let (done, answered) = oneshot::channel::<Result<Option<Vec<u8>>, String>>();
        with_manager(self.profile.clone(), move |found| {
            let manager = match found {
                Ok(Some(manager)) => manager,
                Ok(None) => return drop(done.send(Ok(None))),
                Err(error) => return drop(done.send(Err(error))),
            };
            // SAFETY: a property read.
            let Ok(session) = unsafe { manager.connection() }.downcast::<NETunnelProviderSession>()
            else {
                return drop(done.send(Err("not a tunnel provider session".to_owned())));
            };
            let done = std::rc::Rc::new(Cell::new(Some(done)));
            let replied = std::rc::Rc::clone(&done);
            let reply = RcBlock::new(move |data: *mut NSData| {
                // SAFETY: the provider passes null or valid data.
                let bytes = unsafe { data.as_ref() }.map(NSData::to_vec);
                if let Some(done) = replied.take() {
                    let _ = done.send(Ok(bytes));
                }
            });
            let mut error = None;
            // SAFETY: the session copies the block and calls it at most once.
            let sent = unsafe {
                session.sendProviderMessage_returnError_responseHandler(
                    &NSData::new(),
                    Some(&mut error),
                    Some(&reply),
                )
            };
            if !sent && let Some(done) = done.take() {
                let _ = done.send(Err(error.map_or_else(
                    || "the session refused the message".to_owned(),
                    |error| error.localizedDescription().to_string(),
                )));
            }
        });
        match answered.await {
            Ok(Ok(Some(bytes))) => serde_json::from_slice(&bytes)
                .map_err(|error| platform("the provider's traffic does not decode", error)),
            // No saved configuration, or the provider is not running.
            Ok(Ok(None)) | Err(_) => Ok(Traffic::default()),
            Ok(Err(error)) => Err(platform(
                "asking the provider for its traffic failed",
                error,
            )),
        }
    }

    /// Disconnects and removes the configuration and its secret.
    pub async fn remove(&self) -> Result<(), VpnError> {
        self.request(Request::Disconnect).await?;
        let (done, removed) = oneshot::channel();
        with_manager(self.profile.clone(), move |found| {
            let manager = match found {
                Ok(Some(manager)) => manager,
                Ok(None) => return drop(done.send(Ok(()))),
                Err(error) => return drop(done.send(Err(error))),
            };
            let on_removed = RcBlock::new(once(move |error: *mut NSError| {
                let _ = done.send(ns_error_text(error).map_or(Ok(()), Err));
            }));
            // SAFETY: the manager copies the block and calls it once.
            unsafe { manager.removeFromPreferencesWithCompletionHandler(Some(&on_removed)) };
        });
        match removed.await {
            Ok(Ok(())) => self.store_secret(None).await,
            Ok(Err(error)) => Err(platform("removing the VPN configuration failed", error)),
            Err(_) => Err(platform(
                "removing the VPN configuration failed",
                "no answer",
            )),
        }
    }

    /// The status, updated on every change.
    pub fn status(&self) -> Subscribed<VpnStatus> {
        let (status, sink) = subscribed(VpnStatus::Disconnected(None));
        let _ = self.statuses.send(Message::Sink(sink));
        status
    }

    /// The latest status.
    pub fn latest(&self) -> VpnStatus {
        self.latest.borrow().clone()
    }
}

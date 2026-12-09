//! The natives `WaterkitVpnService` calls, which [`export!`](crate::export)
//! emits for the app's protocol: start a tunnel, stop or revoke it, and
//! read its traffic.

use std::sync::Arc;

use futures::StreamExt;
use jni::objects::{Global, JObject, JValue};
use jni::{Env, JavaVM, jni_sig, jni_str};
use tokio::sync::{mpsc, watch};

use super::ServiceRef;
use super::host::AndroidPlatform;
use crate::host::{Counters, HostEvent, Report, Shape};
use crate::{Disconnect, TunnelError, VpnStatus};

/// The Keychain-equivalent service a profile's secret is stored under, its
/// account being the profile's name.
pub const SECRET_SERVICE: &str = "waterkit-vpn";

/// A tunnel the service runs, behind the handle the Kotlin side holds.
pub struct Running {
    runtime: tokio::runtime::Runtime,
    events: mpsc::UnboundedSender<HostEvent>,
    counters: Arc<Counters>,
    task: tokio::task::JoinHandle<()>,
}

/// Calls the service's `publish` with `status` as JSON.
fn publish(vm: &JavaVM, service: &Global<JObject<'static>>, status: &VpnStatus) {
    let json = match serde_json::to_string(status) {
        Ok(json) => json,
        Err(error) => return tracing::error!(%error, "encoding the status failed"),
    };
    let published = vm.attach_current_thread(|env| -> jni::errors::Result<()> {
        let json = env.new_string(&json)?;
        env.call_method(
            &**service,
            jni_str!("publish"),
            jni_sig!("(Ljava/lang/String;)V"),
            &[JValue::Object(&json)],
        )?;
        Ok(())
    });
    if let Err(error) = published {
        tracing::error!(%error, "publishing the status failed");
    }
}

async fn run<S: Shape>(
    vm: JavaVM,
    service: ServiceRef,
    profile: String,
    config: String,
    stop: mpsc::UnboundedReceiver<HostEvent>,
    report: Report,
) {
    let fail = |error: TunnelError| {
        report
            .status
            .send_replace(VpnStatus::Disconnected(Some(Disconnect::Failed(error))));
    };
    let config: S::Config = match serde_json::from_str(&config) {
        Ok(config) => config,
        Err(error) => return fail(TunnelError::Config(error.to_string())),
    };
    let secret = match waterkit_secret::SecretManager::get(SECRET_SERVICE, &profile).await {
        Ok(secret) => Some(secret),
        Err(waterkit_secret::SecretError::NotFound) => None,
        Err(error) => {
            return fail(TunnelError::Platform(format!(
                "reading the profile's secret failed: {error}"
            )));
        }
    };
    let mut changes = Box::pin(waterkit_system::connectivity_changes());
    let path = match changes.next().await {
        Some(Ok(path)) => path,
        Some(Err(error)) => return fail(TunnelError::Platform(error.to_string())),
        None => {
            return fail(TunnelError::Platform(
                "the network path monitor ended".to_owned(),
            ));
        }
    };
    let (path_tx, path) = watch::channel(path);
    let mut platform = AndroidPlatform::new(vm, service, profile, path, secret);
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
    let reason = S::run(&config, &mut platform, &mut events, &report).await;
    report
        .status
        .send_replace(VpnStatus::Disconnected(Some(reason)));
}

fn decode(env: &mut Env<'_>, value: &jni::objects::JString<'_>) -> Option<String> {
    match value.try_to_string(env) {
        Ok(text) => Some(text),
        Err(error) => {
            tracing::error!(%error, "reading a string from the service failed");
            None
        }
    }
}

/// `nativeStart(profile, config, options)`: starts the tunnel for shape
/// `S`, returning its handle, or `0` when it could not start.
pub fn start<S: Shape>(
    env: &mut Env<'_>,
    service: &JObject<'_>,
    profile: &jni::objects::JString<'_>,
    config: &jni::objects::JString<'_>,
) -> i64 {
    let (Some(profile), Some(config)) = (decode(env, profile), decode(env, config)) else {
        return 0;
    };
    let (vm, service) = match (env.get_java_vm(), env.new_global_ref(service)) {
        (Ok(vm), Ok(service)) => (vm, ServiceRef::new(service)),
        (Err(error), _) | (_, Err(error)) => {
            tracing::error!(%error, "retaining the service failed");
            return 0;
        }
    };
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            tracing::error!(%error, "starting the tunnel runtime failed");
            return 0;
        }
    };
    let counters = Arc::new(Counters::default());
    let (status, mut statuses) = watch::channel(VpnStatus::Connecting);
    let (events, stop) = mpsc::unbounded_channel();
    let report = Report {
        status,
        counters: Arc::clone(&counters),
    };
    let publisher = (vm.clone(), service.clone());
    runtime.spawn(async move {
        loop {
            let current = statuses.borrow_and_update().clone();
            publish(&publisher.0, &publisher.1, &current);
            if statuses.changed().await.is_err() {
                return;
            }
        }
    });
    let task = runtime.spawn(run::<S>(vm, service, profile, config, stop, report));
    let running = Box::new(Running {
        runtime,
        events,
        counters,
        task,
    });
    // The Kotlin side holds the pointer as its handle until `stop`.
    Box::into_raw(running) as i64
}

/// The tunnel behind `handle`.
///
/// # Safety
///
/// `handle` is a value [`start`] returned and [`stop`] has not consumed.
unsafe fn running<'a>(handle: i64) -> &'a Running {
    // SAFETY: the caller's contract.
    unsafe { &*(handle as *const Running) }
}

/// `nativeStop(handle)`: stops the tunnel and frees its handle.
///
/// # Safety
///
/// As [`running`]; the handle is not used again.
pub unsafe fn stop(handle: i64) {
    // SAFETY: the caller's contract.
    let running = unsafe { Box::from_raw(handle as *mut Running) };
    let _ = running.events.send(HostEvent::Stop(Disconnect::User));
    let Running { runtime, task, .. } = *running;
    if let Err(error) = runtime.block_on(task) {
        tracing::error!(%error, "the tunnel task failed");
    }
}

/// `nativeRevoke(handle)`: the user gave another app the VPN.
///
/// # Safety
///
/// As [`running`].
pub unsafe fn revoke(handle: i64) {
    // SAFETY: the caller's contract.
    let running = unsafe { running(handle) };
    let _ = running.events.send(HostEvent::Stop(Disconnect::Revoked));
}

/// `nativeTraffic(handle)`: the traffic so far as JSON.
///
/// # Safety
///
/// As [`running`].
pub unsafe fn traffic(handle: i64) -> String {
    // SAFETY: the caller's contract.
    let running = unsafe { running(handle) };
    serde_json::to_string(&running.counters.traffic()).unwrap_or_else(|error| {
        tracing::error!(%error, "encoding the traffic failed");
        "{\"rx\":0,\"tx\":0}".to_owned()
    })
}

//! The service as the host's platform: `VpnService.Builder` through the
//! Kotlin service's `establish`, and the descriptor it returns as the
//! device.

use std::fs::File;
use std::io::{self, Read, Write};
use std::mem::ManuallyDrop;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::Arc;

use jni::objects::{Global, JObject, JObjectArray, JValue};
use jni::{Env, JavaVM, jni_sig, jni_str};
use tokio::io::unix::AsyncFd;
use tokio::sync::watch;
use waterkit_system::ConnectivityInfo;

use super::Protector;
use crate::host::{Device, Platform};
use crate::{AppFilter, Network, TunnelError, TunnelSettings};

/// The interface's descriptor, non-blocking, read and written one packet
/// per call.
#[derive(Clone)]
pub struct TunDevice {
    file: Arc<AsyncFd<File>>,
}

impl std::fmt::Debug for TunDevice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TunDevice").finish_non_exhaustive()
    }
}

impl Device for TunDevice {
    async fn recv(&self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let mut ready = self.file.readable().await?;
            match ready.try_io(|file| (&*file.get_ref()).read(buf)) {
                Ok(result) => return result,
                Err(_would_block) => {}
            }
        }
    }

    async fn send(&self, packet: &[u8]) -> io::Result<()> {
        loop {
            let mut ready = self.file.writable().await?;
            match ready.try_io(|file| (&*file.get_ref()).write(packet)) {
                Ok(result) => return result.map(drop),
                Err(_would_block) => {}
            }
        }
    }
}

fn platform_error(context: &str, error: impl std::fmt::Display) -> TunnelError {
    TunnelError::Platform(format!("{context}: {error}"))
}

fn strings<'local>(
    env: &mut Env<'local>,
    values: &[String],
) -> jni::errors::Result<JObjectArray<'local>> {
    let class = env.find_class(jni_str!("java/lang/String"))?;
    let length = i32::try_from(values.len())
        .map_err(|_| jni::errors::Error::WrongJValueType("int", "length"))?;
    let array = env.new_object_array(length, class, JObject::null())?;
    for (index, value) in values.iter().enumerate() {
        let value = env.new_string(value)?;
        let index = i32::try_from(index)
            .map_err(|_| jni::errors::Error::WrongJValueType("int", "index"))?;
        env.set_object_array_element(&array, index, value)?;
    }
    Ok(array)
}

/// The running service.
pub struct AndroidPlatform {
    vm: JavaVM,
    service: Global<JObject<'static>>,
    session: String,
    device: Option<TunDevice>,
    path: watch::Receiver<ConnectivityInfo>,
    secret: Option<String>,
}

impl AndroidPlatform {
    pub const fn new(
        vm: JavaVM,
        service: Global<JObject<'static>>,
        session: String,
        path: watch::Receiver<ConnectivityInfo>,
        secret: Option<String>,
    ) -> Self {
        Self {
            vm,
            service,
            session,
            device: None,
            path,
            secret,
        }
    }

    /// Calls the service's `establish`, returning the descriptor it detached.
    fn establish_descriptor(&self, settings: &TunnelSettings) -> Result<OwnedFd, TunnelError> {
        let text = |networks: &[ipnet::IpNet]| {
            networks.iter().map(ToString::to_string).collect::<Vec<_>>()
        };
        let addresses = text(settings.addresses());
        let routes = text(settings.routes());
        let excluded = text(settings.excluded_routes());
        let dns = settings.dns_settings();
        let servers: Vec<String> = dns.map_or_else(Vec::new, |dns| {
            dns.servers().iter().map(ToString::to_string).collect()
        });
        let search: Vec<String> = dns.map_or_else(Vec::new, |dns| dns.search().to_vec());
        let (allowed, disallowed) = match settings.app_filter() {
            Some(AppFilter::Only(apps)) => (apps.clone(), Vec::new()),
            Some(AppFilter::Except(apps)) => (Vec::new(), apps.clone()),
            None => (Vec::new(), Vec::new()),
        };
        let proxy = settings.http_proxy_settings();
        let descriptor = self
            .vm
            .attach_current_thread(|env| -> jni::errors::Result<i32> {
                let session = env.new_string(&self.session)?;
                let addresses = strings(env, &addresses)?;
                let routes = strings(env, &routes)?;
                let excluded = strings(env, &excluded)?;
                let servers = strings(env, &servers)?;
                let search = strings(env, &search)?;
                let allowed = strings(env, &allowed)?;
                let disallowed = strings(env, &disallowed)?;
                let proxy_host = match proxy {
                    Some(proxy) => JObject::from(env.new_string(&proxy.host)?),
                    None => JObject::null(),
                };
                env.call_method(
                    &*self.service,
                    jni_str!("establish"),
                    jni_sig!("(Ljava/lang/String;[Ljava/lang/String;[Ljava/lang/String;[Ljava/lang/String;[Ljava/lang/String;[Ljava/lang/String;ILjava/lang/String;I[Ljava/lang/String;[Ljava/lang/String;)I"),
                    &[
                        JValue::Object(&session),
                        JValue::Object(&addresses),
                        JValue::Object(&routes),
                        JValue::Object(&excluded),
                        JValue::Object(&servers),
                        JValue::Object(&search),
                        JValue::Int(settings.mtu_value().map_or(0, i32::from)),
                        JValue::Object(&proxy_host),
                        JValue::Int(proxy.map_or(0, |proxy| i32::from(proxy.port))),
                        JValue::Object(&allowed),
                        JValue::Object(&disallowed),
                    ],
                )?
                .i()
            })
            .map_err(|error| platform_error("VpnService.Builder.establish failed", error))?;
        // SAFETY: `detachFd` hands the descriptor's ownership to the caller.
        Ok(unsafe { OwnedFd::from_raw_fd(descriptor) })
    }
}

impl Platform for AndroidPlatform {
    type Device = TunDevice;

    async fn establish(&mut self, settings: &TunnelSettings) -> Result<TunDevice, TunnelError> {
        let descriptor = self.establish_descriptor(settings)?;
        if let Some(device) = &self.device {
            // In-flight reads and writes keep the descriptor number they
            // hold; the new interface takes its place, and `descriptor`
            // closes when it drops.
            // SAFETY: the number stays owned by the device's file; the
            // `ManuallyDrop` only names it for `dup2` and never closes it.
            let mut current = ManuallyDrop::new(unsafe {
                OwnedFd::from_raw_fd(device.file.get_ref().as_raw_fd())
            });
            rustix::io::dup2(&descriptor, &mut current)
                .map_err(|error| platform_error("replacing the interface descriptor", error))?;
            return Ok(device.clone());
        }
        let flags = rustix::fs::fcntl_getfl(&descriptor)
            .map_err(|error| platform_error("reading the interface flags", error))?;
        rustix::fs::fcntl_setfl(&descriptor, flags | rustix::fs::OFlags::NONBLOCK)
            .map_err(|error| platform_error("making the interface non-blocking", error))?;
        let file = AsyncFd::new(File::from(descriptor))
            .map_err(|error| platform_error("registering the interface", error))?;
        let device = TunDevice {
            file: Arc::new(file),
        };
        self.device = Some(device.clone());
        Ok(device)
    }

    fn network(&self) -> Network {
        Network::new(
            Protector::new(self.vm.clone(), self.service.clone()),
            self.path.borrow().clone(),
            self.secret.clone(),
        )
    }
}

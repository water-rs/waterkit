//! Android: a `VpnService` in the app's process runs the tunnel.

pub mod client;
mod host;
pub mod service;

use std::io;
use std::net::SocketAddr;
use std::os::fd::AsRawFd;
use std::sync::Arc;

use jni::objects::{Global, JObject, JValue};
use jni::{JavaVM, jni_sig, jni_str};
use socket2::Socket;

/// The running `WaterkitVpnService`, held across the tunnel's awaits.
#[derive(Clone)]
pub(crate) struct ServiceRef(Arc<Global<JObject<'static>>>);

// SAFETY: a JNI global reference is valid on every thread. `jni` implements
// `Send` only for `JObject<'static>`, which an async state machine erases to
// a lifetime it cannot prove `'static`.
unsafe impl Send for ServiceRef {}
// SAFETY: as above; the reference is only read.
unsafe impl Sync for ServiceRef {}

impl ServiceRef {
    pub(crate) fn new(service: Global<JObject<'static>>) -> Self {
        Self(Arc::new(service))
    }
}

impl std::ops::Deref for ServiceRef {
    type Target = Global<JObject<'static>>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// Excludes a socket from the tunnel through `VpnService.protect(int)`.
pub(crate) struct Protector {
    vm: JavaVM,
    service: ServiceRef,
}

impl std::fmt::Debug for Protector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Protector").finish_non_exhaustive()
    }
}

impl Protector {
    pub(crate) const fn new(vm: JavaVM, service: ServiceRef) -> Self {
        Self { vm, service }
    }

    pub(crate) fn protect(&self, socket: &Socket, _peer: SocketAddr) -> io::Result<()> {
        let fd = socket.as_raw_fd();
        let protected = self
            .vm
            .attach_current_thread(|env| -> jni::errors::Result<bool> {
                env.call_method(
                    &*self.service,
                    jni_str!("protect"),
                    jni_sig!("(I)Z"),
                    &[JValue::Int(fd)],
                )?
                .z()
            })
            .map_err(io::Error::other)?;
        if protected {
            Ok(())
        } else {
            Err(io::Error::other("VpnService.protect refused the socket"))
        }
    }
}

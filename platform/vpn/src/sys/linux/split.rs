//! Per-app routing. The processes of the apps a filter names move, through
//! systemd, into scopes of one slice, and the firewall routes that slice's
//! traffic (see [`super::firewall::Split`]).
//!
//! systemd owns the cgroup tree, so the service asks it to move a process
//! (`StartTransientUnit` with the process as the scope's member) instead of
//! writing cgroupfs itself; a cgroup below the service's own would also be
//! killed with it. systemd moves no process out of a scope it did not
//! delegate, so a moved process stays in its scope until it exits: after the
//! tunnel ends the firewall table is gone and the scope routes nothing.
//!
//! The kernel's process connector reports every `exec`, so an app is moved
//! when it starts; processes already running are found in `/proc` once the
//! connector listens, so none starts unseen between the two.

use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};

use netlink_sys::{AsyncSocket, AsyncSocketExt, SocketAddr, TokioSocket, protocols};
use tokio::sync::watch;
use zbus::OwnedObjectPath;
use zbus::Variant;

use super::firewall::Split;
use crate::{AppFilter, TunnelError};

/// `CN_IDX_PROC` and `CN_VAL_PROC` (`linux/connector.h`): the process
/// connector's address, which is also its multicast group.
const CN_IDX_PROC: u32 = 1;
const CN_VAL_PROC: u32 = 1;
/// `PROC_CN_MCAST_LISTEN` (`linux/cn_proc.h`).
const PROC_CN_MCAST_LISTEN: u32 = 1;
/// `PROC_EVENT_EXEC` (`linux/cn_proc.h`).
const PROC_EVENT_EXEC: u32 = 2;
/// `NLMSG_DONE` (`linux/netlink.h`), the type a connector message carries.
const NLMSG_DONE: u16 = 3;
/// `sizeof(struct nlmsghdr)` and `sizeof(struct cn_msg)`.
const NLMSG_HEADER: usize = 16;
const CN_MSG_HEADER: usize = 20;
/// Offsets in a `struct proc_event` (`linux/cn_proc.h`): `what` first, then
/// `cpu` and the 8-byte timestamp before the event data, whose exec form
/// starts with `process_pid` and `process_tgid`.
const EVENT_WHAT: usize = 0;
const EXEC_TGID: usize = 20;
/// `ENOBUFS` (`asm-generic/errno.h`): the socket's buffer overflowed.
const ENOBUFS: i32 = 105;

#[zbus::proxy(
    interface = "org.freedesktop.systemd1.Manager",
    default_service = "org.freedesktop.systemd1",
    default_path = "/org/freedesktop/systemd1"
)]
trait Manager {
    #[allow(clippy::type_complexity)]
    fn start_transient_unit(
        &self,
        name: &str,
        mode: &str,
        properties: &[(&str, Variant<'_>)],
        aux: &[(&str, &[(&str, Variant<'_>)])],
    ) -> zbus::Result<OwnedObjectPath>;

    fn get_unit(&self, name: &str) -> zbus::Result<OwnedObjectPath>;
}

#[zbus::proxy(
    interface = "org.freedesktop.systemd1.Slice",
    default_service = "org.freedesktop.systemd1"
)]
trait Slice {
    #[zbus(property)]
    fn control_group(&self) -> zbus::Result<String>;
}

fn split_error(context: &str, error: impl std::fmt::Display) -> TunnelError {
    TunnelError::Platform(format!("per-app routing: {context}: {error}"))
}

/// The apps a filter names, by executable path.
fn apps(filter: &AppFilter) -> HashSet<PathBuf> {
    let (AppFilter::Only(apps) | AppFilter::Except(apps)) = filter;
    apps.iter().map(PathBuf::from).collect()
}

/// Moves the processes of the filter's apps into the split slice for as
/// long as it lives.
#[derive(Debug)]
pub struct Splitter {
    split: Split,
    apps: watch::Sender<HashSet<PathBuf>>,
    watcher: tokio::task::JoinHandle<()>,
}

impl Splitter {
    /// Starts the slice `<unit>.split.slice`, moves the running processes of
    /// the filter's apps into it, and keeps moving them as they start.
    pub async fn start(
        bus: &zbus::Connection,
        unit: &str,
        filter: &AppFilter,
    ) -> Result<Self, TunnelError> {
        let manager = ManagerProxy::new(bus)
            .await
            .map_err(|error| split_error("reaching systemd", error))?;
        let slice = format!("{unit}.split.slice");
        let started = manager.start_transient_unit(&slice, "fail", &[], &[]).await;
        // A slice from an earlier connection is still running: stopping it
        // would kill the processes in it.
        if let Err(error) = started
            && !matches!(&error, zbus::Error::MethodError(name, _, _) if name.as_str() == "org.freedesktop.systemd1.UnitExists")
        {
            return Err(split_error(&format!("starting {slice}"), error));
        }
        let path = manager
            .get_unit(&slice)
            .await
            .map_err(|error| split_error(&format!("finding {slice}"), error))?;
        let cgroup = SliceProxy::builder(bus)
            .path(path)
            .map_err(|error| split_error(&format!("reading {slice}"), error))?
            .build()
            .await
            .map_err(|error| split_error(&format!("reading {slice}"), error))?
            .control_group()
            .await
            .map_err(|error| split_error(&format!("reading {slice}'s cgroup"), error))?;
        let cgroup = cgroup.trim_start_matches('/').to_owned();
        let split = Split {
            level: cgroup.split('/').count(),
            cgroup,
            only: matches!(filter, AppFilter::Only(_)),
        };

        let connector = listen()
            .await
            .map_err(|error| split_error("listening for process starts", error))?;
        let (apps_tx, apps_rx) = watch::channel(apps(filter));
        let mover = Mover {
            manager,
            unit: unit.to_owned(),
            slice,
        };
        mover.sweep(&apps_rx.borrow().clone()).await;
        let watcher = tokio::spawn(mover.follow(connector, apps_rx));
        Ok(Self {
            split,
            apps: apps_tx,
            watcher,
        })
    }

    /// What the firewall matches.
    pub const fn split(&self) -> &Split {
        &self.split
    }

    /// Moves the apps `filter` names from now on. A process moved for an app
    /// the filter no longer names stays in the slice until it exits.
    pub fn retarget(&self, filter: &AppFilter) {
        self.apps.send_replace(apps(filter));
    }
}

impl Drop for Splitter {
    fn drop(&mut self) {
        self.watcher.abort();
    }
}

/// Joins the process connector's multicast group and asks it to report.
async fn listen() -> io::Result<TokioSocket> {
    let mut socket = TokioSocket::new(protocols::NETLINK_CONNECTOR)?;
    socket.socket_mut().bind(&SocketAddr::new(0, CN_IDX_PROC))?;
    let mut message = [0_u8; NLMSG_HEADER + CN_MSG_HEADER + 4];
    let length = u32::try_from(message.len()).map_err(io::Error::other)?;
    message[0..4].copy_from_slice(&length.to_ne_bytes());
    message[4..6].copy_from_slice(&NLMSG_DONE.to_ne_bytes());
    message[12..16].copy_from_slice(&std::process::id().to_ne_bytes());
    let cn = NLMSG_HEADER;
    message[cn..cn + 4].copy_from_slice(&CN_IDX_PROC.to_ne_bytes());
    message[cn + 4..cn + 8].copy_from_slice(&CN_VAL_PROC.to_ne_bytes());
    message[cn + 16..cn + 18].copy_from_slice(&4_u16.to_ne_bytes());
    message[cn + CN_MSG_HEADER..].copy_from_slice(&PROC_CN_MCAST_LISTEN.to_ne_bytes());
    socket.send(&message).await?;
    Ok(socket)
}

/// The thread-group ids of the `exec` events in one connector datagram.
fn exec_events(datagram: &[u8]) -> Vec<u32> {
    let read_u32 = |bytes: &[u8], at: usize| {
        bytes
            .get(at..at + 4)
            .and_then(|field| field.try_into().ok())
            .map(u32::from_ne_bytes)
    };
    let mut tgids = Vec::new();
    let mut rest = datagram;
    while let Some(length) = read_u32(rest, 0) {
        let Ok(length) = usize::try_from(length) else {
            break;
        };
        if length < NLMSG_HEADER || length > rest.len() {
            break;
        }
        let event = NLMSG_HEADER + CN_MSG_HEADER;
        if read_u32(&rest[..length], event + EVENT_WHAT) == Some(PROC_EVENT_EXEC)
            && let Some(tgid) = read_u32(&rest[..length], event + EXEC_TGID)
        {
            tgids.push(tgid);
        }
        // Netlink messages are 4-byte aligned (`NLMSG_ALIGN`).
        rest = rest.get(length.next_multiple_of(4)..).unwrap_or_default();
    }
    tgids
}

/// The executable of process `pid`, `None` once it has exited or for a
/// kernel thread.
fn executable(pid: u32) -> Option<PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/exe")).ok()
}

struct Mover {
    manager: ManagerProxy<'static>,
    unit: String,
    slice: String,
}

impl Mover {
    /// Moves process `tgid` into a scope of the slice when it runs one of
    /// `apps` and is not there yet.
    async fn consider(&self, tgid: u32, apps: &HashSet<PathBuf>) {
        let Some(exe) = executable(tgid) else { return };
        if !apps.contains(&exe) || self.moved(tgid) {
            return;
        }
        let scope = format!("{}.split.{tgid}.scope", self.unit);
        let properties = [
            ("PIDs", Variant::from(vec![tgid])),
            ("Slice", Variant::from(self.slice.as_str())),
        ];
        match self
            .manager
            .start_transient_unit(&scope, "fail", &properties, &[])
            .await
        {
            Ok(_) => {
                tracing::info!(pid = tgid, exe = %exe.display(), "routing an app's process per app")
            }
            Err(error) => {
                tracing::error!(pid = tgid, exe = %exe.display(), %error, "moving an app's process failed")
            }
        }
    }

    /// Whether process `pid` already lives in the slice.
    fn moved(&self, pid: u32) -> bool {
        std::fs::read_to_string(format!("/proc/{pid}/cgroup"))
            .is_ok_and(|cgroup| cgroup.contains(&format!("/{}/", self.slice)))
    }

    /// Considers every running process.
    async fn sweep(&self, apps: &HashSet<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(Path::new("/proc")) else {
            tracing::error!("listing /proc failed; running apps are not routed per app");
            return;
        };
        for entry in entries.flatten() {
            if let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse().ok())
            {
                self.consider(pid, apps).await;
            }
        }
    }

    /// Moves each new process of an app as the connector reports its exec.
    async fn follow(self, mut connector: TokioSocket, mut apps: watch::Receiver<HashSet<PathBuf>>) {
        loop {
            tokio::select! {
                changed = apps.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    let current = apps.borrow_and_update().clone();
                    self.sweep(&current).await;
                }
                received = connector.recv_from_full() => match received {
                    Ok((datagram, _)) => {
                        let current = apps.borrow().clone();
                        for tgid in exec_events(&datagram) {
                            self.consider(tgid, &current).await;
                        }
                    }
                    // The socket's buffer overflowed and events were lost;
                    // the processes they described are in /proc.
                    Err(error) if error.raw_os_error() == Some(ENOBUFS) => {
                        tracing::warn!("process events were dropped; rescanning /proc");
                        let current = apps.borrow().clone();
                        self.sweep(&current).await;
                    }
                    Err(error) => {
                        tracing::error!(%error, "the process connector failed; new app processes are no longer routed per app");
                        return;
                    }
                },
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn connector_message(what: u32, tgid: u32) -> Vec<u8> {
        let mut message = vec![0_u8; NLMSG_HEADER + CN_MSG_HEADER + 24];
        let length = u32::try_from(message.len()).unwrap();
        message[0..4].copy_from_slice(&length.to_ne_bytes());
        let event = NLMSG_HEADER + CN_MSG_HEADER;
        message[event..event + 4].copy_from_slice(&what.to_ne_bytes());
        message[event + EXEC_TGID..event + EXEC_TGID + 4].copy_from_slice(&tgid.to_ne_bytes());
        message
    }

    #[test]
    fn exec_events_are_read_and_others_skipped() {
        let mut datagram = connector_message(PROC_EVENT_EXEC, 4242);
        // `PROC_EVENT_FORK`.
        datagram.extend(connector_message(1, 7));
        datagram.extend(connector_message(PROC_EVENT_EXEC, 99));
        assert_eq!(exec_events(&datagram), vec![4242, 99]);
    }

    #[test]
    fn a_truncated_message_ends_the_datagram() {
        let mut datagram = connector_message(PROC_EVENT_EXEC, 1);
        datagram.truncate(10);
        assert!(exec_events(&datagram).is_empty());
    }
}

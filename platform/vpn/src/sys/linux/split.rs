//! Per-app routing: the BPF program in `bpf/split.bpf.c`, attached at the
//! cgroup2 root, marks the sockets of the apps a filter names as they are
//! created, so the routing policy sends them around the tunnel (or, for
//! `Only`, marks every other app's sockets).

use std::os::unix::fs::MetadataExt;
use std::path::Path;

use aya::maps::HashMap;
use aya::programs::{CgroupAttachMode, CgroupSock};
use aya::{Ebpf, EbpfLoader, Pod};

use super::TUNNEL_BYPASS_MARK;
use crate::{AppFilter, TunnelError};

/// The program clang built from `bpf/split.bpf.c` (see `build.rs`).
static PROGRAM: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/split.bpf.o"));

/// Where the cgroup2 hierarchy is mounted; attaching at its root covers
/// every process.
const CGROUP_ROOT: &str = "/sys/fs/cgroup";

/// `struct app` in the program: an executable by inode number and size.
#[derive(Debug, Clone, Copy)]
#[repr(C)]
struct App {
    ino: u64,
    size: i64,
}

// SAFETY: `App` is `repr(C)` with no padding and no invalid bit patterns.
unsafe impl Pod for App {}

fn split_error(context: &str, error: impl std::fmt::Display) -> TunnelError {
    TunnelError::Platform(format!("per-app routing: {context}: {error}"))
}

/// `error` with each error it was caused by, which aya keeps in `source`
/// (the syscall's errno among them).
fn chain(error: &dyn std::error::Error) -> String {
    use std::fmt::Write;

    let mut text = error.to_string();
    let mut cause = error.source();
    while let Some(next) = cause {
        let _ = write!(text, ": {next}");
        cause = next.source();
    }
    text
}

/// The loaded, attached program; dropping it detaches it.
pub struct Splitter {
    _program: Ebpf,
}

impl std::fmt::Debug for Splitter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Splitter").finish_non_exhaustive()
    }
}

impl Splitter {
    /// Loads the program for `filter` and attaches it.
    ///
    /// # Errors
    ///
    /// [`TunnelError::Config`] when an app the filter names is not an
    /// executable file, [`TunnelError::Platform`] when the kernel refuses
    /// the program.
    pub fn start(filter: &AppFilter) -> Result<Self, TunnelError> {
        let (only, apps) = match filter {
            AppFilter::Only(apps) => (1_u32, apps),
            AppFilter::Except(apps) => (0, apps),
        };
        let mut program = EbpfLoader::new()
            .override_global("ONLY", &only, true)
            .override_global("MARK", &TUNNEL_BYPASS_MARK, true)
            .load(PROGRAM)
            .map_err(|error| split_error("loading the BPF program", chain(&error)))?;
        let mut table: HashMap<_, App, u8> = HashMap::try_from(
            program
                .map_mut("APPS")
                .ok_or_else(|| split_error("the BPF program", "it has no APPS map"))?,
        )
        .map_err(|error| split_error("the BPF program's APPS map", chain(&error)))?;
        for app in apps {
            let metadata = std::fs::metadata(Path::new(app)).map_err(|error| {
                TunnelError::Config(format!("the app {app} cannot be routed per app: {error}"))
            })?;
            let key = App {
                ino: metadata.ino(),
                size: i64::try_from(metadata.size())
                    .map_err(|error| TunnelError::Config(format!("the app {app}: {error}")))?,
            };
            table
                .insert(&key, &1, 0)
                .map_err(|error| split_error(&format!("listing the app {app}"), error))?;
        }
        let split: &mut CgroupSock = program
            .program_mut("split")
            .ok_or_else(|| split_error("the BPF program", "it has no split program"))?
            .try_into()
            .map_err(|error| split_error("the BPF program", error))?;
        split
            .load()
            .map_err(|error| split_error("the kernel refused the BPF program", chain(&error)))?;
        let root = std::fs::File::open(CGROUP_ROOT)
            .map_err(|error| split_error(&format!("opening {CGROUP_ROOT}"), error))?;
        split
            // A link attachment coexists with other programs whatever the
            // mode; `Single` passes no attach flags to `bpf_link_create`.
            .attach(root, CgroupAttachMode::Single)
            .map_err(|error| split_error("attaching the BPF program", chain(&error)))?;
        Ok(Self { _program: program })
    }
}

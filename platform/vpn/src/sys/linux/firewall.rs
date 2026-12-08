//! The nftables table that blocks traffic outside the tunnel and steers apps
//! around it. It is written as nft's own syntax: the JSON interface of the
//! nft releases distributions ship (1.0.2 on Ubuntu 22.04) cannot express a
//! `socket cgroupv2` match.

use std::process::Stdio;

use askama::Template;
use tokio::io::AsyncWriteExt;

use super::TUNNEL_BYPASS_MARK;
use crate::TunnelError;

/// Private and link-local networks `allow_lan` keeps reachable
/// (RFC 1918, RFC 3927, RFC 4193, RFC 4291).
const LAN_V4: &[&str] = &[
    "10.0.0.0/8",
    "172.16.0.0/12",
    "192.168.0.0/16",
    "169.254.0.0/16",
];
const LAN_V6: &[&str] = &["fe80::/10", "fc00::/7"];

/// The networks the kill switch leaves reachable besides the tunnel.
#[derive(Debug, Clone, Copy)]
pub struct Lan {
    v4: &'static [&'static str],
    v6: &'static [&'static str],
}

impl Lan {
    /// The local networks with `allow_lan`, none without.
    pub const fn new(allow_lan: bool) -> Self {
        if allow_lan {
            Self {
                v4: LAN_V4,
                v6: LAN_V6,
            }
        } else {
            Self { v4: &[], v6: &[] }
        }
    }
}

/// Which processes the routing policy steers around the tunnel: those in
/// `cgroup`, or with `only`, every process outside it.
#[derive(Debug, Clone)]
pub struct Split {
    /// The cgroup's path below the cgroup2 root, without a leading slash.
    pub cgroup: String,
    /// The path's depth, which nft needs to resolve it.
    pub level: usize,
    /// Whether the cgroup holds the apps that use the tunnel, rather than
    /// the apps that bypass it.
    pub only: bool,
}

/// The table's contents.
#[derive(Debug, Template)]
#[template(path = "linux/firewall.nft", escape = "none")]
pub struct Rules<'a> {
    /// The TUN device's name.
    pub device: &'a str,
    /// Drop outgoing traffic that neither enters the tunnel nor goes to
    /// these networks.
    pub block: Option<Lan>,
    /// Steer these processes' traffic around the tunnel.
    pub split: Option<&'a Split>,
    /// The mark that routes traffic around the tunnel.
    pub mark: u32,
}

impl<'a> Rules<'a> {
    pub const fn new(device: &'a str, block: Option<Lan>, split: Option<&'a Split>) -> Self {
        Self {
            device,
            block,
            split,
            mark: TUNNEL_BYPASS_MARK,
        }
    }
}

fn nft_error(error: impl std::fmt::Display) -> TunnelError {
    TunnelError::Platform(format!("nftables (the `nft` tool) failed: {error}"))
}

/// Runs `nft -f -` on `script`.
async fn nft(script: &str) -> Result<(), TunnelError> {
    let mut child = tokio::process::Command::new("nft")
        .args(["-f", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(nft_error)?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| nft_error("its standard input was not piped"))?;
    stdin
        .write_all(script.as_bytes())
        .await
        .map_err(nft_error)?;
    drop(stdin);
    let output = child.wait_with_output().await.map_err(nft_error)?;
    if output.status.success() {
        Ok(())
    } else {
        Err(nft_error(String::from_utf8_lossy(&output.stderr).trim()))
    }
}

/// Replaces the table with `rules`.
pub async fn apply(rules: &Rules<'_>) -> Result<(), TunnelError> {
    nft(&rules.render().map_err(nft_error)?).await
}

/// Removes the table.
pub async fn remove() -> Result<(), TunnelError> {
    nft(include_str!("../../../templates/linux/firewall-remove.nft")).await
}

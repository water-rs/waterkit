//! Match domains as Name Resolution Policy Table rules: each sends one
//! namespace's queries to the tunnel's DNS servers. The rules live under the
//! key `Add-DnsClientNrptRule` writes, which the DNS client watches.

use windows::core::GUID;

use crate::{TunnelError, TunnelSettings};

/// The local NRPT key (`Add-DnsClientNrptRule`'s store).
const POLICY_KEY: &str = r"SYSTEM\CurrentControlSet\Services\Dnscache\Parameters\DnsPolicyConfig";

/// `ConfigOptions` for a rule that only names DNS servers
/// (`NRPT_CONFIG_OPTIONS`: 0x8, generic DNS servers).
const GENERIC_DNS_SERVERS: u32 = 0x8;

/// The NRPT rule format version the DNS client reads.
const RULE_VERSION: u32 = 2;

/// The rule the platform installed, named after the adapter.
#[derive(Debug, Default)]
pub struct Nrpt {
    rule: Option<String>,
}

fn registry_error(error: &windows::core::Error) -> TunnelError {
    TunnelError::Platform(format!("writing the NRPT rule failed: {error}"))
}

impl Nrpt {
    /// Replaces the rule with `settings`' match domains, if any.
    pub fn apply(&mut self, adapter: GUID, settings: &TunnelSettings) -> Result<(), TunnelError> {
        self.clear();
        let Some(dns) = settings.dns_settings() else {
            return Ok(());
        };
        if dns.matching().is_empty() {
            return Ok(());
        }
        let name = format!("waterkit-vpn-{adapter:?}");
        // NRPT namespaces carry a leading dot to match the domain's subtree.
        let namespaces: Vec<String> = dns
            .matching()
            .iter()
            .map(|domain| format!(".{}", domain.trim_start_matches('.')))
            .collect();
        let servers = dns
            .servers()
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(";");
        let key = windows_registry::LOCAL_MACHINE
            .create(format!(r"{POLICY_KEY}\{name}"))
            .map_err(|error| registry_error(&error))?;
        let namespaces: Vec<&str> = namespaces.iter().map(String::as_str).collect();
        key.set_u32("Version", RULE_VERSION)
            .and_then(|()| key.set_multi_string("Name", &namespaces))
            .and_then(|()| key.set_string("GenericDNSServers", &servers))
            .and_then(|()| key.set_u32("ConfigOptions", GENERIC_DNS_SERVERS))
            .and_then(|()| key.set_string("IPSECCARestriction", ""))
            .map_err(|error| registry_error(&error))?;
        self.rule = Some(name);
        Ok(())
    }

    /// Removes the rule.
    pub fn clear(&mut self) {
        if let Some(name) = self.rule.take()
            && let Err(error) =
                windows_registry::LOCAL_MACHINE.remove_tree(format!(r"{POLICY_KEY}\{name}"))
        {
            tracing::warn!(%error, "removing the NRPT rule failed");
        }
    }
}

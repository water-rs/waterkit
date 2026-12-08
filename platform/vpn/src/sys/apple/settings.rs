//! `TunnelSettings` as `NEPacketTunnelNetworkSettings`.

use ipnet::IpNet;
use objc2::AllocAnyThread;
use objc2::rc::Retained;
use objc2_foundation::{NSArray, NSNumber, NSString};
use objc2_network_extension::{
    NEDNSSettings, NEIPv4Route, NEIPv4Settings, NEIPv6Route, NEIPv6Settings,
    NEPacketTunnelNetworkSettings,
};

use crate::TunnelSettings;

fn strings(values: impl IntoIterator<Item = String>) -> Retained<NSArray<NSString>> {
    let values: Vec<_> = values
        .into_iter()
        .map(|value| NSString::from_str(&value))
        .collect();
    NSArray::from_retained_slice(&values)
}

fn ipv4_route(network: ipnet::Ipv4Net) -> Retained<NEIPv4Route> {
    if network.prefix_len() == 0 {
        // SAFETY: a class method with no arguments.
        return unsafe { NEIPv4Route::defaultRoute() };
    }
    // SAFETY: both strings are dotted-quad IPv4 addresses.
    unsafe {
        NEIPv4Route::initWithDestinationAddress_subnetMask(
            NEIPv4Route::alloc(),
            &NSString::from_str(&network.network().to_string()),
            &NSString::from_str(&network.netmask().to_string()),
        )
    }
}

fn ipv6_route(network: &ipnet::Ipv6Net) -> Retained<NEIPv6Route> {
    if network.prefix_len() == 0 {
        // SAFETY: a class method with no arguments.
        return unsafe { NEIPv6Route::defaultRoute() };
    }
    // SAFETY: the string is an IPv6 address and the length a prefix length.
    unsafe {
        NEIPv6Route::initWithDestinationAddress_networkPrefixLength(
            NEIPv6Route::alloc(),
            &NSString::from_str(&network.network().to_string()),
            &NSNumber::new_u8(network.prefix_len()),
        )
    }
}

fn split(networks: &[IpNet]) -> (Vec<&ipnet::Ipv4Net>, Vec<&ipnet::Ipv6Net>) {
    let mut v4 = Vec::new();
    let mut v6 = Vec::new();
    for network in networks {
        match network {
            IpNet::V4(network) => v4.push(network),
            IpNet::V6(network) => v6.push(network),
        }
    }
    (v4, v6)
}

/// The network settings the provider applies for `settings`.
pub fn network_settings(settings: &TunnelSettings) -> Retained<NEPacketTunnelNetworkSettings> {
    // SAFETY: the remote address is the tunnel server's address as a string.
    let network = unsafe {
        NEPacketTunnelNetworkSettings::initWithTunnelRemoteAddress(
            NEPacketTunnelNetworkSettings::alloc(),
            &NSString::from_str(&settings.server().to_string()),
        )
    };
    let (addresses_v4, addresses_v6) = split(settings.addresses());
    let (routes_v4, routes_v6) = split(settings.routes());
    let (excluded_v4, excluded_v6) = split(settings.excluded_routes());
    if !addresses_v4.is_empty() {
        let v4 = |items: &[&ipnet::Ipv4Net]| {
            let routes: Vec<_> = items.iter().map(|network| ipv4_route(**network)).collect();
            NSArray::from_retained_slice(&routes)
        };
        // SAFETY: matching arrays of dotted-quad addresses and masks.
        unsafe {
            let ipv4 = NEIPv4Settings::initWithAddresses_subnetMasks(
                NEIPv4Settings::alloc(),
                &strings(addresses_v4.iter().map(|net| net.addr().to_string())),
                &strings(addresses_v4.iter().map(|net| net.netmask().to_string())),
            );
            ipv4.setIncludedRoutes(Some(&v4(&routes_v4)));
            ipv4.setExcludedRoutes(Some(&v4(&excluded_v4)));
            network.setIPv4Settings(Some(&ipv4));
        }
    }
    if !addresses_v6.is_empty() {
        let v6 = |items: &[&ipnet::Ipv6Net]| {
            let routes: Vec<_> = items.iter().map(|network| ipv6_route(network)).collect();
            NSArray::from_retained_slice(&routes)
        };
        let lengths: Vec<_> = addresses_v6
            .iter()
            .map(|net| NSNumber::new_u8(net.prefix_len()))
            .collect();
        // SAFETY: matching arrays of IPv6 addresses and prefix lengths.
        unsafe {
            let ipv6 = NEIPv6Settings::initWithAddresses_networkPrefixLengths(
                NEIPv6Settings::alloc(),
                &strings(addresses_v6.iter().map(|net| net.addr().to_string())),
                &NSArray::from_retained_slice(&lengths),
            );
            ipv6.setIncludedRoutes(Some(&v6(&routes_v6)));
            ipv6.setExcludedRoutes(Some(&v6(&excluded_v6)));
            network.setIPv6Settings(Some(&ipv6));
        }
    }
    if let Some(dns) = settings.dns_settings() {
        // SAFETY: an array of address strings, then arrays of domain names.
        unsafe {
            let resolver = NEDNSSettings::initWithServers(
                NEDNSSettings::alloc(),
                &strings(dns.servers().iter().map(ToString::to_string)),
            );
            resolver.setSearchDomains(Some(&strings(dns.search().iter().cloned())));
            resolver.setMatchDomains(Some(&strings(dns.matching().iter().cloned())));
            network.setDNSSettings(Some(&resolver));
        }
    }
    if let Some(mtu) = settings.mtu_value() {
        // SAFETY: an `NSNumber` holding the MTU.
        unsafe { network.setMTU(Some(&NSNumber::new_u16(mtu))) };
    }
    network
}

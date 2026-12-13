//! Read-only network address status shared by both frontends.
use std::net::IpAddr;

fn local_ips_matching(keep: impl FnMut(&if_addrs::Interface) -> bool) -> Vec<IpAddr> {
    let mut ips: Vec<_> = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter(keep)
        .map(|interface| interface.ip())
        .collect();
    ips.sort_unstable();
    ips.dedup();
    ips
}

/// Enumerate sorted, deduplicated local IPs using frontend-specific filtering.
pub fn local_ips(mut usable: impl FnMut(&IpAddr) -> bool) -> Vec<IpAddr> {
    local_ips_matching(|interface| usable(&interface.ip()))
}

/// Enumerate local addresses for the console display.
pub fn console_ips() -> Vec<IpAddr> {
    local_ips_matching(|interface| !interface.is_loopback() && !interface.is_link_local())
}

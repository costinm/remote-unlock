//! Read-only network address and SSH hint status shared by all frontends.
use std::{collections::BTreeMap, ffi::CStr, net::IpAddr};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InterfaceAddrs {
    pub name: String,
    pub addrs: Vec<IpAddr>,
}

/// Read local system hostname without spawning commands or touching network.
pub fn hostname() -> Option<String> {
    let mut buf = [0u8; 256];
    if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } != 0 {
        return None;
    }
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    let name = std::str::from_utf8(&buf[..end]).ok()?.trim().to_string();
    if name.is_empty() || name.chars().any(char::is_control) {
        return None;
    }
    Some(name)
}

/// Resolve the effective account name from passwd; never trusts `USER`/`LOGNAME`.
pub fn account() -> Option<String> {
    let mut entry = std::mem::MaybeUninit::<libc::passwd>::uninit();
    let mut buffer = vec![0u8; 65536];
    let mut result = std::ptr::null_mut();
    let rc = unsafe {
        libc::getpwuid_r(
            libc::geteuid(),
            entry.as_mut_ptr(),
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            &mut result,
        )
    };
    if rc != 0 || result.is_null() {
        return None;
    }
    let entry = unsafe { entry.assume_init() };
    if entry.pw_name.is_null() {
        return None;
    }
    unsafe { CStr::from_ptr(entry.pw_name) }
        .to_str()
        .ok()
        .map(str::to_owned)
}

pub fn is_ipv6_link_local(ip: &IpAddr) -> bool {
    matches!(ip, IpAddr::V6(v6) if v6.segments()[0] & 0xffc0 == 0xfe80)
}

/// Returns true for non-loopback addresses suitable for lock-screen display,
/// including link-local IPv6 (`fe80::/10`).
pub fn is_display_ip(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            !v4.is_loopback()
                && !v4.is_link_local()
                && !v4.is_unspecified()
                && !v4.is_multicast()
                && !v4.is_broadcast()
        }
        IpAddr::V6(v6) => !v6.is_loopback() && !v6.is_unspecified() && !v6.is_multicast(),
    }
}

pub fn is_routable_ip(ip: &IpAddr) -> bool {
    is_display_ip(ip) && !is_ipv6_link_local(ip)
}

fn ip_rank(ip: &IpAddr) -> u8 {
    match ip {
        IpAddr::V4(_) => 0,
        IpAddr::V6(_) if !is_ipv6_link_local(ip) => 1,
        IpAddr::V6(_) => 2,
    }
}

fn sanitize_iface_name(raw: &str) -> String {
    raw.chars()
        .filter(|&c| c.is_ascii() && (0x21..=0x7e).contains(&(c as u8)))
        .take(32)
        .collect()
}

pub fn group_interface_addrs(raw: Vec<(String, bool, IpAddr)>) -> Vec<InterfaceAddrs> {
    let mut by_iface: BTreeMap<String, Vec<IpAddr>> = BTreeMap::new();
    for (raw_name, is_loopback, ip) in raw {
        if is_loopback || !is_display_ip(&ip) {
            continue;
        }
        let name = sanitize_iface_name(&raw_name);
        if name.is_empty() {
            continue;
        }
        by_iface.entry(name).or_default().push(ip);
    }

    let mut out: Vec<InterfaceAddrs> = by_iface
        .into_iter()
        .map(|(name, mut addrs)| {
            addrs.sort_unstable_by(|a, b| ip_rank(a).cmp(&ip_rank(b)).then_with(|| a.cmp(b)));
            addrs.dedup();
            InterfaceAddrs { name, addrs }
        })
        .collect();

    out.sort_by(|a, b| {
        let a_has_routable = a.addrs.iter().any(is_routable_ip);
        let b_has_routable = b.addrs.iter().any(is_routable_ip);
        b_has_routable
            .cmp(&a_has_routable)
            .then_with(|| a.name.cmp(&b.name))
    });
    out
}

pub fn interface_addrs() -> Vec<InterfaceAddrs> {
    let raw = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .map(|iface| (iface.name.clone(), iface.is_loopback(), iface.ip()))
        .collect();
    group_interface_addrs(raw)
}

pub fn format_interface_lines(ifaces: &[InterfaceAddrs]) -> Vec<String> {
    let mut lines = Vec::new();
    for iface in ifaces {
        for addr in &iface.addrs {
            lines.push(format!("{}: {addr}", iface.name));
        }
    }
    lines
}

pub fn interface_addr_lines() -> Vec<String> {
    format_interface_lines(&interface_addrs())
}

fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn is_plain_user(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with('-')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn is_plain_host(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with('-')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b':'))
}

pub fn ssh_command(user: &str, host: &str) -> Option<String> {
    if user.is_empty()
        || user.chars().any(char::is_control)
        || host.is_empty()
        || host.chars().any(char::is_control)
    {
        return None;
    }
    if is_plain_user(user) && (is_plain_host(host) || host == "<HOST>") {
        return Some(format!("ssh {user}@{host} unlock"));
    }
    if user.starts_with('-') || host.starts_with('-') {
        Some(format!("ssh -l {} -- {} unlock", quote(user), quote(host)))
    } else {
        Some(format!("ssh {} unlock", quote(&format!("{user}@{host}"))))
    }
}

pub fn ssh_unlock_hint() -> String {
    let host = hostname().unwrap_or_else(|| {
        interface_addrs()
            .into_iter()
            .flat_map(|iface| iface.addrs)
            .find(is_routable_ip)
            .map(|ip| ip.to_string())
            .unwrap_or_else(|| "<HOST>".into())
    });
    account()
        .and_then(|user| ssh_command(&user, &host))
        .unwrap_or_else(|| "SSH unlock unavailable: local account unknown".into())
}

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssh_command_formats_clean_user_at_host_and_guards_unusual_inputs() {
        assert_eq!(
            ssh_command("system", "host6").as_deref(),
            Some("ssh system@host6 unlock")
        );
        assert_eq!(
            ssh_command("system", "192.0.2.1").as_deref(),
            Some("ssh system@192.0.2.1 unlock")
        );
        assert_eq!(
            ssh_command("system", "2001:db8::1").as_deref(),
            Some("ssh system@2001:db8::1 unlock")
        );
        assert_eq!(
            ssh_command("system", "<HOST>").as_deref(),
            Some("ssh system@<HOST> unlock")
        );

        let quoted = ssh_command("o'neil", "host6").unwrap();
        assert_eq!(quoted, "ssh 'o'\\''neil@host6' unlock");

        let dash_guarded = ssh_command("-bad", "host6").unwrap();
        assert_eq!(dash_guarded, "ssh -l '-bad' -- 'host6' unlock");

        let dash_host = ssh_command("system", "-host").unwrap();
        assert_eq!(dash_host, "ssh -l 'system' -- '-host' unlock");

        assert!(ssh_command("bad\nname", "host6").is_none());
        assert!(ssh_command("system", "bad\nhost").is_none());
        assert!(ssh_command("", "host6").is_none());
        assert!(ssh_command("system", "").is_none());
    }

    #[test]
    fn display_ip_includes_ipv6_link_local_and_filters_loopback_multicast() {
        for ip in [
            "192.168.1.2",
            "100.64.0.1",
            "2001:db8::1",
            "fd00::1",
            "fe80::1",
        ] {
            assert!(is_display_ip(&ip.parse().unwrap()), "{ip}");
        }
        assert!(is_ipv6_link_local(&"fe80::1".parse().unwrap()));
        assert!(!is_ipv6_link_local(&"2001:db8::1".parse().unwrap()));

        for ip in ["127.0.0.1", "169.254.1.2", "0.0.0.0", "::1", "ff02::1"] {
            assert!(!is_display_ip(&ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn groups_orders_and_formats_interface_addrs() {
        let raw = vec![
            ("lo".into(), true, "127.0.0.1".parse().unwrap()),
            ("lo".into(), true, "::1".parse().unwrap()),
            (
                "tap0".into(),
                false,
                "fe80::acc7:e2ff:fe33:b40".parse().unwrap(),
            ),
            (
                "br-lan".into(),
                false,
                "fe80::2c41:eeff:fe44:bd03".parse().unwrap(),
            ),
            ("br-lan".into(), false, "2600:1700::4".parse().unwrap()),
            ("br-lan".into(), false, "192.168.1.16".parse().unwrap()),
            ("br-lan".into(), false, "192.168.1.16".parse().unwrap()),
            ("wlan0".into(), false, "2600:1700::de65".parse().unwrap()),
            (
                "wlan0".into(),
                false,
                "fe80::7619:f8ff:fe17:de65".parse().unwrap(),
            ),
        ];

        let grouped = group_interface_addrs(raw);
        let lines = format_interface_lines(&grouped);
        assert_eq!(
            lines,
            vec![
                "br-lan: 192.168.1.16",
                "br-lan: 2600:1700::4",
                "br-lan: fe80::2c41:eeff:fe44:bd03",
                "wlan0: 2600:1700::de65",
                "wlan0: fe80::7619:f8ff:fe17:de65",
                "tap0: fe80::acc7:e2ff:fe33:b40",
            ]
        );
    }
}

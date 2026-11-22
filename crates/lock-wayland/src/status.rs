//! Read-only local status. No commands, private key reads or network requests.
use std::{
    ffi::CStr, fs::OpenOptions, io::Read, net::IpAddr, os::unix::fs::OpenOptionsExt, path::Path,
};

const DEFAULT_PUBLIC_KEY: &str = "/etc/ssh/ssh_host_ed25519_key.pub";

pub fn fingerprint(path: Option<&Path>) -> String {
    fingerprint_at(public_key_path(path))
}

fn public_key_path(path: Option<&Path>) -> &Path {
    path.unwrap_or_else(|| Path::new(DEFAULT_PUBLIC_KEY))
}

fn fingerprint_at(path: &Path) -> String {
    let read = || -> Option<String> {
        let mut file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .ok()?;
        let m = file.metadata().ok()?;
        if !m.is_file() || m.len() > 16384 {
            return None;
        }
        let mut text = String::new();
        (&mut file).take(16385).read_to_string(&mut text).ok()?;
        if text.len() > 16384 {
            return None;
        }
        let key = ssh_key::PublicKey::from_openssh(&text).ok()?;
        Some(key.fingerprint(ssh_key::HashAlg::Sha256).to_string())
    };
    format!(
        "SSH fingerprint: {}",
        read().unwrap_or_else(|| "unavailable".into())
    )
}

fn usable(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            !ip.is_loopback()
                && !ip.is_link_local()
                && !ip.is_unspecified()
                && !ip.is_multicast()
                && !ip.is_broadcast()
        }
        IpAddr::V6(ip) => {
            !ip.is_loopback()
                && !ip.is_unspecified()
                && !ip.is_multicast()
                && (ip.segments()[0] & 0xffc0 != 0xfe80)
        }
    }
}

fn account() -> Option<String> {
    let mut entry = std::mem::MaybeUninit::<libc::passwd>::uninit();
    let mut buffer = vec![0u8; 65536];
    let mut result = std::ptr::null_mut();
    // Resolve the effective account, never trust USER/LOGNAME from the environment.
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

fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn command(user: &str, host: &str, runtime: &Path, uid: u32) -> Option<Vec<String>> {
    let runtime = runtime.to_str()?;
    if user.is_empty()
        || user.chars().any(char::is_control)
        || runtime.chars().any(char::is_control)
    {
        return None;
    }
    let mut remote = String::new();
    if runtime != format!("/run/user/{uid}") {
        remote = format!("XDG_RUNTIME_DIR={} ", quote(runtime));
    }
    remote.push_str("~/.nix-profile/bin/lock-wayland unlock");
    // ssh accepts an unbracketed IPv6 literal as its separate destination argument.
    Some(vec![
        format!("ssh -l {} -- {} \\", quote(user), quote(host)),
        format!("  {}", quote(&remote)),
    ])
}

pub fn ssh_hint() -> Vec<String> {
    let mut ips: Vec<_> = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .map(|i| i.ip())
        .filter(usable)
        .collect();
    ips.sort();
    ips.dedup();
    let host = ips
        .first()
        .map(ToString::to_string)
        .unwrap_or_else(|| "<HOST-IP-OR-NAME>".into());
    account()
        .and_then(|user| {
            command(&user, &host, &crate::runtime::path().ok()?, unsafe {
                libc::geteuid()
            })
        })
        .unwrap_or_else(|| vec!["SSH unlock unavailable: local account or runtime unknown".into()])
}

pub fn password_indicator(empty: bool) -> &'static str {
    if empty {
        ""
    } else {
        "********"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn missing_identity_is_not_an_authentication_decision() {
        assert_eq!(
            fingerprint(Some(Path::new("/nonexistent/lock-wayland.pub"))),
            "SSH fingerprint: unavailable"
        );
    }

    #[test]
    fn public_identity_configuration_and_fallback() {
        assert_eq!(public_key_path(None), Path::new(DEFAULT_PUBLIC_KEY));
        let dir = std::env::temp_dir().join(format!("lock-wayland-public-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("mesh-system.pub");
        let public = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA mesh-system\n";
        std::fs::write(&path, public).unwrap();
        assert_eq!(public_key_path(Some(&path)), path);
        let expected = ssh_key::PublicKey::from_openssh(public)
            .unwrap()
            .fingerprint(ssh_key::HashAlg::Sha256)
            .to_string();
        assert_eq!(
            fingerprint(Some(&path)),
            format!("SSH fingerprint: {expected}")
        );
        std::fs::write(&path, "not a public key").unwrap();
        assert_eq!(fingerprint(Some(&path)), "SSH fingerprint: unavailable");
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(DEFAULT_PUBLIC_KEY, &path).unwrap();
        assert_eq!(fingerprint(Some(&path)), "SSH fingerprint: unavailable");
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn hints_use_real_account_safe_literals_and_stable_command() {
        for host in ["192.0.2.1", "2001:db8::1", "<HOST-IP-OR-NAME>"] {
            let lines = command("desktop", host, Path::new("/run/user/1234"), 1234).unwrap();
            assert_eq!(lines[0], format!("ssh -l 'desktop' -- '{host}' \\"));
            assert_eq!(lines[1], "  '~/.nix-profile/bin/lock-wayland unlock'");
        }
        let custom = command("o'neil", "192.0.2.1", Path::new("/private/a'b"), 1234).unwrap();
        assert!(custom[0].contains("'o'\\''neil'"));
        assert!(custom[1].contains("XDG_RUNTIME_DIR="));
        assert!(command("bad\nname", "192.0.2.1", Path::new("/run/user/1234"), 1234).is_none());
    }

    #[test]
    fn excludes_unusable_addresses_and_empty_password_placeholder() {
        for ip in [
            "127.0.0.1",
            "169.254.1.2",
            "0.0.0.0",
            "::1",
            "fe80::1",
            "ff02::1",
        ] {
            assert!(!usable(&ip.parse().unwrap()), "{ip}");
        }
        for ip in ["192.168.1.2", "100.64.0.1", "2001:db8::1", "fd00::1"] {
            assert!(usable(&ip.parse().unwrap()), "{ip}");
        }
        assert_eq!(password_indicator(true), "");
        assert_eq!(password_indicator(false), "********");
    }
}

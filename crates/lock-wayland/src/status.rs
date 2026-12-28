//! Read-only local status. No commands, private key reads or network requests.
use std::{fs::OpenOptions, io::Read, os::unix::fs::OpenOptionsExt, path::Path};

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

pub fn ssh_hint() -> String {
    lock_common::status::ssh_unlock_hint()
}

pub fn ip_lines() -> Vec<String> {
    lock_common::status::interface_addr_lines()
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
        assert_eq!(
            lock_common::status::ssh_command("desktop", "host6").as_deref(),
            Some("ssh desktop@host6 unlock")
        );
        for host in ["192.0.2.1", "2001:db8::1", "<HOST>"] {
            let line = lock_common::status::ssh_command("desktop", host).unwrap();
            assert_eq!(line, format!("ssh desktop@{host} unlock"));
        }
        let custom = lock_common::status::ssh_command("o'neil", "192.0.2.1").unwrap();
        assert!(custom.contains("'o'\\''neil@192.0.2.1'"));
        assert!(lock_common::status::ssh_command("bad\nname", "192.0.2.1").is_none());
    }

    #[test]
    fn excludes_unusable_addresses_and_empty_password_placeholder() {
        for ip in ["127.0.0.1", "169.254.1.2", "0.0.0.0", "::1", "ff02::1"] {
            assert!(
                !lock_common::status::is_display_ip(&ip.parse().unwrap()),
                "{ip}"
            );
        }
        for ip in [
            "192.168.1.2",
            "100.64.0.1",
            "2001:db8::1",
            "fd00::1",
            "fe80::1",
        ] {
            assert!(
                lock_common::status::is_display_ip(&ip.parse().unwrap()),
                "{ip}"
            );
        }
        assert_eq!(password_indicator(true), "");
        assert_eq!(password_indicator(false), "********");
    }
}

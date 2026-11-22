use anyhow::{bail, Context, Result};
use std::{
    fs::OpenOptions,
    io::{Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};
use zeroize::Zeroizing;

pub const MARKER: &[u8] = b"lock-wayland desktop credential v1\n";
const MAX_FILE: u64 = 16384;

pub fn credential_path() -> Result<PathBuf> {
    let base = match std::env::var_os("XDG_CONFIG_HOME") {
        Some(p) if Path::new(&p).is_absolute() => PathBuf::from(p),
        Some(_) => bail!("XDG_CONFIG_HOME must be absolute"),
        None => PathBuf::from(std::env::var_os("HOME").context("HOME is unset")?).join(".config"),
    };
    Ok(base.join("lock-wayland/desktop.age"))
}

pub fn selected(path: &Path, required: bool) -> Result<Option<Vec<u8>>> {
    // lstat, not exists(): a dangling symlink is present and must be refused.
    // All errors other than genuine absence remain fatal.
    match std::fs::symlink_metadata(path) {
        Err(e) if !required && e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => load(path).map(Some),
    }
}

pub fn load(path: &Path) -> Result<Vec<u8>> {
    let mut f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .context("open dedicated desktop credential; run init first")?;
    let m = f.metadata()?;
    if !m.is_file()
        || m.uid() != unsafe { libc::geteuid() }
        || m.mode() & 0o077 != 0
        || m.len() > MAX_FILE
    {
        bail!("credential must be an owned regular file, mode 0600, at most 16 KiB");
    }
    let mut bytes = Vec::new();
    (&mut f).take(MAX_FILE + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_FILE {
        bail!("credential too large");
    }
    let d = age::Decryptor::new(&bytes[..]).context("malformed age credential")?;
    if !d.is_scrypt() {
        bail!("credential must use an age passphrase");
    }
    // Reject unsupported/expensive scrypt envelopes before taking a lock.
    // The payload is binary, so inspect only the ASCII header.
    let header_end = bytes.windows(4).position(|w| w == b"\n---");
    let work = header_end
        .and_then(|n| std::str::from_utf8(&bytes[..n]).ok())
        .and_then(|s| {
            s.lines().find_map(|l| {
                l.strip_prefix("-> scrypt ")
                    .and_then(|v| v.split_whitespace().nth(1))
            })
        })
        .and_then(|s| s.parse::<u8>().ok());
    if !matches!(work, Some(1..=18)) {
        bail!("unsupported scrypt cost (maximum log N = 18)");
    }
    Ok(bytes)
}

pub fn verify(bytes: &[u8], password: Zeroizing<String>) -> bool {
    if password.is_empty() || password.len() > 1024 {
        return false;
    }
    let run = || -> Result<bool> {
        let d = age::Decryptor::new(bytes)?;
        if !d.is_scrypt() {
            return Ok(false);
        }
        let mut identity = age::scrypt::Identity::new(password.to_string().into());
        identity.set_max_work_factor(18);
        let reader = d.decrypt(std::iter::once(&identity as &dyn age::Identity))?;
        let mut plaintext = Zeroizing::new(Vec::new());
        reader
            .take(MARKER.len() as u64 + 1)
            .read_to_end(&mut plaintext)?;
        Ok(plaintext.as_slice() == MARKER)
    };
    run().unwrap_or(false)
}

pub fn initialize(path: &Path) -> Result<()> {
    let password = Zeroizing::new(rpassword::prompt_password("New desktop-only passphrase: ")?);
    let confirmation = Zeroizing::new(rpassword::prompt_password("Repeat passphrase: ")?);
    if password.is_empty() || password.len() > 1024 || *password != *confirmation {
        bail!("passphrases must match, be nonempty and at most 1024 bytes");
    }
    let parent = path.parent().context("no config parent")?;
    std::fs::create_dir_all(parent)?;
    let encrypted = encrypt(&password, MARKER, 18)?;
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(&encrypted)?;
    file.sync_all()?;
    Ok(())
}

fn encrypt(password: &str, payload: &[u8], cost: u8) -> Result<Vec<u8>> {
    let mut recipient = age::scrypt::Recipient::new(password.to_owned().into());
    recipient.set_work_factor(cost);
    let encryptor =
        age::Encryptor::with_recipients(std::iter::once(&recipient as &dyn age::Recipient))?;
    let mut bytes = Vec::new();
    let mut writer = encryptor.wrap_output(&mut bytes)?;
    writer.write_all(payload)?;
    writer.finish()?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    #[test]
    fn unusable_files_rejected_before_lock() {
        let dir = std::env::temp_dir().join(format!("lock-wayland-test-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("desktop.age");
        assert!(load(&path).is_err());
        assert!(selected(&path, false).unwrap().is_none());
        assert!(selected(&path, true).is_err());
        let dangling = dir.join("dangling.age");
        symlink(&path, &dangling).unwrap();
        assert!(selected(&dangling, false).is_err());
        let fixture = encrypt("fixture", MARKER, 10).unwrap();
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .unwrap();
        f.write_all(&fixture).unwrap();
        assert_eq!(load(&path).unwrap(), fixture);
        assert_eq!(selected(&path, false).unwrap().unwrap(), fixture);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(load(&path).is_err());
        assert!(selected(&path, false).is_err());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let link = dir.join("link.age");
        symlink(&path, &link).unwrap();
        assert!(load(&link).is_err());
        std::fs::write(&path, b"malformed").unwrap();
        assert!(load(&path).is_err());
        assert!(selected(&path, false).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn fixtures_fail_closed() {
        let fixture = encrypt("fixture password", MARKER, 10).unwrap();
        assert!(verify(&fixture, Zeroizing::new("fixture password".into())));
        assert!(!verify(&fixture, Zeroizing::new("wrong".into())));
        assert!(!verify(
            b"not age",
            Zeroizing::new("fixture password".into())
        ));
        assert!(!verify(
            &fixture[..fixture.len() - 1],
            Zeroizing::new("fixture password".into())
        ));
        let other = encrypt("fixture password", b"disk recovery is not desktop auth", 10).unwrap();
        assert!(!verify(&other, Zeroizing::new("fixture password".into())));
    }
    #[test]
    fn desktop_secret_is_bounded() {
        let fixture = encrypt("fixture", MARKER, 10).unwrap();
        assert!(!verify(&fixture, Zeroizing::new(String::new())));
        assert!(!verify(&fixture, Zeroizing::new("x".repeat(1025))));
    }
}

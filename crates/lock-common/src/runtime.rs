//! Shared desktop runtime selection; never discover or retry other sessions.
use anyhow::{bail, Result};
use std::{
    ffi::OsStr,
    fs::{File, OpenOptions},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

pub fn resolve(explicit: Option<&OsStr>, uid: u32) -> Result<PathBuf> {
    let path = explicit
        .map(PathBuf::from)
        .unwrap_or_else(|| user_path(uid));
    if !path.is_absolute() {
        bail!("XDG_RUNTIME_DIR must be absolute");
    }
    Ok(path)
}

fn user_path(uid: u32) -> PathBuf {
    PathBuf::from(format!("/run/user/{uid}"))
}

pub(crate) fn canonical() -> PathBuf {
    user_path(unsafe { libc::geteuid() })
}

pub fn path() -> Result<PathBuf> {
    resolve(std::env::var_os("XDG_RUNTIME_DIR").as_deref(), unsafe {
        libc::geteuid()
    })
}

pub fn open(path: &Path) -> Result<File> {
    if !path.is_absolute() {
        bail!("XDG_RUNTIME_DIR must be absolute");
    }
    let dir = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    let m = dir.metadata()?;
    if m.uid() != unsafe { libc::geteuid() } || m.mode() & 0o022 != 0 {
        bail!("runtime directory must be owned by desktop UID and not group/other writable");
    }
    Ok(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_and_explicit_runtime_selection_without_filesystem_access() {
        assert_eq!(resolve(None, 1234).unwrap(), Path::new("/run/user/1234"));
        assert_eq!(
            resolve(Some(OsStr::new("/private/session")), 1234).unwrap(),
            Path::new("/private/session")
        );
        for invalid in ["", "relative/session"] {
            assert!(resolve(Some(OsStr::new(invalid)), 1234).is_err());
        }
    }
}

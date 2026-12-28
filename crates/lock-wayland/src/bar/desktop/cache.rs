//! FVal4 [version, rows, discovery inputs]. Only desktop-cache writes.
use super::{discover, open::Target, roots, ChromeApp, Desktop, Entry, Route};
use anyhow::{ensure, Context, Result};
use bytes::Bytes;
use fval::flat::{Builder, Flat, Val};
use std::{
    fs::{File, OpenOptions},
    io::Write,
    os::{
        fd::AsRawFd,
        unix::{
            ffi::OsStrExt,
            fs::{MetadataExt, OpenOptionsExt},
        },
    },
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

const FILE: &str = "applications.fval";
const MAX_BYTES: usize = 16 * 1024 * 1024;
const TTL: Duration = Duration::from_secs(300);

fn directory(dir: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()))
}

pub fn rebuild(extra: &[PathBuf]) -> Result<()> {
    let dir = lock_common::local::directory(true)?;
    publish(&directory(&dir), &discover(roots(extra)), extra)
}

fn inputs(extra: &[PathBuf]) -> Vec<u8> {
    let mut key = vec![u8::from(super::local_enabled())];
    for path in roots(extra) {
        key.extend_from_slice(path.as_os_str().as_bytes());
        key.push(0);
    }
    key
}

fn publish(dir: &Path, entries: &[Entry], extra: &[PathBuf]) -> Result<()> {
    let mut b = Builder::new_vec();
    b.begin_list()?;
    b.u64(2)?;
    b.begin_list()?;
    let mut budget = MAX_BYTES;
    for entry in entries {
        let app = &entry.app;
        let account = match &app.route {
            Route::Local => "",
            Route::Managed(name) => name.as_str(),
        };
        let chrome = app.chrome.as_ref();
        let fields: [&[u8]; 8] = [
            app.id.as_bytes(),
            app.name.as_bytes(),
            app.path.as_os_str().as_bytes(),
            account.as_bytes(),
            entry.mime.as_bytes(),
            chrome.map_or(&[], |c| c.id.as_bytes()),
            chrome.map_or(&[], |c| c.profile.as_bytes()),
            chrome.and_then(|c| c.icon.as_deref()).unwrap_or_default(),
        ];
        b.begin_list()?;
        for field in fields {
            budget = budget
                .checked_sub(field.len())
                .context("desktop cache too large")?;
            b.bytes(field)?;
        }
        b.bool(entry.visible)?;
        b.end()?;
    }
    b.end()?;
    b.bytes(&inputs(extra))?;
    b.end()?;
    let bytes = b.finish_vec()?;
    ensure!(bytes.len() <= MAX_BYTES, "desktop cache too large");
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(&bytes)?;
    tmp.persist(dir.join(FILE))?;
    Ok(())
}

fn text(value: Val<'_>) -> Result<&str> {
    Ok(std::str::from_utf8(value.as_bytes()?)?)
}

fn decode(
    data: &Bytes,
    target: Option<&Target>,
    extra: Option<&[PathBuf]>,
) -> Result<Vec<Desktop>> {
    let root = Flat::from_bytes(data)?.root();
    ensure!(root.at(0)?.as_u64()? == 2, "unknown desktop cache version");
    if let Some(extra) = extra {
        ensure!(
            root.at(2)?.as_bytes()? == inputs(extra),
            "desktop settings changed"
        );
    }
    let rows = root.at(1)?;
    let count = rows.len()?;
    ensure!(count <= 8192, "too many desktop entries");
    let local = super::local_enabled();
    let mut apps = Vec::new();
    for i in 0..count {
        let row = rows.at(i)?;
        let id = text(row.at(0)?)?;
        let include = match target {
            Some(t) => t.supports(id, text(row.at(4)?)?),
            None => row.at(8)?.as_bool()?,
        };
        if !include {
            continue;
        }
        let account = text(row.at(3)?)?;
        let route = if account.is_empty() {
            if !local {
                continue;
            }
            Route::Local
        } else {
            Route::Managed(account.into())
        };
        let chrome_id = text(row.at(5)?)?;
        let chrome = if chrome_id.is_empty() {
            None
        } else {
            ensure!(
                chrome_id.len() == 32 && chrome_id.is_ascii(),
                "invalid Chrome ID"
            );
            let pixels = row.at(7)?.as_bytes()?;
            ensure!(matches!(pixels.len(), 0 | 4096), "invalid icon size");
            Some(ChromeApp {
                id: chrome_id.into(),
                profile: text(row.at(6)?)?.into(),
                icon: (!pixels.is_empty()).then(|| data.slice_ref(pixels)),
            })
        };
        let path = PathBuf::from(std::ffi::OsStr::from_bytes(row.at(2)?.as_bytes()?));
        ensure!(path.is_absolute(), "invalid desktop path");
        apps.push(Desktop {
            id: id.into(),
            name: text(row.at(1)?)?.into(),
            path,
            route,
            chrome,
        });
    }
    Ok(apps)
}

fn read(
    path: &Path,
    target: Option<&Target>,
    extra: Option<&[PathBuf]>,
) -> Result<(Vec<Desktop>, bool)> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file()
            && meta.uid() == unsafe { libc::geteuid() }
            && meta.mode() & 0o077 == 0
            && meta.len() <= MAX_BYTES as u64,
        "unsafe desktop cache"
    );
    let fresh = meta.modified()?.elapsed().is_ok_and(|age| age < TTL);
    // SAFETY: private same-UID directory. The writer replaces the file by
    // rename and never truncates or writes a published mapping.
    let data = Bytes::from_owner(unsafe { memmap2::Mmap::map(&file)? });
    Ok((decode(&data, target, extra)?, fresh))
}

fn request_refresh() -> Result<()> {
    let helper = std::env::current_exe()?.with_file_name("desktop-cache");
    let status = Command::new(&helper)
        .status()
        .with_context(|| format!("run {}", helper.display()))?;
    ensure!(status.success(), "desktop-cache failed: {status}");
    Ok(())
}

pub fn ensure_cache() -> Result<()> {
    let dir = lock_common::local::directory(true)?;
    if !directory(&dir).join(FILE).try_exists()? {
        request_refresh()?;
    }
    Ok(())
}

pub(super) fn snapshot(target: Option<&Target>) -> Result<Vec<Desktop>> {
    let dir = lock_common::local::directory(false)?;
    Ok(read(&directory(&dir).join(FILE), target, None)?.0)
}

pub(super) fn load(target: Option<&Target>, extra: &[PathBuf]) -> Result<Vec<Desktop>> {
    let dir = lock_common::local::directory(true)?;
    let path = directory(&dir).join(FILE);
    let old = match read(&path, target, Some(extra)) {
        Ok((apps, true)) => return Ok(apps),
        Ok((apps, false)) => Some(apps),
        Err(_) => None,
    };
    if let Err(err) = request_refresh() {
        return old.ok_or(err);
    }
    Ok(read(&path, target, Some(extra))?.0)
}

pub fn apps(target: Option<&Target>, extra: &[PathBuf]) -> Vec<Desktop> {
    load(target, extra).unwrap_or_else(|err| {
        lock_common::log_error!("lock-wayland: {err:#}");
        Vec::new()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replacement_preserves_mapped_icons_and_hides_no_display() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(FILE);
        let mut entry = Entry {
            visible: true,
            mime: "text/plain".into(),
            app: Desktop {
                id: "demo".into(),
                name: "Demo".into(),
                path: "/demo.desktop".into(),
                route: Route::Managed("demo".into()),
                chrome: Some(ChromeApp {
                    id: "a".repeat(32),
                    profile: "Default".into(),
                    icon: Some(Bytes::from(vec![17; 4096])),
                }),
            },
        };
        publish(dir.path(), std::slice::from_ref(&entry), &[])?;
        let (old, fresh) = read(&path, None, Some(&[]))?;
        assert!(read(&path, None, Some(&["/other".into()])).is_err());
        assert!(fresh);
        entry.visible = false;
        publish(dir.path(), std::slice::from_ref(&entry), &[])?;
        assert!(read(&path, None, None)?.0.is_empty());
        assert_eq!(old, [entry.app]);
        assert!(decode(&Bytes::from_static(b"bad"), None, None).is_err());
        Ok(())
    }
}

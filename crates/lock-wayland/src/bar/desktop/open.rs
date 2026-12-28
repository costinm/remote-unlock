//! Resolve a single xdg-open target on the bar's action worker.
use super::{read_entry, roots, Desktop, Route};
use anyhow::{ensure, Context, Result};
use percent_encoding::{percent_decode_str, utf8_percent_encode, NON_ALPHANUMERIC};
use std::{
    env,
    io::Write,
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
};

pub struct Reply(Option<UnixStream>);

impl Reply {
    pub fn new(stream: UnixStream) -> Self {
        Self(Some(stream))
    }

    pub fn finish(mut self, status: u8) {
        self.send(status);
    }

    fn send(&mut self, status: u8) {
        // Tagged response: request id 1, numeric xdg-open exit status.
        if let Some(mut stream) = self.0.take() {
            let _ = stream.write_all(&[0xf4, 3, 1, 6, status, 0xff]);
        }
    }
}

impl Drop for Reply {
    fn drop(&mut self) {
        self.send(4);
    }
}

pub struct Target {
    pub(super) file: Option<String>,
    pub(super) uri: String,
    pub kind: String,
    defaults: Vec<String>,
}

impl Target {
    pub(super) fn browser_arg(&self) -> Option<&str> {
        self.file
            .as_deref()
            .filter(|p| {
                self.kind != "inode/directory"
                    && !self.uri.contains(['?', '#'])
                    && Path::new(p).symlink_metadata().is_ok_and(|m| m.is_file())
            })
            .or_else(|| lock_common::bar::web_url(&self.uri).then_some(&self.uri))
    }

    pub(super) fn parse(raw: String) -> Result<Self> {
        let scheme = lock_common::bar::scheme(&raw).map(str::to_ascii_lowercase);
        let mut suffix = "";
        let path = match scheme.as_deref() {
            None => raw,
            Some("file") => {
                let mut path = &raw[5..];
                if let Some(rest) = path.strip_prefix("//") {
                    let (host, _) = rest.split_once('/').context("missing file URI path")?;
                    ensure!(
                        host.is_empty() || host.eq_ignore_ascii_case("localhost"),
                        "remote file URI"
                    );
                    path = &rest[host.len()..];
                }
                if let Some(i) = path.find(['?', '#']) {
                    (path, suffix) = path.split_at(i);
                }
                percent_decode_str(path).decode_utf8()?.into_owned()
            }
            Some(scheme) => {
                ensure!(
                    scheme.len() <= 64 && raw.len() > scheme.len() + 1,
                    "invalid URI"
                );
                return Ok(Self {
                    uri: raw,
                    file: None,
                    kind: format!("x-scheme-handler/{scheme}"),
                    defaults: vec![],
                });
            }
        };
        ensure!(
            Path::new(&path).is_absolute() && !path.contains('\0'),
            "expected local absolute path"
        );
        let meta = std::fs::metadata(&path)?;
        ensure!(meta.is_dir() || meta.is_file(), "unsupported file type");
        let kind = if meta.is_dir() {
            "inode/directory"
        } else {
            mime_guess::from_path(&path)
                .first_raw()
                .unwrap_or("application/octet-stream")
        };
        const ESCAPE: &percent_encoding::AsciiSet = &NON_ALPHANUMERIC
            .remove(b'/')
            .remove(b'-')
            .remove(b'.')
            .remove(b'_')
            .remove(b'~');
        let uri = format!("file://{}{suffix}", utf8_percent_encode(&path, ESCAPE));
        Ok(Self {
            file: Some(path),
            uri,
            kind: kind.into(),
            defaults: vec![],
        })
    }

    pub(super) fn supports(&self, id: &str, mime: &str) -> bool {
        self.defaults.iter().any(|d| d == id) || mime.split(';').any(|t| t == self.kind)
    }

    pub(super) fn for_app(raw: String, id: &str) -> Result<Self> {
        let mut target = Self::parse(raw)?;
        // The bar already resolved the handler, including mimeapps.list overrides.
        target.defaults.push(id.into());
        Ok(target)
    }
}

fn defaults(kind: &str, extra: &[PathBuf]) -> Vec<String> {
    let mut dirs = Vec::new();
    if let Some(dir) = env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
    {
        dirs.push(dir);
    }
    dirs.extend(env::split_paths(
        &env::var_os("XDG_CONFIG_DIRS").unwrap_or_else(|| "/etc/xdg".into()),
    ));
    dirs.extend(roots(extra));
    let desktop = env::var("XDG_CURRENT_DESKTOP")
        .unwrap_or_default()
        .to_ascii_lowercase();
    let names: Vec<_> = desktop
        .split(':')
        .filter(|s| !s.is_empty() && !s.contains('/'))
        .map(|name| format!("{name}-mimeapps.list"))
        .chain(std::iter::once("mimeapps.list".into()))
        .collect();
    let mut ids = Vec::new();
    for dir in dirs.iter().filter(|d| d.is_absolute()) {
        for name in &names {
            let Ok(text) = read_entry(&dir.join(name)) else {
                continue;
            };
            let mut active = false;
            for line in text.lines().map(str::trim) {
                if line.starts_with('[') {
                    active = line == "[Default Applications]";
                }
                if !active {
                    continue;
                }
                if let Some((key, value)) = line.split_once('=') {
                    if key.trim() == kind {
                        ids.extend(
                            value
                                .split(';')
                                .filter_map(|s| s.trim().strip_suffix(".desktop"))
                                .map(String::from),
                        );
                    }
                }
            }
        }
    }
    ids
}

pub struct Open {
    pub target: Target,
    pub reply: Reply,
}

impl Open {
    pub fn resolve(raw: String, reply: Reply, extra: &[PathBuf]) -> Option<(Self, Vec<Desktop>)> {
        let mut target = match Target::parse(raw) {
            Ok(target) => target,
            Err(err) => {
                let missing = err
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound);
                reply.finish(if missing { 2 } else { 4 });
                return None;
            }
        };
        target.defaults = defaults(&target.kind, extra);
        let mut apps = super::apps(Some(&target), extra);
        if let Some(index) = target
            .defaults
            .iter()
            .find_map(|id| apps.iter().position(|a| a.id == *id))
        {
            apps = vec![apps.swap_remove(index)];
        }
        // Never use an isolated app's desktop Exec or substitute another
        // handler when the configured default cannot receive the target.
        apps.retain(|app| match &app.route {
            Route::Local => read_entry(&app.path)
                .is_ok_and(|text| app.local_command(&text, Some(&target)).is_ok()),
            Route::Managed(_) => app.managed_browser() && target.browser_arg().is_some(),
        });
        if apps.is_empty() {
            reply.finish(3);
            return None;
        }
        Some((Self { target, reply }, apps))
    }

    pub(in crate::bar) fn launch(
        self,
        app: Desktop,
        identity: super::Identity,
    ) -> Result<Option<std::process::Child>> {
        let result = app.launch_with(Some(&self.target), identity);
        self.reply.finish(if result.is_ok() { 0 } else { 4 });
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_uri_keeps_suffix_and_browser_only_takes_regular_paths() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("a#b.html");
        std::fs::write(&path, "")?;
        let uri = format!("file://{}/a%23b.html?q=2#section", dir.path().display());
        let target = Target::parse(uri.clone())?;
        assert_eq!(target.uri, uri);
        assert_eq!(target.file.as_deref(), path.to_str());
        assert!(Target::parse(dir.path().display().to_string())?
            .browser_arg()
            .is_none());
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&path, &link)?;
        assert!(Target::parse(link.display().to_string())?
            .browser_arg()
            .is_none());
        Ok(())
    }
}

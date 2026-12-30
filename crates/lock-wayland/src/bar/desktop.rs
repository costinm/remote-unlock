//! XDG application discovery. Only the local desktop launcher consumes Exec.
pub mod open;
use anyhow::{ensure, Context, Result};
pub(super) mod activation;
mod cache;
pub use cache::{apps, ensure_cache, rebuild};
pub(super) use lock_common::launcher::{route, Identity, Route};
use std::{
    collections::{HashMap, HashSet},
    env, fs,
    io::Read,
    os::unix::{
        fs::{MetadataExt, OpenOptionsExt},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Desktop {
    pub id: String,
    pub name: String,
    path: PathBuf,
    pub route: Route,
    pub chrome: Option<ChromeApp>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChromeApp {
    pub id: String,
    pub profile: String,
    pub icon: Option<bytes::Bytes>,
}

impl ChromeApp {
    fn parse(text: &str, path: &Path, local: bool) -> Result<Option<Self>> {
        let Some(args) = fields(text)
            .get("Exec")
            .and_then(|exec| exec_args(exec, "", "", path).ok())
        else {
            return Ok(None);
        };
        let Some(app) = Self::from_args(&args) else {
            return Ok(None);
        };
        if local
            && !app.profile.is_empty()
            && !args.iter().any(|arg| arg.starts_with("--user-data-dir"))
        {
            if let Some(root) = chrome_root(&args[0]) {
                ensure!(!app.missing(&root), "Chrome app is no longer installed");
            }
        }
        Ok(Some(app))
    }

    fn from_args(args: &[String]) -> Option<Self> {
        let flag = |prefix: &str| args.iter().find_map(|arg| arg.strip_prefix(prefix));
        let id = flag("--app-id=")?;
        if id.len() != 32 || !id.bytes().all(|b| (b'a'..=b'p').contains(&b)) {
            return None;
        }
        let profile = flag("--profile-directory=").unwrap_or("");
        if profile.len() > 64
            || profile.chars().any(char::is_control)
            || profile.contains('/')
            || matches!(profile, "." | "..")
        {
            return None;
        }
        Some(Self {
            id: id.into(),
            profile: profile.into(),
            icon: None,
        })
    }

    fn missing(&self, root: &Path) -> bool {
        let profile = root.join(&self.profile);
        if matches!(profile.try_exists(), Ok(false)) {
            return root.join("Local State").is_file();
        }
        let resources = profile.join("Web Applications/Manifest Resources");
        resources.is_dir()
            && [
                resources.join(&self.id),
                profile.join("Extensions").join(&self.id),
                profile
                    .join("Web Applications")
                    .join(format!("_crx_{}", self.id)),
            ]
            .iter()
            .all(|p| matches!(p.try_exists(), Ok(false)))
    }

    pub fn detail(&self) -> String {
        let profile = if self.profile.is_empty() {
            "Chrome"
        } else {
            &self.profile
        };
        format!("{profile} · {}", &self.id[..6])
    }
}

fn chrome_root(exe: &str) -> Option<PathBuf> {
    let dir = match Path::new(exe).file_name()?.to_str()? {
        "google-chrome" | "google-chrome-stable" => "google-chrome",
        "chromium" | "chromium-browser" => "chromium",
        _ => return None,
    };
    let root = if let Some(data) = env::var_os("CHROME_USER_DATA_DIR") {
        PathBuf::from(data)
    } else {
        env::var_os("CHROME_CONFIG_HOME")
            .or_else(|| env::var_os("XDG_CONFIG_HOME"))
            .map(PathBuf::from)
            .or_else(|| env::var_os("HOME").map(|p| PathBuf::from(p).join(".config")))?
            .join(dir)
    };
    root.is_absolute().then_some(root)
}

// Chrome writes a 32px icon alongside its XDG launchers. Decode only that
// size, in the discovery worker, without walking the icon theme hierarchy.
fn chrome_icon(path: &Path, id: &str) -> Option<bytes::Bytes> {
    let dir = path.parent()?;
    if dir.file_name()? != "applications" {
        return None;
    }
    let path = dir
        .parent()?
        .join("icons/hicolor/32x32/apps")
        .join(format!("{id}.png"));
    icon_png(&path)
}

pub(super) fn chrome_tray_icon() -> Option<bytes::Bytes> {
    let dirs = std::env::var_os("XDG_DATA_DIRS").unwrap_or_default();
    std::env::split_paths(&dirs)
        .chain(["/opt/ui/share".into(), "/usr/share".into()])
        .filter(|dir| dir.is_absolute())
        .find_map(|dir| {
            let path = dir
                .join("icons/hicolor/32x32/apps/google-chrome.png")
                .canonicalize()
                .ok()?;
            icon_png(&path)
        })
}

fn icon_png(path: &Path) -> Option<bytes::Bytes> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > 65536 {
        return None;
    }
    let mut decoder = png::Decoder::new(std::io::BufReader::new(file));
    decoder.set_limits(png::Limits { bytes: 256 * 1024 });
    decoder.set_ignore_text_chunk(true);
    decoder.set_transformations(
        png::Transformations::normalize_to_color8() | png::Transformations::ALPHA,
    );
    let mut reader = decoder.read_info().ok()?;
    if reader.info().size() != (32, 32) {
        return None;
    }
    let mut pixels = [0; 32 * 32 * 4];
    let info = reader.next_frame(&mut pixels).ok()?;
    (info.color_type == png::ColorType::Rgba && info.buffer_size() == pixels.len())
        .then(|| bytes::Bytes::copy_from_slice(&pixels))
}

fn roots(extra: &[PathBuf]) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(home) = env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
    {
        dirs.push(home);
    }
    let data = env::var_os("XDG_DATA_DIRS")
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    dirs.extend(env::split_paths(&data));
    let mut seen = HashSet::new();
    dirs.into_iter()
        .map(|p| p.join("applications"))
        .chain([PathBuf::from("/opt/ui/share/applications")])
        .chain(extra.iter().cloned())
        .filter(|p| p.is_absolute() && seen.insert(p.clone()))
        .collect()
}

fn resolve(name: &str) -> Option<PathBuf> {
    let valid = |p: &PathBuf| {
        use std::os::unix::ffi::OsStrExt;
        p.is_absolute()
            && p.is_file()
            && std::ffi::CString::new(p.as_os_str().as_bytes())
                .is_ok_and(|path| unsafe { libc::access(path.as_ptr(), libc::X_OK) == 0 })
    };
    if name.contains('/') {
        return Some(PathBuf::from(name)).filter(valid);
    }
    env::split_paths(&env::var_os("PATH").unwrap_or_default())
        .chain(env::var_os("START_LABWC_PROFILE_DIR").map(|p| PathBuf::from(p).join("bin")))
        .chain([PathBuf::from("/opt/ui/bin")])
        .map(|p| p.join(name))
        .find(valid)
}

fn fields(text: &str) -> HashMap<&str, &str> {
    let mut fields = HashMap::new();
    let mut main = false;
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            if main {
                break;
            }
            main = line == "[Desktop Entry]";
        } else if main && !line.starts_with('#') {
            if let Some((key, value)) = line.split_once('=') {
                fields.insert(key.trim(), value.trim());
            }
        }
    }
    fields
}

fn entry_label(fields: &HashMap<&str, &str>, desktops: &str, locale: &str) -> Option<String> {
    let get = |key: &str| fields.get(key).copied().unwrap_or("");
    let applies = |list: &str| {
        list.split(';')
            .any(|s| !s.is_empty() && desktops.split(':').any(|d| d == s))
    };
    if get("Type") != "Application"
        || get("Hidden") == "true"
        || get("Exec").is_empty()
        || (!get("TryExec").is_empty() && resolve(get("TryExec")).is_none())
        || (!get("OnlyShowIn").is_empty() && !applies(get("OnlyShowIn")))
        || applies(get("NotShowIn"))
    {
        return None;
    }
    let lang = locale.split('.').next().unwrap_or_default();
    let name = [lang, lang.split('_').next().unwrap_or_default()]
        .iter()
        .map(|l| get(&format!("Name[{l}]")))
        .find(|s| !s.is_empty())
        .unwrap_or_else(|| get("Name"));
    let name = unescape(name).ok()?;
    (!name.is_empty() && !name.chars().any(char::is_control))
        .then(|| name.chars().take(96).collect())
}

fn read_entry(path: &Path) -> Result<String> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)?;
    let meta = file.metadata()?;
    let uid = unsafe { libc::geteuid() };
    // Accept umask 0002 in private user trees, without trusting a shared
    // group's ability to supply executable command lines.
    let private = || {
        use std::os::fd::AsRawFd;
        meta.uid() == uid
            && meta.nlink() == 1
            && fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd())).is_ok_and(|p| {
                p.ancestors().skip(1).any(|dir| {
                    dir.metadata()
                        .is_ok_and(|m| m.uid() == uid && m.mode() & 0o077 == 0)
                })
            })
    };
    ensure!(
        meta.is_file()
            && (meta.uid() == 0 || meta.uid() == uid)
            && meta.mode() & 0o002 == 0
            && (meta.mode() & 0o020 == 0 || private()),
        "unsafe desktop file"
    );
    let mut text = String::new();
    file.take(256 * 1024 + 1).read_to_string(&mut text)?;
    ensure!(text.len() <= 256 * 1024, "oversized desktop file");
    Ok(text)
}

struct Entry {
    app: Desktop,
    visible: bool,
    mime: String,
}

fn local_enabled() -> bool {
    env::var_os("LOCK_WAYLAND_LOCAL_APPS").as_deref() != Some("0".as_ref())
}

fn discover(dirs: Vec<PathBuf>) -> Vec<Entry> {
    let locale = ["LC_ALL", "LC_MESSAGES", "LANG"]
        .iter()
        .find_map(|k| env::var(k).ok().filter(|s| !s.is_empty()))
        .unwrap_or_default();
    scan(
        dirs,
        &env::var("XDG_CURRENT_DESKTOP").unwrap_or_default(),
        &locale,
        local_enabled(),
    )
}

fn scan(roots: Vec<PathBuf>, desktops: &str, locale: &str, local: bool) -> Vec<Entry> {
    let mut seen = HashSet::new();
    let mut apps = Vec::new();
    let mut pending: Vec<_> = roots
        .into_iter()
        .rev()
        .map(|p| (p, String::new(), 0))
        .collect();
    let mut budget = 8192;
    let mut icons = 128;
    while let Some((dir, prefix, depth)) = pending.pop() {
        let Ok(entries) = dir.read_dir() else {
            continue;
        };
        for entry in entries.flatten() {
            if budget == 0 {
                break;
            }
            budget -= 1;
            let Ok(file) = entry.file_name().into_string() else {
                continue;
            };
            if file.starts_with('.') || file.chars().any(char::is_control) {
                continue;
            }
            let path = entry.path();
            if depth < 5 && entry.file_type().is_ok_and(|t| t.is_dir()) {
                pending.push((path, format!("{prefix}{file}-"), depth + 1));
                continue;
            }
            let Some(stem) = file.strip_suffix(".desktop") else {
                continue;
            };
            let id = format!("{prefix}{stem}");
            if seen.contains(&id) {
                continue;
            }
            let Ok(text) = read_entry(&path) else {
                continue;
            };
            let keys = fields(&text);
            // Only a readable override can intentionally mask lower copies.
            if keys.get("Hidden") == Some(&"true") {
                seen.insert(id);
                continue;
            }
            let Some(name) = entry_label(&keys, desktops, locale) else {
                continue;
            };
            seen.insert(id.clone());
            let Some(route) = route(&id, Path::new("/home"), unsafe { libc::geteuid() }) else {
                continue;
            };
            if local || route != Route::Local {
                let mut chrome = if id.starts_with("chrome-") {
                    let Ok(app) = ChromeApp::parse(&text, &path, route == Route::Local) else {
                        continue;
                    };
                    app
                } else {
                    None
                };
                if let Some(app) = &mut chrome {
                    if icons > 0 {
                        icons -= 1;
                        app.icon = chrome_icon(&path, &id);
                    }
                }
                let mime = keys.get("MimeType").copied().unwrap_or("");
                apps.push(Entry {
                    visible: keys.get("NoDisplay") != Some(&"true"),
                    mime: if mime.len() <= 8192 {
                        mime.into()
                    } else {
                        String::new()
                    },
                    app: Desktop {
                        chrome,
                        id,
                        name,
                        path,
                        route,
                    },
                });
            }
        }
    }
    apps.sort_by_cached_key(|a| (a.app.name.to_lowercase(), a.app.id.clone()));
    apps
}

// Desktop string escapes are decoded before Exec argument quoting.
fn unescape(value: &str) -> Result<String> {
    let mut result = String::new();
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        result.push(if c == '\\' {
            match chars.next() {
                Some('s') => ' ',
                Some('n') => '\n',
                Some('t') => '\t',
                Some('r') => '\r',
                Some('\\') => '\\',
                _ => anyhow::bail!("invalid desktop string escape"),
            }
        } else {
            c
        });
    }
    Ok(result)
}

fn exec_args(exec: &str, name: &str, icon: &str, path: &Path) -> Result<Vec<String>> {
    expand(exec, name, icon, path, None)
}

fn expand(
    exec: &str,
    name: &str,
    icon: &str,
    path: &Path,
    target: Option<&open::Target>,
) -> Result<Vec<String>> {
    let exec = unescape(exec)?;
    let mut chars = exec.chars().peekable();
    let mut args = Vec::new();
    let mut used = false;
    while chars.peek().is_some() {
        if chars.next_if(|c| c.is_ascii_whitespace()).is_some() {
            continue;
        }
        let mut quoted = false;
        let mut arg = String::new();
        while let Some(c) = chars.next() {
            match c {
                '"' => quoted = !quoted,
                c if !quoted && c.is_ascii_whitespace() => break,
                '\\' if quoted => {
                    let escaped = chars.next().context("incomplete quoted escape")?;
                    ensure!(
                        matches!(escaped, '"' | '\\' | '$' | '`'),
                        "invalid quoted escape"
                    );
                    arg.push(escaped);
                }
                _ => arg.push(c),
            }
        }
        ensure!(!quoted, "unterminated quote in desktop Exec");
        if args.is_empty() {
            ensure!(
                !arg.is_empty() && !arg.contains('='),
                "invalid desktop executable"
            );
        } else {
            match arg.as_str() {
                "%f" | "%F" | "%u" | "%U" => {
                    if let Some(target) = target {
                        ensure!(!used, "multiple desktop target fields");
                        used = true;
                        args.push(if matches!(arg.as_str(), "%f" | "%F") {
                            target
                                .file
                                .clone()
                                .context("handler requires a local file")?
                        } else {
                            target.uri.clone()
                        });
                    }
                    continue;
                }
                "%d" | "%D" | "%n" | "%N" | "%v" | "%m" => continue,
                "%i" => {
                    if !icon.is_empty() {
                        args.extend(["--icon".to_owned(), unescape(icon)?]);
                    }
                    continue;
                }
                "%c" => {
                    args.push(name.into());
                    continue;
                }
                "%k" => {
                    args.push(path.to_string_lossy().into_owned());
                    continue;
                }
                _ => {}
            }
        }
        let mut expanded = String::new();
        let mut rest = arg.as_str();
        while let Some((prefix, tail)) = rest.split_once('%') {
            expanded.push_str(prefix);
            rest = tail;
            match tail.as_bytes().first() {
                Some(b'%') => expanded.push('%'),
                _ if arg.contains("://")
                    && tail
                        .as_bytes()
                        .get(..2)
                        .is_some_and(|s| s.iter().all(u8::is_ascii_hexdigit)) =>
                {
                    expanded.push('%');
                    continue;
                }
                Some(b'u' | b'f') if !args.is_empty() => {
                    if let Some(t) = target {
                        ensure!(!used, "multiple desktop target fields");
                        used = true;
                        expanded.push_str(if tail.starts_with('u') {
                            &t.uri
                        } else {
                            t.file.as_deref().context("handler requires a local file")?
                        });
                    }
                }
                _ if arg.contains("://")
                    && !tail.starts_with(|c: char| c.is_ascii_alphabetic()) =>
                {
                    expanded.push('%');
                    continue;
                }
                _ => anyhow::bail!("unsupported field code in desktop Exec"),
            }
            rest = &tail[1..];
        }
        expanded.push_str(rest);
        args.push(expanded);
    }
    ensure!(!args.is_empty(), "empty desktop Exec");
    if target.is_some() {
        ensure!(used, "desktop handler lacks a target field");
        ensure!(
            !matches!(
                Path::new(&args[0]).file_name().and_then(|s| s.to_str()),
                Some("xdg-open" | "barctl")
            ),
            "recursive open handler"
        );
    }
    Ok(args)
}

impl Desktop {
    #[cfg(test)]
    pub(super) fn fixture(id: &str) -> Self {
        Self {
            id: id.into(),
            name: id.into(),
            path: PathBuf::new(),
            route: Route::Local,
            chrome: None,
        }
    }

    fn managed_browser(&self) -> bool {
        matches!(&self.route, Route::Managed(account) if account == "browser")
            && matches!(self.id.as_str(), "google-chrome" | "com.google.Chrome")
    }

    pub(super) fn launch_with(
        &self,
        target: Option<&open::Target>,
        identity: Identity,
    ) -> Result<Option<Child>> {
        ensure!(
            route(&self.id, Path::new("/home"), unsafe { libc::geteuid() }).as_ref()
                == Some(&self.route),
            "app identity changed; reopen Apps"
        );
        match &self.route {
            Route::Local => {
                match identity {
                    Identity::User => {
                        ensure!(
                            target.is_none(),
                            "USER template does not accept open targets"
                        );
                        mesh_bus::handoff::data_uid().context("shared data account disabled")?;
                        lock_common::launcher::validate_compartment(&self.id)?;
                        return activation::isolated(&format!("user-app-{}", self.id), Some(&[]))
                            .map(|_| None);
                    }
                    Identity::Compartment(name) => {
                        return activation::compartment(self, target, &name).map(|_| None)
                    }
                    Identity::Session => {
                        if let Some(path) = activation::endpoint()? {
                            return activation::launch(&path, &self.id, target).map(|_| None);
                        }
                    }
                    Identity::System => {}
                }
                let text = read_entry(&self.path)?;
                let mut command = self
                    .local_command(&text, target)
                    .with_context(|| format!("prepare {}", self.path.display()))?;
                // SAFETY: only async-signal-safe operations between fork and exec.
                unsafe {
                    command.pre_exec(|| {
                        if libc::setsid() == -1 {
                            return Err(std::io::Error::last_os_error());
                        }
                        Ok(())
                    });
                }
                let child = command
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .with_context(|| format!("start {}", self.name))?;
                Ok(Some(child))
            }
            Route::Managed(account) => {
                ensure!(identity == Identity::Session, "fixed app identity");
                // Only named, peer-authorized templates can cross identities.
                let chrome = self.managed_browser();
                ensure!(
                    chrome || target.is_none(),
                    "unsupported managed open target"
                );
                if chrome {
                    let frame = target
                        .map(|t| {
                            lock_common::bar::open_frame(
                                t.browser_arg().context("unsupported browser target")?,
                            )
                        })
                        .transpose()?;
                    return activation::isolated(
                        "chrome-browser",
                        Some(frame.as_deref().unwrap_or_default()),
                    )
                    .map(|_| None);
                }
                activation::isolated(&format!("desktop-{account}"), None)?;
                Ok(None)
            }
        }
    }

    fn local_command(&self, text: &str, target: Option<&open::Target>) -> Result<Command> {
        let fields = fields(text);
        let get = |key: &str| fields.get(key).copied().unwrap_or("");
        let args = expand(get("Exec"), &self.name, get("Icon"), &self.path, target)?;
        let exe = resolve(&args[0])
            .or_else(|| {
                if args[0] == "/opt/google/chrome/google-chrome"
                    && self.chrome.is_some()
                    && matches!(Path::new(&args[0]).try_exists(), Ok(false))
                {
                    resolve("/opt/ui/bin/google-chrome")
                } else {
                    None
                }
            })
            .with_context(|| format!("cannot find executable {}", args[0]))?;
        let mut command = match get("Terminal") {
            "" | "false" => Command::new(exe),
            "true" => {
                let mut terminal =
                    Command::new(resolve("foot").context("Terminal=true requires foot")?);
                terminal.arg("--").arg(exe);
                terminal
            }
            _ => anyhow::bail!("invalid Terminal value"),
        };
        let cwd = unescape(get("Path"))?;
        if !cwd.is_empty() {
            ensure!(
                Path::new(&cwd).is_absolute(),
                "desktop Path must be absolute"
            );
            command.current_dir(cwd);
        }
        command.args(&args[1..]);
        Ok(command)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn label(text: &str, desktops: &str, locale: &str) -> Option<String> {
        let keys = fields(text);
        if keys.get("NoDisplay") == Some(&"true") {
            return None;
        }
        entry_label(&keys, desktops, locale)
    }

    #[test]
    fn chrome_checks_only_known_profiles_and_preserves_extensions() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let args = exec_args(
            r#"google-chrome-stable "--profile-directory=Profile 1" --app-id=abcdefghijklmnopabcdefghijklmnop"#,
            "",
            "",
            root,
        )?;
        let app = ChromeApp::from_args(&args).unwrap();
        assert_eq!(app.detail(), "Profile 1 · abcdef");
        assert!(!app.missing(root));
        fs::write(root.join("Local State"), "")?;
        assert!(app.missing(root));
        let profile = root.join("Profile 1");
        fs::create_dir(&profile)?;
        assert!(!app.missing(root));
        let resources = profile.join("Web Applications/Manifest Resources");
        fs::create_dir_all(&resources)?;
        assert!(app.missing(root));
        fs::create_dir(resources.join(&app.id))?;
        assert!(!app.missing(root));
        fs::remove_dir(resources.join(&app.id))?;
        fs::create_dir_all(profile.join("Extensions").join(&app.id))?;
        assert!(!app.missing(root));
        Ok(())
    }

    #[test]
    fn chrome_icons_are_bounded_rgba() -> Result<()> {
        let root = tempfile::tempdir()?;
        let dir = root.path().join("icons/hicolor/32x32/apps");
        fs::create_dir_all(&dir)?;
        let desktop = root.path().join("applications/demo.desktop");
        for size in [32, 64] {
            let file = fs::File::create(dir.join("demo.png"))?;
            let mut encoder = png::Encoder::new(file, size, size);
            encoder.set_color(png::ColorType::Rgba);
            let mut writer = encoder.write_header()?;
            writer.write_image_data(&vec![128; (size * size * 4) as usize])?;
            writer.finish()?;
            assert_eq!(chrome_icon(&desktop, "demo").is_some(), size == 32);
        }
        Ok(())
    }

    #[test]
    fn local_exec_uses_the_main_entry() {
        for name in ["footclient", "wpa_gui", "foot"] {
            let text = format!(
                "[Desktop Entry]\nExec={name}\nTerminal=false\n[Desktop Action Other]\nExec=other"
            );
            assert_eq!(
                exec_args(fields(&text)["Exec"], name, "", Path::new("/app.desktop")).unwrap(),
                [name]
            );
        }
    }

    #[test]
    fn uri_fields_and_percent_encoded_literals_are_not_reparsed() -> Result<()> {
        assert_eq!(
            exec_args("app --file=%fA", "", "", Path::new("/demo"))?,
            ["app", "--file=A"]
        );
        let url = "https://example.org/a%20b#%ff";
        let target = open::Target::parse(url.into())?;
        let args = expand(
            "app --uri=%u https://example.org/%20%ff?discount=30%",
            "",
            "",
            Path::new("/demo"),
            Some(&target),
        )?;
        assert_eq!(args[1], format!("--uri={url}"));
        assert_eq!(args[2], "https://example.org/%20%ff?discount=30%");
        assert_eq!(
            label(
                "[Desktop Entry]\nType=Application\nName=My\\sApp\nExec=app",
                "",
                ""
            ),
            Some("My App".into())
        );
        Ok(())
    }

    #[test]
    fn unsafe_override_does_not_hide_readable_entry() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let user = tempfile::tempdir()?;
        let system = tempfile::tempdir()?;
        for dir in [&user, &system] {
            fs::write(
                dir.path().join("test.desktop"),
                "[Desktop Entry]\nType=Application\nName=Demo\nExec=app",
            )?;
        }
        fs::set_permissions(
            user.path().join("test.desktop"),
            fs::Permissions::from_mode(0o666),
        )?;
        let apps = scan(vec![user.path().into(), system.path().into()], "", "", true);
        assert_eq!(apps.len(), 1);
        assert_eq!(apps[0].app.path, system.path().join("test.desktop"));
        Ok(())
    }

    #[test]
    #[ignore = "requires the UI bundle on XDG_DATA_DIRS"]
    fn chrome_uses_installed_icon() {
        let icon = chrome_tray_icon().unwrap();
        assert_eq!(icon.len(), 32 * 32 * 4);
        assert!(icon.chunks_exact(4).any(|px| px[3] == 255));
    }

    #[test]
    fn desktop_argv_expands_fields_without_shell_interpolation() {
        let parse = |exec| exec_args(exec, "Demo App", "demo", Path::new("/demo app.desktop"));
        assert_eq!(
            parse(r#""/opt/my app" "two words" "" "$HOME" "a\\"b" %U %i %c %k 100%%"#).unwrap(),
            [
                "/opt/my app",
                "two words",
                "",
                "$HOME",
                "a\"b",
                "--icon",
                "demo",
                "Demo App",
                "/demo app.desktop",
                "100%"
            ]
        );
        for exec in ["", "app %z", "app \"unterminated", "%U app", "app \\q"] {
            assert!(parse(exec).is_err(), "{exec}");
        }
    }

    #[test]
    fn includes_ui_and_extra_directories_once() {
        let ui = PathBuf::from("/opt/ui/share/applications");
        let extra = PathBuf::from("/opt/another/launchers");
        assert!(roots(&[]).contains(&ui));
        let paths = roots(&[ui.clone(), extra.clone(), extra.clone()]);
        for path in [ui, extra] {
            assert_eq!(paths.iter().filter(|p| **p == path).count(), 1);
        }
    }

    #[test]
    fn filters_and_uses_localized_main_entry() {
        assert!(label(
            "[Desktop Entry]\nType=Application\nName=Bus\nDBusActivatable=true",
            "",
            "C"
        )
        .is_none());
        let entry =
            "[Desktop Entry]\nType=Application\nName=Editor\nName[fr]=Éditeur\nExec=edit %F\n";
        for key in [
            "NoDisplay=true",
            "Hidden=true",
            "NotShowIn=wlroots;",
            "OnlyShowIn=GNOME;",
            "TryExec=/does/not/exist",
        ] {
            assert_eq!(label(&format!("{entry}{key}"), "wlroots", "C"), None);
        }
        let text = format!("{entry}OnlyShowIn=wlroots;\n[Desktop Action New]\nName=New");
        assert_eq!(
            label(&text, "labwc:wlroots", "fr_FR.UTF-8").as_deref(),
            Some("Éditeur")
        );
    }

    #[test]
    fn higher_priority_hidden_entries_mask_system_copies() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let user = root.join("user");
        let system = root.join("system");
        fs::create_dir_all(&user).unwrap();
        fs::create_dir(&system).unwrap();
        let entry = "[Desktop Entry]\nType=Application\nName=Editor\nExec=edit\n";
        fs::write(system.join("demo-editor.desktop"), entry).unwrap();
        fs::write(
            user.join("demo-editor.desktop"),
            "[Desktop Entry]\nHidden=true\n",
        )
        .unwrap();
        fs::write(system.join("demo-viewer.desktop"), entry).unwrap();
        let apps = scan(vec![user, system], "wlroots", "C", true);
        assert_eq!(apps.len(), 1);
        assert_eq!(apps[0].app.id, "demo-viewer");
    }

    #[test]
    fn matching_homes_never_downgrade_to_local() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("editor")).unwrap();
        let uid = unsafe { libc::geteuid() };
        let other = uid.wrapping_add(1);
        assert_eq!(route("ordinary", root, uid), Some(Route::Local));
        assert_eq!(route("editor", root, uid), None);
        if uid != 0 {
            assert_eq!(
                route("editor", root, other),
                Some(Route::Managed("editor".into()))
            );
        }
        std::os::unix::fs::symlink(root.join("editor"), root.join("alias")).unwrap();
        assert_eq!(route("alias", root, other), None);
    }
}

use anyhow::{Context, Result};
use std::{ffi::OsStr, os::unix::net::UnixStream, path::PathBuf};
use wayland_client::Connection;

fn display_path(display: Option<&OsStr>) -> PathBuf {
    PathBuf::from(display.unwrap_or_else(|| OsStr::new("wayland-0")))
}

pub fn connect() -> Result<Connection> {
    // Preserve the library's inherited-FD handling, including its validation.
    // Never mutate process-global environment, or retry a failed selection.
    if std::env::var_os("WAYLAND_SOCKET").is_some() {
        return Connection::connect_to_env().context("connect inherited Wayland socket");
    }
    let display = display_path(std::env::var_os("WAYLAND_DISPLAY").as_deref());
    let stream = if display.is_absolute() {
        UnixStream::connect(&display)?
    } else {
        use std::os::fd::AsRawFd;
        let runtime = crate::runtime::open(&crate::runtime::path()?)?;
        let path = PathBuf::from(format!("/proc/self/fd/{}", runtime.as_raw_fd())).join(display);
        UnixStream::connect(path)?
    };
    Connection::from_socket(stream).context("connect selected Wayland display")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_selection_preserves_explicit_paths() {
        assert_eq!(display_path(None), PathBuf::from("wayland-0"));
        for name in ["wayland-7", "private/socket", "/private/socket", ""] {
            assert_eq!(display_path(Some(OsStr::new(name))), PathBuf::from(name));
        }
    }
}

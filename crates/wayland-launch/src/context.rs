// Adapted from way-secure, copyright 2023-2025 Hugo Osvaldo Barrera.
// SPDX-License-Identifier: ISC

use anyhow::{Context, Result};
use std::{ffi::CString, os::fd::OwnedFd};
use wayrs_client::Connection;
use wayrs_protocols::security_context_v1::WpSecurityContextManagerV1;

const DEFAULT_SANDBOX_ENGINE: &str = "wayland-launch";

fn sandbox_engine(explicit: Option<&str>) -> Result<CString> {
    let name = explicit.unwrap_or(DEFAULT_SANDBOX_ENGINE);
    anyhow::ensure!(
        !name.is_empty() && name.bytes().all(|b| b.is_ascii_graphic() || b == b' '),
        "WAYLAND_SANDBOX_ENGINE must be printable ASCII and non-empty"
    );
    Ok(CString::new(name)?)
}

/// Register an already listening FD. The compositor stops accepting new
/// connections when the other end of `close_fd` hangs up.
pub fn register(listener: OwnedFd, close_fd: OwnedFd, app_id: CString) -> Result<Connection<()>> {
    let engine = std::env::var_os("WAYLAND_SANDBOX_ENGINE")
        .map(|value| {
            value
                .into_string()
                .map_err(|_| anyhow::anyhow!("WAYLAND_SANDBOX_ENGINE must be valid UTF-8"))
        })
        .transpose()?;
    let engine = sandbox_engine(engine.as_deref())?;
    let mut conn: Connection<()> = Connection::connect().context("connect to compositor")?;
    conn.blocking_roundtrip()?;
    let manager = conn
        .bind_singleton::<WpSecurityContextManagerV1>(1..=1)
        .context("bind wp_security_context_manager_v1")?;
    let context = manager.create_listener(&mut conn, listener, close_fd);
    context.set_sandbox_engine(&mut conn, engine);
    context.set_app_id(&mut conn, app_id);
    context.commit(&mut conn);
    context.destroy(&mut conn);
    manager.destroy(&mut conn);
    conn.blocking_roundtrip()
        .context("register security context")?;
    Ok(conn)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sandbox_engine_defaults_and_rejects_control_characters() {
        assert_eq!(
            sandbox_engine(None).unwrap().as_bytes(),
            b"wayland-launch"
        );
        assert_eq!(
            sandbox_engine(Some("custom-seat")).unwrap().as_bytes(),
            b"custom-seat"
        );
        for invalid in ["", "bad\nengine", "bad\0engine", "bad\tengine"] {
            assert!(sandbox_engine(Some(invalid)).is_err());
        }
    }
}

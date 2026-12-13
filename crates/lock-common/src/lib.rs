//! Shared Linux runtime and IPC used by the lockers and authorized unlock callers.
//! This is not a login authenticator or a remote transport.
pub mod auth;
pub mod display;
pub mod ipc;
pub mod local;
pub mod mic_status;
pub mod ocra;
pub mod runtime;
pub mod status;
pub mod term;
pub mod vt;

/// Request unlock of the current console or Wayland lock through the shared same-UID endpoint.
///
/// Call from an already-authorized, unprivileged desktop-user process. This
/// does not acquire credentials, discover sessions, or use Wayland. Success
/// acknowledges acceptance, not compositor completion or login-shell startup.
pub fn request_unlock() -> anyhow::Result<()> {
    request_as(
        unsafe { libc::getuid() },
        unsafe { libc::geteuid() },
        local::unlock,
    )
}

/// Compatibility alias for [`request_unlock`]. Does not select a frontend.
pub fn request_console_unlock() -> anyhow::Result<()> {
    request_unlock()
}

fn request_as(
    uid: u32,
    effective_uid: u32,
    request: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        uid != 0 && uid == effective_uid,
        "unlock caller must be an unprivileged user with matching real and effective UIDs"
    );
    request()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unlock_client_only_dispatches_for_matching_nonroot_identity() {
        for (real, effective) in [(0, 0), (0, 1000), (1000, 0), (1000, 2000)] {
            assert!(request_as(real, effective, || panic!("dispatched invalid caller")).is_err());
        }
        assert!(request_as(1000, 1000, || Ok(())).is_ok());
        assert!(request_as(1000, 1000, || anyhow::bail!("missing endpoint")).is_err());
    }
}

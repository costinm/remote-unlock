fn main() -> anyhow::Result<()> {
    anyhow::ensure!(
        std::env::args_os().nth(1).is_none(),
        "lock-wayland takes no arguments; use barctl for commands"
    );
    // SAFETY: no threads have been started yet.
    unsafe { lock_wayland::run() }
}

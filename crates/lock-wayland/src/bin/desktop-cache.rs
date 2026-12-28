fn main() -> anyhow::Result<()> {
    anyhow::ensure!(std::env::args_os().len() == 1, "usage: desktop-cache");
    lock_wayland::rebuild_desktop_cache()
}

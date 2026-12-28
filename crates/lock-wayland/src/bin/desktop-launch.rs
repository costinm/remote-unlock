fn main() -> anyhow::Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    match args.as_slice() {
        [] => lock_wayland::activate_desktop(),
        [flag, id] if flag == "--app" => lock_wayland::launch_desktop(id),
        _ => anyhow::bail!("usage: desktop-launch --app DESKTOP_ID"),
    }
}

use anyhow::{bail, Result};

fn main() -> Result<()> {
    match std::env::args().nth(1).as_deref() {
        Some("-h" | "--help") => {
            println!("usage: mesh-bus\nServe per-UID buses on MESH_BUS_SOCKET (default /run/mesh-bus/broker.sock)");
            Ok(())
        }
        Some(_) => bail!("usage: mesh-bus"),
        None => mesh_bus::Broker::bind()?.run(),
    }
}

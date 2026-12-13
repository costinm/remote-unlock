use anyhow::{ensure, Context, Result};
use nix::sys::socket::{getsockopt, sockopt};
use std::{
    ffi::CString,
    io::{self, Write},
    os::{fd::AsFd, unix::net::UnixStream},
    time::Duration,
};
use wayland_launch::{context, receive_listener, READY};
use wayrs_client::IoMode;

fn main() -> Result<()> {
    let uid = unsafe { libc::geteuid() };
    ensure!(
        uid != 0 && uid == unsafe { libc::getuid() },
        "run as the compositor user"
    );
    ensure!(
        std::env::args_os().len() == 1,
        "wayland-broker takes an activated socket on stdin"
    );
    let mut stream = UnixStream::from(io::stdin().as_fd().try_clone_to_owned()?);
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let peer = getsockopt(&stream, sockopt::PeerCredentials)?;
    ensure!(peer.uid() != 0, "root clients are not supported");
    let listener = receive_listener(&stream)?;
    let (close, _keep_open) = io::pipe()?;
    // The requester supplies no strings or app commands. Label the context
    // with the kernel-authenticated UID.
    let mut compositor = context::register(
        listener,
        close.into(),
        CString::new(format!("uid-{}", peer.uid()))?,
    )?;
    stream.write_all(&[READY])?;
    drop(stream);
    // Keep the listener lease until the compositor exits, independently of
    // which app created it and how many apps have used it since.
    while compositor.recv_events(IoMode::Blocking).is_ok() {
        compositor.dispatch_events(&mut ());
    }
    Ok(())
}

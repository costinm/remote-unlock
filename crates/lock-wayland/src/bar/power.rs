//! Nonblocking event source for the bar's calloop. Events only invalidate
//! cached readings; lock-common always reads the values from sysfs.
use nix::sys::socket::{
    self, AddressFamily, MsgFlags, NetlinkAddr, SockFlag, SockProtocol, SockType,
};
use std::os::fd::{AsRawFd, OwnedFd};

pub fn subscribe() -> nix::Result<OwnedFd> {
    let fd = socket::socket(
        AddressFamily::Netlink,
        SockType::Datagram,
        SockFlag::SOCK_CLOEXEC | SockFlag::SOCK_NONBLOCK,
        SockProtocol::NetlinkKObjectUEvent,
    )?;
    socket::bind(fd.as_raw_fd(), &NetlinkAddr::new(0, 1))?;
    Ok(fd)
}

pub fn drain(fd: &impl AsRawFd) -> nix::Result<bool> {
    let mut changed = false;
    let mut buf = [0; 4096];
    for _ in 0..32 {
        match socket::recv(fd.as_raw_fd(), &mut buf, MsgFlags::MSG_DONTWAIT) {
            Ok(n) => {
                changed |= buf[..n]
                    .split(|b| *b == 0)
                    .any(|f| f == b"SUBSYSTEM=power_supply")
            }
            Err(nix::errno::Errno::EAGAIN) => break,
            Err(nix::errno::Errno::ENOBUFS) => changed = true,
            Err(e) => return Err(e),
        }
    }
    Ok(changed)
}

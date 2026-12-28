# Remote Unlock

Remote Unlock lets one person use several Linux machines as a shared
desktop. You can approve a console login remotely, switch between windows
on different hosts, and use another machine’s keyboard, microphone or speakers.

- [lock-wayland](crates/lock-wayland/README.md) provides the desktop bar,
  application launcher, notifications and session lock.
- [lock-console](crates/lock-console/README.md) gates login for a single
  account on a Linux virtual console.
- [remote-notify](crates/remote-notify/README.md) sends messages and provides
  a terminal inbox.
- [mesh-input](docs/mesh-input.md), [mesh-mic](crates/mesh-mic/README.md)
  and [remote-audio](docs/remote-audio.md) share input and audio independently
  of the desktop.

**Experimental.** The lockers have not been security-audited. Keep a recovery
session available when testing.

[Getting started](docs/operations.md) · [Building](docs/building.md) ·
[Desktop profiles](ui/README.md) · [Security model](docs/architecture.md)

# Launch an app with a Wayland security context

Runs a Wayland compositor and `wayland-broker` under a dedicated `ui` UID while launching applications under separate per-app UIDs via `wp_security_context_manager_v1`. See [Architecture and threat model](../../docs/architecture.md) for how this isolates apps from `ui`'s unlock socket and credentials.

## Broker setup (as the `ui` / compositor user)

Configure a socket-activated service (e.g., `mesh-init` or `systemd`) running as the compositor user (`ui`):

```toml
[Service]
User = "ui"
ExecStart = "/opt/remote-unlock/bin/wayland-broker"

[Socket]
Accept = true
SocketMode = "0o666"

[[Socket.Listen]]
Type = "stream"
Address = "/run/mesh/wayland-broker.sock"

[Environment]
WAYLAND_DISPLAY = "wayland-0"
# Optional: override security-context sandbox engine label (default "wayland-launch"):
# WAYLAND_SANDBOX_ENGINE = "wayland-launch"
```

Use the compositor's actual `WAYLAND_DISPLAY`. Restrict socket permissions if only specific UIDs should request contexts. The compositor must support `wp_security_context_manager_v1`.

## Launch an app (as the app's own UID)

```sh
wayland-run app arg1 arg2
```

Environment options for `wayland-run`:
- `WAYLAND_BROKER_SOCKET`: absolute path to the broker control socket (default `/run/mesh/wayland-broker.sock`).
- `XDG_RUNTIME_DIR`: private mode `0700` directory owned by the app UID (default `/run/user/<uid>`).

Use `wayland-run` as `ExecStart` for a dedicated app account. Launches by the same UID share `$XDG_RUNTIME_DIR/wayland-0`. The first launcher sends the listening FD to `wayland-broker` over `SCM_RIGHTS` and waits for readiness. Later launches reuse it. The launcher clears `WAYLAND_DISPLAY` and `WAYLAND_SOCKET` so apps use the default socket in their own `XDG_RUNTIME_DIR`.

The listener stays available until the compositor exits. The next launch replaces the stale socket in place; failed registration removes the incomplete socket. `wayland-app.lock` remains in the runtime directory so concurrent launches use the same lock.

`wayland-broker` labels the context with the kernel-authenticated `uid-<peer_uid>` (`SO_PEERCRED`), accepts no untrusted strings or commands, and exposes no raw compositor socket to the app.

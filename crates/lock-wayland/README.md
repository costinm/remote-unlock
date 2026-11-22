# lock-wayland

Standalone, unprivileged Rust `ext-session-lock-v1` client. No PAM, SUID,
root helper, system configuration, InitOS linkage or initrd component.
**Early milestone, not a security-audited replacement for a mature locker.**
Never test a development build on a session you cannot afford to leave locked.

## Install and use

```sh
nix profile install path:./crates/lock-wayland
lock-wayland lock
# From another authorized session as the desktop user:
lock-wayland unlock
# Optional desktop-only passphrase enrollment (plain lock then offers it):
lock-wayland init
# Require enrollment rather than allowing command-only lock:
lock-wayland lock --password
# Optional, explicitly configured PUBLIC host key only:
lock-wayland lock --ssh-host-public-key /path/to/ssh_host_ed25519_key.pub
```

`init` interactively creates `$XDG_CONFIG_HOME/lock-wayland/desktop.age`
(default `~/.config/lock-wayland/desktop.age`) with mode 0600; it never replaces
an existing file. Use a **new desktop-only passphrase**, not a login, disk,
InitOS `c.age`, recovery or general age-identity secret. The encrypted payload
is exactly `lock-wayland desktop credential v1\n`. The file uses age scrypt
encryption with log N = 18. Store and back up this user-owned file privately.
To rotate it, explicitly move it aside and run `init` again while unlocked.
There is no automatic enrollment. Enrollment with `init` opts plain `lock`
into a local passphrase alternative alongside the private same-UID local socket.
Without an enrolled file, plain `lock` remains command-only with keyboard
authentication disabled. Only genuine file absence selects command-only mode:
an unreadable, unsafe, corrupt or dangling-symlink credential refuses locking.
`--password` requires a valid enrollment even when the file is absent, and
explicitly adds it to service mode. Credentials are validated before contacting
the compositor. Endpoint setup failures refuse locking in every mode.

When the passphrase alternative is enabled, Return submits; Backspace removes one character; Escape clears input (it
does not exit). Input is bounded to 1024 UTF-8 bytes. There is one outstanding
attempt and a one-second delay after a verdict. A dedicated worker performs
age verification so scrypt does not block Wayland dispatch. Input and decrypted
marker buffers are zeroized; verdicts contain no plaintext. SCTK/libxkbcommon
and the OS may retain their own transient input copies; this is not a
memory-isolated verifier. Swap/core-dump protection is not implemented.

When using an enrolled credential, before requesting a lock, the app checks file ownership, private permissions,
type, size, age header, passphrase encryption and bounded scrypt cost.
Ciphertext integrity, full payload and passphrase are necessarily checked only
on authentication. All must succeed; wrong, malformed, missing or unrelated
credentials never authorize unlock. The encrypted file is snapshotted before
locking; modifying it does not change an active lock.

The short lock screen shows a blank Password field until input when enrolled.
When the local unlock endpoint is enabled, it shows an SSH command for the
actual desktop account and a local non-loopback/non-link-local IP (refreshed
every five seconds). With no suitable IP, replace `<HOST-IP-OR-NAME>` with a
reachable address. SSH access must already be authorized; no SSH server is
configured or contacted, and interface addresses do not guarantee reachability.
The command preserves a nondefault runtime directory and uses the user-profile
binary path. Service-only mode shows no SSH unlock command.

The SHA256 SSH fingerprint uses `--ssh-host-public-key PATH` when configured,
otherwise `/etc/ssh/ssh_host_ed25519_key.pub` (sampled before locking).
For an ssh-mesh system public identity, explicitly pass its **public** key path
with the same flag; no mesh path is guessed and no private key is needed.
An explicit unreadable/invalid key reports unavailable, not a fallback identity.
This is local public identity, **not** an Internet IP lookup or authentication.
Errors display unavailable, never authorize unlock. No shell or
external commands are launched by one-shot `lock`; optional `watch` launches
only the same executable's `lock` subcommand. Bitmap text, no composition/
IME, selection, paste, themes, clock, battery or sophisticated layout yet;
small outputs can clip text. Buffers use compositor-configured logical sizes,
buffer scale 1 (potentially less sharp on HiDPI).

## Optional idle locking, black blanking and local events

All features default **off**; no TOML file, coordinator, network listener,
shell hooks, swayidle, wlopm, sleep or SSH dependency is introduced.

```sh
# Watch compositor idle on every seat, respecting compositor idle inhibitors:
LOCK_WAYLAND_IDLE_SECONDS=300 lock-wayland watch
# Independently blank a manual lock after 30 seconds without local input:
LOCK_WAYLAND_BLANK_SECONDS=30 lock-wayland lock
# Combine features; the receiver must already bind this UNIX datagram path:
LOCK_WAYLAND_IDLE_SECONDS=300 LOCK_WAYLAND_BLANK_SECONDS=30 \
  LOCK_WAYLAND_EVENT_SOCKET="$XDG_RUNTIME_DIR/my-coordinator.sock" \
  lock-wayland watch --password
```

Timeouts are whole seconds (maximum 4294967); unset or `0` disables each
timer independently. Invalid timeout values refuse startup. `lock` remains
one-shot and **never uses the idle timeout to request another lock**.
`watch` with no idle timeout prints disabled and exits without connecting.
Events alone do not enable idle locking; configure the socket on `lock` for
lock lifecycle events without a watcher. `unlock` and `init` ignore these
feature settings.

`watch` requires `ext-idle-notify-v1` and a named Wayland display (the usual
`wayland-0` fallback works); inherited `WAYLAND_SOCKET` is explicitly refused
by watch, not silently redirected. Plain `lock` still supports inherited FDs.
The watcher monitors compositor notifications, **not seat input**, and locks
only when every current seat is idle. It runs at most one `lock` child,
passing the selected lock options and feature environment. `--service-fd` is
not supported by watch: an inherited authorization capability is one-lock
only. A private same-user advisory flock prevents duplicate watchers. Default
manual lockers remain independent; an existing local endpoint defers auto-lock.
A manual endpoint disappearing also restarts the full idle timeout.
A racing or compositor-denied lock stops the watcher rather than retrying
aggressively. Service-only manual locks have no local endpoint and can likewise
cause the compositor to deny the watcher child; no lock is ever overridden.
On successful child unlock, fresh notification objects restart the full
timeout and discard stale queued events. Stopping/crashing watch **does not
terminate its active child** or request unlock. Failed child/Wayland dispatch
stops watching; existing compositor fail-closed lock semantics remain intact.

Blanking is **black lock-surface pixels, not monitor power-off/DPMS or suspend**.
It starts only after compositor lock confirmation, resets on delivered local
keyboard/pointer/touch input, covers every lock output including newly added
ones, and clears unsubmitted passphrase text. Any delivered input wakes the
screen but never authorizes unlock. A waking key and its repeats until release
are discarded, not appended or submitted. Password verification already in
progress and same-user/service unlock authorization remain independent.
Power management/suspend hooks are deliberately not implemented.

`LOCK_WAYLAND_EVENT_SOCKET` must be an absolute filesystem UNIX datagram path;
unset disables events (empty/relative is an error). The app sends exact UTF-8
datagrams, with no newline: `idle` / `resumed` (watch's aggregate compositor
state), `locked` (confirmed), `unlocked` (successful local unlock), and
`unlock-interaction` (first delivered local input per confirmed lock).
No key/seat identifiers, passphrase, input text or credential material is sent.
Rearming is not user activity and does not synthesize `resumed`. Watch and
child have separate senders, so cross-process event order is not guaranteed.
Sends are nonblocking and best effort: missing receiver, full queue or socket
errors drop the event, never prevent local locking or authorize unlock.
There is no receiving endpoint or acknowledgement; a coordinator cannot
control locking or inhibition through this event channel.

Isolated verification (never point these fixtures at an existing desktop):

```sh
nix develop path:./crates/lock-wayland -c python3 \
  crates/lock-wayland/tests/timers_smoke.py /absolute/path/to/lock-wayland
```

The timer fixture checks actual headless labwc idle/lock notifications,
two-output blank/wake, coarse events, fresh rearming and child survival.
The existing `tests/smoke.py` additionally checks blank/wake followed by the
enrolled passphrase path. No physical monitor power behavior is claimed;
pointer/touch wake, hotplug and inhibitors need interactive compositor testing.

Verification for these optional features: GNU-target `cargo check` and all
16 unit tests passed in the standalone flake's dev shell, as did
`nix build path:./crates/lock-wayland --no-link`. The resulting Nix-packaged
binary passed `timers_smoke.py`, `default_smoke.py` and `smoke.py` against
disposable two-output headless labwc. This includes wake-key discard followed
by correct age passphrase authentication and the pre-existing service/local
authorization and fail-closed checks. These fixtures observe protocol/status
and authorization, not framebuffer readback. No live desktop, host deployment,
physical DPMS, pointer/touch injection, hotplug or inhibitor fixture was tested.
From the parent repository, explicitly select the GNU target to override its
musl default:

```sh
nix develop path:./crates/lock-wayland -c cargo test \
  --manifest-path crates/lock-wayland/Cargo.toml --target x86_64-unknown-linux-gnu
```

## Service capability (optional)

A launching service may create a dedicated unnamed Unix `SOCK_STREAM`
socketpair, pass exactly one endpoint through `exec`, and invoke:

```text
lock-wayland lock --service-fd N
```

When `--service-fd` is explicitly selected there is **no listening/public socket**
unless `--local-unlock` is also passed. No desktop credential is read or
implicitly selected, even if enrolled, unless `--password` is also passed
(including with `--local-unlock`). Possession of the peer FD is
authorization. Keep it private; do not give it to unrelated children.
Wait for the line `LOCKED` on stdout (compositor confirmation), then send
exactly the ASCII frame `unlock\n`, keeping the peer open until `UNLOCKED`
or process exit. EOF, errors, malformed/extra bytes, or traffic seen before
confirmation disable that capability without unlocking. The FD is marked
close-on-exec immediately. The application launches no subprocesses.
This one-use primitive affects this process's current confirmed lock only.
The caller owns all policy; there is no SSH, browser, session discovery or
remote authorization implementation here.

Same-UID malicious processes, ptrace, replacement of this executable/config,
and compromised launching services are outside this boundary. This does not
claim protection from the owner of the desktop account. Never share the
desktop credential with a higher-value disk/recovery credential.

## Local command / existing authorized SSH connection (default)

```sh
lock-wayland lock
# From an already authorized Android or other SSH client, as the desktop user:
ssh USER@HOST '~/.nix-profile/bin/lock-wayland unlock'
```

Both commands use `/run/user/<effective UID>` if `XDG_RUNTIME_DIR` is unset.
Set an explicit absolute `XDG_RUNTIME_DIR` for an alternate/private session;
failure there never probes another runtime or socket. `unlock` needs neither
`WAYLAND_DISPLAY` nor a compositor connection. For `lock`, inherited
`WAYLAND_SOCKET` takes precedence, otherwise explicit absolute/relative
`WAYLAND_DISPLAY` is honored; only when neither is provided is `wayland-0`
selected in the effective runtime directory. No socket discovery is performed.
This is
**authorization by the same desktop UID**, not an additional password check.
The account and its authorized SSH sessions are trusted, just as with the
inherited capability. This configures no SSH server, keys, policy or network
listener and sends no desktop or recovery credential over SSH.

The default socket is `$XDG_RUNTIME_DIR/lock-wayland/lock-wayland.sock`.
Both commands require a real, desktop-UID-owned runtime directory without
group/other write permission; group read/search (e.g. mode 0750 for multiseat)
is allowed and left unchanged. Lock creates a desktop-UID-owned mode 0700
`lock-wayland` subdirectory; both commands reject unsafe or symlink entries
without repairing them. Unlock never creates a missing directory.
It listens only after compositor confirmation. Both sides
verify the peer UID. Requests must be exactly `unlock\n` followed by write EOF;
malformed, incomplete, early and stale requests never authorize. Event-loop
work, clients and request lifetime are bounded. A conflicting pathname refuses
the lock; it is never removed automatically. Normal exit removes only this
process's original socket inode. After a crash, an operator must inspect and
remove a stale socket explicitly while unlocked. Only one local-socket lock per
runtime directory is supported. `--local-unlock` explicitly adds this endpoint
when using `--service-fd`; service-only mode otherwise stays isolated.
The UI and startup output identify the selected unlock mechanisms. No SSH,
BLE, mesh or USB transport/policy is implemented here.

`LOCKED` is emitted only after the compositor confirms locking. Authentication
is ignored before that event. Every current/new output gets a lock surface;
removed outputs release it, and configure events determine buffer sizes.
Successful authorization explicitly unlocks, flushes and roundtrips. Errors
after locking do not request unlock: a conforming compositor must keep the
desktop hidden after client death. There is no fullscreen/layer-shell fallback.
A broken/unavailable verifier leaves the session locked.

## Build, copy and isolated tests

```sh
# Builder, from the repository root (same architecture as the target):
out=$(nix build path:./crates/lock-wayland --no-link --print-out-paths)
printf '%s\n' "$out"  # save this exact /nix/store/... path for the target step
nix copy --to ssh-ng://TRANSFER_USER@HOST "$out"
```

This copies the exact output and its runtime closure into the target Nix store.
The SSH transfer account needs authorization to write that store, including
acceptance of the closure under the target's existing signature/trust policy;
it need not be the desktop user. Use an administrator-approved transfer account
and signing setup, not disabled signature checks or global trust changes.
Nix must be available in the remote SSH command environment.

Then, **in the intended desktop user's shell on the target**, without `sudo`:

```sh
out=/nix/store/REPLACE-WITH-THE-EXACT-BUILDER-OUTPUT
nix profile install --profile "$HOME/.nix-profile" "$out"
test -x "$HOME/.nix-profile/bin/lock-wayland"
"$HOME/.nix-profile/bin/lock-wayland" --help
# With $HOME/.nix-profile/bin on PATH:
command -v lock-wayland
```

No target checkout or rebuild is needed; only this user's profile is changed,
not the system profile. Installation does not initialize credentials or lock
a desktop; `init` opts into the optional desktop passphrase alternative.

Only if ordinary remote Nix copy is unavailable, the existing InitOS transfer
shortcut can deliver the same closure from the builder:

```sh
NIX_BATCH_MB=256 sidecar/bin/setup-nixos push root@HOST "$out"
```

This fallback requires root SSH and target Nix tools; its default serial,
daemonless import may temporarily remount `/nix/store` writable, restoring it
afterward. It transfers only: still perform the user-profile step above.

Isolated tests (from the repository root):

```sh
# Run from outside the parent repository's musl-target Cargo configuration:
manifest="$PWD/crates/lock-wayland/Cargo.toml"
crate="$PWD/crates/lock-wayland"
cd /tmp/opencode
nix develop "path:$crate" --command \
  cargo test --manifest-path "$manifest" --target x86_64-unknown-linux-gnu \
  --target-dir /tmp/opencode/lock-wayland-target
nix develop "path:$crate" --command \
  cargo build --manifest-path "$manifest" --target x86_64-unknown-linux-gnu \
  --target-dir /tmp/opencode/lock-wayland-target
nix develop "path:$crate" --command python3 "$crate/tests/smoke.py" \
  /tmp/opencode/lock-wayland-target/x86_64-unknown-linux-gnu/debug/lock-wayland
```

Use the corresponding GNU target on aarch64. No idle hook or service is
installed/enabled. The flake pins the parent project's nixpkgs revision but is
independent of its root flake/Cargo workspace. `Cargo.lock` pins Rust dependencies.

The smoke harness creates an isolated two-output **headless labwc**, mode 0750
runtime directory, configuration and disposable age credential. It never uses
an existing desktop socket. It checks compositor-confirmed locking, competing
lock denial, wrong/correct fixture passphrases, inherited capability unlock,
same-user local-command unlock and capability EOF. It checks default locking
without enrollment, ignored keyboard input when unenrolled,
endpoint setup refusal, service-only socket isolation, and explicit combined
service/local mode. Plain enrolled lock accepts the local input alternative;
wrong/right passwords are exercised. Present corrupt/dangling credentials and
explicit `--password` without enrollment refuse before any endpoint is bound.
The locker runs with unset `WAYLAND_DISPLAY` and an explicit disposable
`XDG_RUNTIME_DIR`; pure unit tests resolve the missing-runtime default without
touching the real `/run/user` or any active desktop.
Killing a client also checks compositor survival, not a visual
proof of post-crash content isolation. Hotplug, physical keyboard layouts,
suspend/resume, scaling transitions and hostile compositor behavior still
require further runtime acceptance testing.

The locker reports `INPUT_READY` only after keyboard focus and compositor lock
confirmation. The smoke harness starts `wtype` with its stdin held open, waits
for that event, then sends the fixture text. `LOCKED` alone is not keyboard
readiness: a newly started locker may not yet have received seat focus.
The immediate first `--password` attempt after a preceding unlock is tested
separately from the explicit wrong/right-password test, without a startup sleep.
Set `LOCK_WAYLAND_TEST_EVIDENCE` to a disposable directory to retain compositor
and client status/error logs (not credentials or typed passphrases).

2026-11-22 local isolated verification: the pre-readiness packaged binary
reproduced the first explicit-password timeout with `REJECTED` on stdout, ruling
out stdout buffering as the sole explanation. The focus-gated fixture passed
the complete fresh two-output headless test on the Nix-built binary, including
immediate explicit-password success, explicit and plain enrolled wrong/right
passwords, unenrolled command unlock, service-only isolation, and early/EOF
capability rejection. The standalone Nix build passed all 12 unit tests.
This local fixture result is not a physical-desktop acceptance test.

### Historical verification of explicit password opt-in (2026-11-22)

For a no-enrollment target smoke test without `wtype`, run:

```sh
python3 tests/default_smoke.py /exact/store/path/bin/lock-wayland
```

This uses only a disposable two-output headless labwc and sanitized environment;
it never connects to the desktop. `--external-unlock` prints
`EXTERNAL_UNLOCK_RUNTIME=...` after actual `LOCKED outputs=2` confirmation.
Within 60 seconds, run the same binary's `unlock` from another authorized
same-user session with `XDG_RUNTIME_DIR` set to **that disposable path**.
It also checks stale endpoint refusal, duplicate lock refusal, no implicit
enrollment, and endpoint cleanup.

The installed `y6sqjhmf327gi1s1h5nw781n42qrpjdz-lock-wayland-0.1.0` package
passed this test on host9's labwc 0.20.2, including unlock from a separate
strict-host-key-checked SSH connection. This is not physical-desktop acceptance:
at that test the live desktop's `wayland-0` filesystem socket was missing despite a kernel
listener. Automatic launchers still mix swaylock with foreground lock-wayland,
and the session launcher explicitly grants group runtime access for multiseat.
Those hooks were not changed or restarted; automatic locking remains unready.

Seven GNU-target unit tests, Cargo build/format checks and the standalone Nix
build passed. Both the debug and Nix-packaged binaries passed the isolated
two-output headless labwc harness described above, including default
passwordless locking/unlock, explicit password wrong/right and missing/corrupt
credentials, service-only isolation, combined endpoints and capability EOF.
No deployment, user-profile installation or live desktop locking was performed.
Physical hotplug, suspend/resume and hostile compositor behavior remain untested.

### Historical verification (2026-11-21, before password became opt-in)

Rust GNU-target build/tests and `nix build path:./crates/lock-wayland --no-link`
passed. The **Nix-packaged binary** passed the isolated harness on labwc 0.20.2 /
wlroots 0.20.2, pixman, with two headless outputs: confirmed lock, competing
lock denial, wrong age passphrase rejection, correct fixture unlock,
socketpair unlock and EOF rejection. No real desktop was locked or host
deployment performed. This is not evidence for hotplug or suspend/resume.

After removing the recovery connector, six GNU-target unit tests, the Nix
package build and the isolated harness against both the debug and Nix-packaged
binaries passed. The harness confirms dedicated desktop passphrase unlock,
inherited capability unlock and opt-in same-user local-command unlock,
including malformed/stale local request rejection. Missing/corrupt desktop
credentials refuse before locking or binding the local socket, both by default
and with either optional unlock path enabled. No disk-recovery verifier or
credential fallback is supported.

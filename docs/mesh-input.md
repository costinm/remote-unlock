# Mesh input prototype

Experimental `evdev`-to-`uinput` input router. Separate from the lockers, displays, and app isolation: whoever can connect to a receiver socket can inject keys and pointer motion into that machine's active seat. **There is no session or lock isolation; an SSH forward is not a sandbox.**

## Build and run

```sh
cargo build --locked --release -p mesh-input --target x86_64-unknown-linux-musl
```

1. On source and target hosts, start receivers as the intended non-root user with `/dev/uinput` access (private `0700` socket parent directory):

   ```sh
   mesh-input receive /private/local.sock    # on source
   mesh-input receive /private/input.sock    # on target
   ```

2. Forward only the input receiver socket from source to target (never forward `/run/user/<uid>/seat-local/lock.sock` as part of input sharing):

   ```sh
   ssh -NT -o ExitOnForwardFailure=yes -L /private/target1.sock:/private/input.sock owner@target
   ```

3. Stop `keyd` on the source, keep a separate recovery session open, and grab a spare physical `/dev/input/by-id/...` device:

   ```sh
   mesh-input route /dev/input/by-id/your-keyboard-event-kbd /private/local.sock /private/target1.sock
   ```

## Controls and behavior

- Release **Ctrl+U**, then press **1**–**9** to switch to target sockets in positional order, or **0** to return to local.
- With `route --local-unlock ...`, **Ctrl+U** then **U** requests unlock on the source host when routed locally (`lock_common::request_unlock`). **Only enable this for a physically trusted keyboard.**
- `route` uses `poll()` on the grabbed evdev FD with a 500ms heartbeat; the receiver releases held keys/buttons on stream failure or 3s read timeout.
- On remote stream failure, `route` falls back to the local socket; if local fails, it exits and releases the physical grab.

## Limitations

- Single grabbed evdev node only (split keyboard and mouse are not combined).
- Keyboard keys (`1..=255` excluding power/sleep/wakeup), mouse buttons (`272..=279`), and relative axes (`0, 1, 6, 8, 11, 12`) only; no touch/absolute axes, hotplug, or Chromebook remaps.
- Stop the receiver before removing a stale socket file; hardware testing is still needed.

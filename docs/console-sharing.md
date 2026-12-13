# Experimental console sharing

For automatic view-only snapshots without local consent, see [Passive and remote displays](remote-display.md).

This mode provides a rolling **ASCII log** inside `lock-console`, not a login terminal or PTY. No setuid, device access changes, network listener, or SSH forwarding configuration is needed.

## Preview without locking

Run `lock-console run` as your regular user in a foreground terminal (PTY) or Linux VT (at least 40×5). In another terminal as the same user:

```sh
while :; do date; sleep 2; done | lock-console share-send
```

Approve each connection within 15 seconds in the preview terminal with `v` (view-only) or `i` (return printable ASCII keys to `share-send`'s stdout). `Esc` cancels or detaches; `Esc` while waiting or `Ctrl-C` exits the preview.

Preview mode never opens `/run/user/<uid>/seat-local/lock.sock` or launches a shell. It binds `console-share.sock` inside `$XDG_RUNTIME_DIR/seat-local/` and refuses to start if the socket already exists. Point both preview and sender at the same private `XDG_RUNTIME_DIR` to test independently of a locker.

## Share while locked

Requires a dedicated foreground Linux VT setup (`lock-console lock --share`) and an existing SSH account as the locker user:

```sh
while :; do date; sleep 2; done | ssh -T desktop lock-console share-send
```

- Press `v` (view-only) or `i` (keys back to controller) on the VT within 15 seconds. The sender cannot choose the mode.
- Press `Esc` on the VT to detach back to the locked menu (arrow keys starting with `Esc` also detach).
- Keep the producer open while viewing; EOF returns to the locked menu.
- In `i` mode, printable ASCII and Enter go to `share-send`'s stdout. Never route returned keys into a shell or password prompt, and never type local passphrases while sharing is active.
- `unlock` terminates sharing before launching the selected session.

## Optional second viewer (`share-text`)

Mirror filtered text locally while forwarding to a locked VT:

```sh
view=$(mktemp "$HOME/console-view.XXXXXX")
while :; do date; sleep 2; done |
  lock-console share-text | tee "$view" | ssh -T desktop lock-console share-send
```

From a second device with an existing SSH login, run `tail -n +1 -f "$view"`. Delete the temporary file when finished.

## Limits and sanitization

- Reserves the top 3 rows for local status; remote lines are prefixed with `| `, clipped to terminal width, and capped at 64 lines × 160 bytes.
- Non-ASCII and control bytes other than LF are dropped (printable portions of escape sequences may appear as plain text).
- No scrollback, color, cursor addressing, Wayland support, or `evdev`/`uinput`.

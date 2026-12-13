# lock-console

Non-root Linux VT login gate using `lock-common`. Intended for a dedicated foreground controlling VT (`/dev/tty1`–`/dev/tty63`) managed by an external supervisor; does not run as root, read `/etc/shadow`, or use PAM.

See [Operations and quick start](../../docs/operations.md) for deployment and [Building and isolated tests](../../docs/building.md) for static builds.

## Commands

```text
lock-console [lock [--term | --share | --passive-display] | run [--term | --passive-display] | term [--preview] | unlock | share-send | share-text]
```

- `lock` (default): lock a dedicated Linux VT and wait for same-UID approval (`/run/user/<uid>/seat-local/lock.sock`) or enrolled local PIN/OCRA (`~/.config/remote-unlock/`). Execs the user's passwd shell or `LOCK_CONSOLE_GRAPHICS` on approval.
- `lock --term`: listen on `$XDG_RUNTIME_DIR/seat-local/console-term.sock` for full raw VT output (colors, UTF-8, `RESIZE` feedback) from `tmux-deck` or `ssh -T host lock-console term` ([tmux-deck](../tmux-deck/README.md)). Wakes backlight on connect; resets VT on disconnect, `Esc`, or `unlock`.
- `lock --passive-display`: auto-listen on `$XDG_RUNTIME_DIR/seat-local/display.sock` for view-only snapshots ([Passive and remote displays](../../docs/remote-display.md)).
- `lock --share`: allow locally consented (`v`/`i`) rolling ASCII log sharing on `console-share.sock` ([Experimental console sharing](../../docs/console-sharing.md)).
- `run [--term | --passive-display]`: preview raw VT, passive display, or sharing in a regular terminal/PTY without locking.
- `term [--preview]`: stdio bridge to `console-term.sock` (or `console-term-preview.sock`) for SSH/mesh transports.
- `unlock`: alias for `unlock` (contacts `/run/user/<uid>/seat-local/lock.sock`; use `unlock pin` / `unlock ocra init` to enroll).
- `share-send` / `share-text`: sender and text-filter helpers for `--share`.

## Environment variables

- `LOCK_CONSOLE_BLANK_SECONDS`: idle seconds before blanking the VT (default `60`; `0` disables). On the active VT, a single writable backlight control is set to zero and restored on input, VT switch, or exit. Without access (e.g. via the `video` group), the console just displays black.
- `LOCK_CONSOLE_GRAPHICS`: optional absolute path to a trusted executable launcher (adds **Start graphics** menu entry; `Tab` switches selection).

## Smoke test

```sh
python3 crates/lock-console/tests/preview_smoke.py target/debug/lock-console
```

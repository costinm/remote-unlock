# Notifications Guide

Compartment notifications stay in memory. The bar keeps up to four recent
private previews and 16 live notifications per private bus (128 across buses).
Private buses accept 16 notification requests per second. They cannot write
to the desktop Maildir, trigger shell hooks or forward to a mesh destination.

The `lock-wayland` bar hosts the notification service for `start-labwc` sessions:

- **Screen locked:** The `lock-wayland` bar hides notifications by default. The owner can enable inbox previews through `idle.set_policy`. Previews appear only in active mode; in away mode the lock screen stays black even when the display wakes.
- **Desktop unlocked:** Click the bell or run `barctl notifications` to acknowledge up to eight visible cards. Reopen if the count is still positive. New arrivals wait for the next opening. Five-second previews below the bar leave the count unchanged.
- **Critical alerts:** Corner popups support left-click to open/act, right-click to dismiss and middle-click to clear all.
- **Optional `tmux` alerts:** Set `tmux_enabled = true` in `~/.config/remote-notify/config` before starting the bar to show status-line alerts.
- **Saved inbox:** Viewing the menu moves displayed messages from `new/` to `cur/` without setting the read flag. They remain in `remote-notify list --unread` until you mark them read, archive or delete them.

## Daily Commands

| Command | What it does |
|---|---|
| `remote-notify tui` | Open the interactive inbox (`v` switches Mail/Chat view, `m` toggles read, `a` archives, `q` quits) |
| `remote-notify list --unread` | Show unread notifications in your terminal |
| `remote-notify show --read <ID>` | Read one notification in full and mark it read |
| `remote-notify read all` | Mark everything in your inbox as read |
| `remote-notify send "Title" "Message"` | Send yourself a notification from a script or remote shell |

Optional `tmux` shortcut in `~/.tmux.conf` to open the inbox in a floating popup (`Prefix` + `N`):

```tmux
bind N display-popup -E -w 85% -h 80% "remote-notify tui"
```

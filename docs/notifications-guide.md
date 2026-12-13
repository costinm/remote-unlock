# Notifications Guide

Once installed, notifications work automatically across your screens with no setup needed:

- **Screen locked:** Alerts appear on the locked screen so you see them right away.
- **Desktop unlocked:** Alerts pop up in the corner of your screen (left-click to open/act, right-click to dismiss, middle-click to clear all).
- **Inside `tmux`:** A short alert flashes in the bottom status bar along with your unread count.
- **Saved inbox:** Non-temporary alerts stay in your personal inbox until you read or archive them.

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

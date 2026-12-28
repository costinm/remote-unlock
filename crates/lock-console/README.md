# lock-console

`lock-console` gates a new login for one account on a dedicated Linux
virtual console. After remote approval, a PIN or an offline challenge
response, it starts the user’s shell or graphical session.

It runs as the configured user without PAM or access to `/etc/shadow`.
A supervisor must own the console and start the greeter before any shell.

Optional modes let a locked console display remote text or terminal output.

[Login setup](../../docs/operations.md#gate-a-console-login-administrator-setup) ·
[Remote displays](../../docs/remote-display.md) ·
[Console sharing](../../docs/console-sharing.md)

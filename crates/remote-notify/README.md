# remote-notify

Headless Freedesktop D-Bus (`org.freedesktop.Notifications`) notification daemon, Maildir inbox, locked-display router, Wayland popup fallback, active `tmux` notifier, console TUI, and `fval::wire` / JSON-RPC 2.0 / MCP `ssh-mesh` gateway endpoint.

For daily usage without internals, see the [Notifications user guide](../../docs/notifications-guide.md).

## Routing behavior

On each incoming notification (from session D-Bus or `notify.sock`):
1. Evaluates config rules and files non-transient alerts atomically into a Maildir inbox (`new/` / `cur/`).
2. **If a locked display is connected/active** (auto-detected `seat-local/display.sock`, configured `display_socket` or `term_socket` targets, `remote-notify tui --as-locked-display`, or `remote-notify events --as-locked-display`): pushes updates to the locked displays and clears/suppresses local Wayland popups.
3. **Else**: shows Mako-style stacked Wayland-only layer-shell popups (`zwlr_layer_shell_v1`).
4. **If `tmux` has an attached client**: updates `@notify_unread` / `@notify_last` and sends a literal `tmux display-message` (or `display-popup` when configured).
5. **If `forward_socket` / matching rule enables `forward`**: forwards a `TaggedRecord` over UDS to `ssh-mesh` (which handles HTTP/`ntfy` translation, Hermes/MCP routing, HTTPS, authn/authz, and CEL policy evaluation).

## Quick start

```sh
# Start daemon (replaces mako when installed in start-labwc):
remote-notify daemon

# Send notifications (over notify.sock or session D-Bus):
remote-notify send --topic infra/disk -p urgent --tag disk,root --stack-tag ci "Build failed" "Check stderr"
notify-send -u normal -a mail "New mail" "Subject line"

# Interactive console inbox (Mail and Chat views):
remote-notify tui
remote-notify tui --view chat --unread

# CLI inbox & daemon control:
remote-notify list --unread --topic infra/disk
remote-notify show --read 1
remote-notify read all
remote-notify archive 1
remote-notify status --json
```

The inbox is standard Maildir (`~/.local/share/remote-notify/inbox`), so `neomutt -f ~/.local/share/remote-notify/inbox` or `aerc` can read it directly.

## Schema & Wire Protocols (`fval` / `ssh-mesh` / MCP / `ntfy`)

All local sockets live under `$XDG_RUNTIME_DIR/seat-local/` (fallback `/run/user/<uid>/seat-local/`), mode `0700`, and accept only same-UID peers (`SO_PEERCRED`). `remote-notify` performs no direct HTTP or TCP I/O — `ssh-mesh` owns network transport, TLS, authn/authz, CEL filtering, and external `ntfy` / Hermes protocol translation.

### 1. Canonical Schema (`notify.proto`, `ntfy`-aligned)

The `notify` component API is specified in [proto/notify.proto](proto/notify.proto) (`proto3` + `(fval.*)` annotations) using canonical `ntfy` field semantics (`topic`, `title`, `message`, numeric `priority` `1..=5`, `tags`, `sequence_id`, `click`, `actions`, plus inbox fields `id`, `time`, `event`, `read`, `archived`, `unread`, `total`). Pre-generated canonical schema artifacts live in `schema/` and install to `$out/share/mesh/schemas/notify/1/`:

- `notify.proto` — canonical `remote.notify.Notify` schema with numeric field tags & method IDs (`1..=10`)
- `api.cbor` — `mesh-api/2` integer-tagged CBOR descriptor (for `ssh-mesh` catalog, CEL policies & gateways)
- `schema.fval` — binary `fval` schema (for `/ws/fval` & `esp-xip-modules` gateways)
- `tools.json` — MCP tool catalog (`notify.send`, `notify.list`, `notify.read`, `notify.unread`, `notify.archive`, `notify.delete`, `notify.dismiss`, `notify.action`, `notify.subscribe`, `notify.status`)

### 2. `$XDG_RUNTIME_DIR/seat-local/notify.sock` — Dual `fval::wire` + JSON-RPC 2.0 / MCP

`notify.sock` auto-detects wire encoding per connection on the first byte:

- **Native Part 1 `fval::wire` (`fval2`):** Connections starting with `TAGGED` (`0xF4`) or `MAP` (`0xF3`) speak `ssh-mesh` `TaggedRecord` directly (`1: component`, `2: method` string or numeric `method_id` `1..=10`, `3: id`, `5: env` map/tagged with string or numeric proto field tags). Subscribed `fval::wire` clients receive one-way `TAGGED` push events (`notifications/received`, `notifications/inbox_updated`).
- **JSON-RPC 2.0 / MCP JSONL:** Line-oriented UTF-8 JSON-RPC 2.0 over `\n`:
  ```json
  {"jsonrpc":"2.0","id":1,"method":"notify.send","params":{"topic":"esp32/temp","title":"Sensor alert","message":"Temp 42C","priority":5,"tags":["sensor"]}}
  ```
  Reply: `{"jsonrpc":"2.0","id":1,"result":{"id":1}}\n`
- **Subscribe (`notify.subscribe` / `remote-notify events [--as-locked-display] [--topic ...]`):**
  ```json
  {"jsonrpc":"2.0","id":2,"method":"notify.subscribe","params":{"locked_display":true,"topics":["infra/*"]}}
  ```
  Passing `"locked_display":true` registers an external display gateway (such as an `/ws/fval` ↔ `esp-xip-modules` bridge) as an active locked display so local Wayland popups suppress while it is connected.
- **MCP (`initialize`, `notifications/initialized`, `tools/list`, `tools/call`):**
  Connect any MCP stdio client (including Hermes Agent) over `remote-notify bridge` or `ssh-mesh`'s `/_m/proxy/mcp/notify`.

### 3. Locked Display Frame Sockets

- **`display.sock`** (`lock-common::display`): `4-byte big-endian u32 length (0..=4096)` followed by printable ASCII (`0x20..=0x7e` and `\n`).
- **`console-term.sock`** (`lock-common::term`): `1-byte tag` (`0x01` `DATA`, `0x02` `RESIZE`) + `4-byte big-endian u32 length` + payload (`DATA`: UTF-8/ANSI VT `<= 65536`; `RESIZE`: `rows: u16` BE, `cols: u16` BE). Pass explicitly via `--term-socket` / `term_socket = ...` when desired.

## Forwarding via `ssh-mesh`

Instead of embedding HTTP/TLS or app-specific webhook secrets, `remote-notify` forwards matching notifications as `TaggedRecord`s over UDS to `ssh-mesh`:

```ini
# ~/.config/remote-notify/config
forward_socket = $MESH_GATEWAY_SOCKET   # or /run/mesh/ssh-mesh.sock
forward_to = ntfy/alerts                # destination routed by ssh-mesh
forward_encoding = fval                 # fval | json-rpc (default: fval)
forward_all = false                     # true forwards everything by default

[topic=disk]
topic = infra/disk
forward = true

[priority>=4]
forward = hermes@hub                    # override `to` destination in TaggedRecord
```

`ssh-mesh` then enforces authn/authz, evaluates CEL rules on the typed `NotificationEvent` / `SendRequest` fields (e.g., `priority >= 4`), and translates to `ntfy` HTTP (`POST /<topic>`), MCP/Hermes, or remote mesh peers.

## Configuration Reference

`~/.config/remote-notify/config` (optional; Mako-style global keys and `[criteria]` sections):

```ini
inbox_dir = ~/.local/share/remote-notify/inbox
default_timeout_ms = 5000
max_popups = 5
popup_position = top-right
popup_width = 460
popup_scale = 2
strip_markup = true
store_transient = false
local_popups = true
auto_detect_locked_displays = true

# Optional SSH-forwarded passive display or raw-VT console-term sockets:
# display_socket = /tmp/forwarded/display.sock
# term_socket = /tmp/forwarded/console-term.sock

# Optional ssh-mesh UDS gateway / peer inbox forwarder:
# forward_socket = /run/mesh/ssh-mesh.sock
# forward_to = ntfy/alerts
# forward_encoding = fval
# forward_all = true
# forward_only = false

tmux_enabled = true
tmux_mode = message      # message | popup | off
tmux_timeout_ms = 4000
tmux_set_unread_option = true
tmux_when_locked = true

[transient=true]
store = false
tmux_mode = off
forward = false

[app=Signal priority>=4]
topic = chat/signal
timeout_ms = 0
```

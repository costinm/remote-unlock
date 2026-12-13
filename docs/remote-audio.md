# Remote audio, voice, and multi-protocol media mesh

Design for meshing heterogeneous microphones, speakers, Bluetooth endpoints, Spotify Connect, Slimproto, Wyoming satellites, `esp-xip-modules` hardware streams, and WebRTC/RTP hosts without locking into a single protocol or requiring PipeWire/GNOME on locked targets.

## Scope and design principles

- **Multi-protocol meshing (not one fixed protocol):** Devices and applications speak different protocols—RTP+Opus, bare 16 kHz PCM16 RTP, WebRTC (`WHIP`/`WHEP`), Wyoming, `esp-xip-modules` (encrypted QUIC / USB-over-IP hardware streams), Spotify Connect (`librespot`), Slimproto (`squeezelite`), and Bluetooth A2DP/HFP/LE Audio. The mesh converts at clean internal seams rather than forcing every device onto one stack.
- **No desktop audio stack required on locked/headless targets:** Keep PipeWire, WirePlumber, PulseAudio, and GNOME out of locked/greeter targets. Run static-musl Rust binaries (`remote-audio`, `mesh-mic`) or lean standalone daemons (`librespot`, `wyoming-satellite`) directly.
- **Simple internal audio seams:**
  - **Media / playback / WebRTC:** 48 kHz stereo PCM ↔ 20 ms Opus (`opus/48000/2`) or `librespot --backend pipe` PCM into RTP / WebRTC / Bluetooth A2DP (`nanoaudio-sbc`).
  - **Voice / mic routing / STT:** 16 kHz mono PCM16 (`320` samples / `20 ms`, `256 kbps`) inside `mesh-mic`, bridging cleanly between RTP UDP, Wyoming TCP, QUIC/USB-over-IP I2S bridges, PipeWire (`pw-record` / `libpipewire-module-rtp-source`), wake-word (`wyoming-openwakeword`), and local/cloud STT.
- **Opt-in everything:** Microphones stay off by default (`armed = false`), Bluetooth endpoints require explicit pairing/control, and lockers render live mic state (`MIC ARMED` / `MIC IN USE`) inside locker-owned chrome.

## Architecture overview

```text
Mic protocols (any combination -> mesh-mic MicRouter)        Output / playback protocols
  ESP32 (esp-xip-modules: QUIC I2S / RTP / Wyoming) ─┐        ┌─► PipeWire virtual mic (LLM / WebRTC calls)
  Wyoming TCP (Pi / wyoming-sat)  ───────────────────┼─► [ mesh-mic hub ] ──┼─► Wake gate (wyoming-openwakeword) -> STT
  Headset / Android / PipeWire (RTP / WHEP / stdin) ─┘   └─► Intercom / RTP sink
                                                              ┌─► [ remote-audio ] -> bt-bus -> BT A2DP/LE
Playback sources (master / room nodes)                        │
  PipeWire RTP+Opus / Browser WHIP / Slimproto ───────────────┼─► Local ALSA / PipeWire speakers
  Spotify Connect (librespot --backend pipe | alsa | pulse) ──┘
  Music Assistant (separate nix/music-assistant flake)
```

## Security model: private `bt-bus` and notification isolation

Do not expose `/run/dbus/system_bus_socket` (`0666`) or rely on D-Bus XML `<policy>` ACLs to isolate Bluetooth from sandboxed apps.

1. **Kernel VFS isolation for `bt-bus`:** Run a dedicated D-Bus broker (`bt-bus`, built on `busd`) socket-activated by `mesh-init` at `/run/mesh/bt-bus.sock` with `SocketMode = 0o660` and `SocketGroup = "audio"`. Only services in `audio` (such as `bluetooth` and `remote-audio`) can open the socket; `browser` is not in `audio` and gets kernel `EACCES` at `connect(2)`.
2. **Scoped environment:** Set `DBUS_SYSTEM_BUS_ADDRESS=unix:path=/run/mesh/bt-bus.sock` only for `bluetooth`, `remote-audio`, and any trusted BLE bridge.
3. **Desktop coexistence on `host6`:** `wireplumber` is PipeWire's session/policy manager inside `host6`'s unlocked `labwc` desktop session; by default it watches the system bus for `org.bluez` and claims A2DP endpoints itself. Keeping `bluetoothd` on private `bt-bus` stops desktop `wireplumber` from stealing headset audio or interfering with `remote-audio`.
4. **Namespace rule for `bluetoothd`:** Linux `AF_BLUETOOTH` checks `CAP_NET_ADMIN` against the initial namespace (`ns_capable`). Run `bluetoothd` in the host network/user namespace (never set `PrivateNetwork = true` or run inside a rootless user namespace).
5. **Notification isolation:** Never place `org.freedesktop.Notifications` on `bt-bus`. Desktop apps send notifications and must not reach `org.bluez`. Run notifications later on a separate UI bus or a dedicated single-interface `zbus` listener bridged to locked-screen overlays.

### Packaged `mesh-init` units

Opinionated units are packaged under `units/audio/` and installed to `/opt/remote-unlock/share/mesh-init/audio/`. They omit `User`/`Group` so `mesh-init` allocates persistent UIDs via `uidmap` and creates `/home/{bt-bus,bluetooth,remote-audio}` automatically (`ProtectHome = "read-only"` keeps `/home/bluetooth` accessible under `ReadWritePaths`):

```toml
# /opt/remote-unlock/share/mesh-init/audio/bt-bus.toml
[Service]
Type = "notify"
ExecStart = "/opt/remote-unlock/bin/bt-bus --allow-group audio"
SupplementaryGroups = ["audio"]
NoNewPrivileges = true
CapabilityBoundingSet = []

[Socket]
Accept = false
SocketMode = 0o660
SocketGroup = "audio"
ListenStream = "/run/mesh/bt-bus.sock"
```

```toml
# /opt/remote-unlock/share/mesh-init/audio/bluetooth.toml
[Service]
Type = "exec"
ExecStart = "/opt/ui/bin/bluetoothd -n"
SupplementaryGroups = ["audio"]
AmbientCapabilities = ["CAP_NET_ADMIN", "CAP_NET_BIND_SERVICE"]
CapabilityBoundingSet = ["CAP_NET_ADMIN", "CAP_NET_BIND_SERVICE"]
NoNewPrivileges = true
ProtectSystem = "strict"
ProtectHome = "read-only"
ReadWritePaths = ["/home/bluetooth"]
Restart = "on-failure"
RestartSec = "2s"

[Environment]
DBUS_SYSTEM_BUS_ADDRESS = "unix:path=/run/mesh/bt-bus.sock"
STATE_DIRECTORY = "/home/bluetooth"
```

```toml
# /opt/remote-unlock/share/mesh-init/audio/remote-audio.toml
[Service]
ExecStart = "/opt/remote-unlock/bin/remote-audio serve"
SupplementaryGroups = ["audio"]
NoNewPrivileges = true
CapabilityBoundingSet = []

[Socket]
Accept = false
SocketMode = 0o660
SocketGroup = "system"

[[Socket.Listen]]
Type = "stream"
Address = "/run/mesh/remote-audio.sock"
Name = "control"

[[Socket.Listen]]
Type = "datagram"
Address = "0.0.0.0:46000"
Name = "rtp"

[Environment]
DBUS_SYSTEM_BUS_ADDRESS = "unix:path=/run/mesh/bt-bus.sock"
STATE_DIRECTORY = "/home/bluetooth"
```

Owner install steps on the target (symlink the packaged units with `ln -sfn` so future `nix-initos push` updates take effect on `reload`; omit pre-creating `/home/bluetooth` so `mesh-init` allocates an unprivileged `bluetooth` UID in `uidmap` instead of running as root; copying or symlinking into `/home/system/etc/mesh-init` requires owner privileges because `bluetooth` uses `CAP_NET_ADMIN`):

```sh
ssh host6 '
  ln -sfn /opt/remote-unlock/share/mesh-init/audio/*.toml /home/system/etc/mesh-init/
  mesh mesh-init mesh-init reload
'
```

`bluetooth.toml` sets `STATE_DIRECTORY = "/home/bluetooth"` for BlueZ `5.87` directly, and `initos` bind-mounts `/z/c/home/bluetooth` onto `/var/lib/bluetooth` at boot once `/z/c/home/bluetooth` exists. To expose `/var/lib/bluetooth` consistently before rebooting:

```sh
ssh host6 'mkdir -p /var/lib/bluetooth && (grep -q " /var/lib/bluetooth " /proc/mounts || mount --bind /home/bluetooth /var/lib/bluetooth)'
```

**Phase 1 `busd` verification gate:** Smoke-test on `host6` must confirm (a) `bluetoothd -n` registers `org.bluez` on `bt-bus` (`busd`) cleanly and (b) `SCM_RIGHTS` FD passing works on `org.bluez.MediaTransport1.Acquire()`. If `busd` ever fails either check, swap `ExecStart` in `bt-bus.toml` to `/opt/ui/bin/dbus-daemon --nofork --config-file=...` behind the exact same `0660` socket.

## Master-driven Bluetooth discovery, pairing, and control

Expose a JSONL RPC server on `/run/mesh/remote-audio.sock` (proxied via `--host <ssh-host>`, `ssh-mesh`, or `ssh -L`), paired with thin CLI commands on the master:

```sh
remote-audio --host host6 pair                      # scan, auto-pick 1 audio device (or prompt if >1), pair, trust, connect A2DP
remote-audio --host host6 pair <addr> [--pin 0000]  # pair specific address (--no-auto-confirm, --no-trust optional)
remote-audio --host host6 test-tone                 # play a 2s 440Hz sine test tone over active A2DP sink
remote-audio --host host6 scan on|off
remote-audio --host host6 devices
remote-audio --host host6 confirm <addr> yes|no
remote-audio --host host6 trust|connect|disconnect|remove <addr>
remote-audio --host host6 volume <0..=127>
remote-audio --host host6 status
```

### Pairing agent (`org.bluez.Agent1`)

`remote-audio` registers one default agent (`DisplayYesNo`) via `org.bluez.AgentManager1.{RegisterAgent,RequestDefaultAgent}`:

1. `remote-audio pair` (with no address) powers the adapter (`Adapter1.Powered = true`), starts `StartDiscovery()`, waits (`--timeout 8` seconds), stops discovery, and filters unpaired audio headsets/speakers (A2DP Sink UUID `0000110b`, Headset/HFP UUIDs `00001108`/`0000111e`, Class of Device major class `0x04` Audio/Video, or `audio-*` icon).
   - **1 match:** automatically selects it and proceeds to pair.
   - **>1 matches:** prints a numbered list (and prompts `1..N` if interactive TTY).
   - **0 matches:** reports no unpaired audio device found and lists any other discovered devices.
2. When pairing `<addr>`, the daemon records `active_pair = Some(addr)` (with `auto_confirm = true`, `pin = "0000"` by default) and invokes `Device1.Pair()`.
3. Pairing callbacks:
   - **Just Works:** completes without prompt.
   - **`RequestConfirmation(device, passkey)`:** auto-confirms when `auto_confirm` is enabled for `active_pair`; with `--no-auto-confirm`, emits the 6-digit passkey and waits for `confirm <addr> yes|no`.
   - **`RequestPinCode` / `RequestPasskey`:** returns the configured PIN (`"0000"` default) for `active_pair`.
   - **Unsolicited inbound requests:** any pairing callback where `device` does not match `active_pair` is rejected immediately with `org.bluez.Error.Rejected`.
4. On success, `remote-audio` sets `Device1.Trusted = true` (unless `--no-trust`), connects `0000110b-0000-1000-8000-00805f9b34fb` (A2DP Sink), and relies on BlueZ persistence in `/home/bluetooth` (via `STATE_DIRECTORY`, also bind-mounted at `/var/lib/bluetooth` by `initos`).
5. Volume writes `org.bluez.MediaTransport1.Volume` (`0..=127` AVRCP absolute volume) when exposed by the peer, falling back to PCM scaling.

## Media pipeline and wire protocols

### Stage 1: RTP+Opus UDP (PipeWire master → remote)

- **Wire format:** Standard RFC 3550 RTP + RFC 7587 Opus (`opus/48000/2`, `rtp.ptime = 20`, dynamic payload type `96..=127`).
- **Master PipeWire sink:** Drop `~/.config/pipewire/pipewire.conf.d/remote-host6-bt.conf` on the master so Chrome and desktop apps see `"Remote: host6 Bluetooth"` as a normal output device:

```text
context.modules = [
  {
    name = libpipewire-module-rtp-sink
    args = {
      destination.ip   = "<host6-mesh-ip>"
      destination.port = 46000
      sess.media       = "opus"
      sess.name        = "Remote: host6 Bluetooth"
      rtp.ptime        = 20
      stream.props = {
        node.name        = "remote-host6-bt"
        node.description = "Remote: host6 Bluetooth"
      }
    }
  }
]
```

- **Remote receiver:** UDP datagram loop → RTP header parse (sequence, timestamp, SSRC, PT) → ~60 ms target jitter buffer (reorder + gap detection) → `opus-pure` / `opus-decoder` (with PLC on lost frames) → optional `rubato` PI-controlled adaptive resampler (compensating ±10–50 ppm clock drift from jitter-buffer fill level) → active `AudioSink`.

### Stage 2: WebRTC WHIP/WHEP (`str0m`)

Because WebRTC uses the same 48 kHz Opus RTP payload format, Stage 2 wraps the Stage 1 core rather than replacing it:

- **Remote signaling:** `POST /whip` (receive audio + future video track) and `POST /whep` (send optional remote mic + future display video) exposed behind `ssh-mesh` HTTP auth, negotiating SRTP+Opus (`a=rtpmap:111 opus/48000/2`, `useinbandfec=1`) plus an optional SCTP DataChannel for BT status/volume.
- **Master PipeWire bridge:** Point `libpipewire-module-rtp-sink` at `127.0.0.1:<port>` and run `remote-audio bridge` (`str0m` WHIP client) to forward Opus RTP payloads into SRTP without decoding/re-encoding (and feed `libpipewire-module-rtp-source` for return mic audio).
- **Direct browser client:** Minimal page served over `ssh-mesh` using `getDisplayMedia({audio: true, video: false})` (or `<audio>`) + WHIP/WHEP + BT scan/pair/volume controls, usable from Android or non-PipeWire browsers.

### Bluetooth A2DP Source (`BtA2dpSink`) and Spotify Connect (`librespot`)

1. Register `org.bluez.MediaEndpoint1` via `org.bluez.Media1.RegisterEndpoint` on `/org/bluez/hci0` for A2DP Source (`0000110a-0000-1000-8000-00805f9b34fb`, Codec `0x00` SBC: 44.1 / 48 kHz, Joint Stereo, bitpool `2..=53`).
2. When BlueZ calls `SetConfiguration(transport, props)`, call `org.bluez.MediaTransport1.Acquire()` to obtain `(OwnedFd, read_mtu, write_mtu)` — a direct kernel L2CAP socket FD.
3. Encode incoming PCM frames using pure-Rust `nanoaudio-sbc`, pack whole SBC frames up to `write_mtu` behind a 12-byte RTP header + 1-byte SBC frame-count header, and pace writes to the exact frame duration (`128 / 48000 = 2.667 ms` per SBC frame) using a monotonic deadline timer so controller buffers do not overrun.
4. **Spotify Connect (`librespot`):** Packaged standalone (`#librespot`) and inside `#voice-satellite` / `#voice-hub` (compiled with ALSA, PulseAudio, and `libmdns`, plus `devShells.<system>.audio` for native build deps). Runs directly against room ALSA/PipeWire speakers or pipes raw 44.1 kHz stereo PCM (`librespot --backend pipe`) into RTP/Bluetooth bridges.

## Remote microphone mesh (LLM voice input)

Single-user voice input across rooms, car, and mobile/embedded devices talking to an LLM (with intercom and WebRTC video calls sharing the same output mic seam). A hub-side mic router (`crates/mesh-mic`, see [mesh-mic README](../crates/mesh-mic/README.md)) selects across enabled mesh sources and exposes one clean mono speech stream (`libpipewire-module-rtp-source` virtual mic and/or raw PCM/RTP to STT/LLM). Laptop/ALSA onboard capture is deprioritized in favor of headsets, ESP32-like satellites, and old Android devices.

### Opt-in activation (off by default)

- Capture hardware stays closed on every node until explicitly enabled.
- The user selects which devices or rooms are armed for a session (`remote-audio mic enable <device|room...>`, `disable`, `list`, or UI toggles).

### Priority, movement handoff, and mixing

- **Headset priority:** Any enabled, active headset (Bluetooth HFP/LE Audio, USB/wired, or phone/car hands-free) always preempts ambient room mics, automatically falling back to room mics if disconnected, muted, or deselected.
- **Dynamic closest-mic selection:** Armed room mics stream mono speech (`opus/48000/1` 20 ms frames, or edge-VAD gated bursts with ~200 ms pre-roll on battery/ESP32 links) with per-frame VAD probability and speech-band SNR above an adaptive noise floor. As the user moves between rooms, the router picks the highest-SNR speech source with hysteresis (`+3–6 dB` margin held for `150–300 ms`) to avoid doorway ping-pong and crossfades (`15–30 ms`) on handoff.
- **Mixing vs. single-mic selection:** Never naively sum unsynchronized mics across hosts (clock drift and acoustic delay cause comb filtering that hurts ASR/LLM accuracy). Run phase-aligned beamforming/mixing *locally* on shared-clock arrays (ESP32 I2S/PDM arrays, laptop DMICs). Across hosts, default to winner-take-all + handoff crossfade; treat `GCC-PHAT` time-aligned combining as an optional later experiment only when two mics sit within `~2–3 dB` SNR.
- **Playback / TTS ducking:** Because the hub also routes output audio, duck or suppress room mics co-located with an active speaker, and use device-side AEC on Android/ESP32 where available.

### Locker and device live indicators

Lockers (`lock-wayland`, `lock-console`, `lock-greeter`) render mic state inside **locker-owned chrome** (never writable by passive/remote display senders):

| State | Locker chrome | ESP32 LED / ring | Android client | Meaning |
|---|---|---|---|---|
| **Off** | Hidden | Off | Stopped | Capture hardware closed |
| **`MIC ARMED`** | Dim badge | Dim | Foreground notification | Enabled in user's active set, listening/sending telemetry, not currently selected |
| **`MIC IN USE`** | Bright badge | Bright | Foreground notification + active badge | Currently selected (or in active mix) for LLM input; shifts as user moves |

- **Local read-only status bridge:** The master hub pushes `mic_focus` updates to armed nodes whenever the active source shifts. On Linux hosts, `remote-audio` publishes local mic state (`off` | `armed` | `in_use`, headset override reason, monotonic timestamp/TTL) to a local read-only state file/socket (`/run/mesh/remote-audio-mic.state`, group-readable by `ui`/locker; lockers keep zero network listeners).

### Mesh node profiles

| Contributor | Capture & preprocessing | Uplink format | Local indicator |
|---|---|---|---|
| **Linux host (`remote-audio` / `mesh-mic`)** | Deprioritized onboard ALSA (`AlsaDirectSource` later) or local PipeWire bridge (`pw-record \| mesh-mic send`) | `16 kHz` mono PCM16 RTP or WebRTC WHEP | Locker chrome (`MIC ARMED` / `MIC IN USE`) |
| **Headset (BT / USB / phone)** | Highest priority; PipeWire/Android host handles HFP/mSBC or LE Audio today and forwards to `mesh-mic`; native BlueZ `Profile1` + `BTPROTO_SCO` / `BTPROTO_ISO` (`lc3-codec`) later | `16 kHz` PCM16 RTP or `opus/48000/1` | Locker / phone badge |
| **ESP32 mic array / satellite (`esp-xip-modules`)** | On-chip I2S/PDM beamforming, NS, and VAD, or raw I2S/SPI/I2C stream to host over encrypted QUIC / USB-over-IP | `16 kHz` mono PCM16 over QUIC/USB-over-IP, UDP RTP, or Wyoming TCP (`--wyoming-bind`) | LED / ring (off / dim / bright) |
| **Old Android device** | Lightweight app or WebRTC WHEP page (`VOICE_COMMUNICATION` preset with hardware AEC/NS) | `16 kHz` RTP or `opus/48000/1` WebRTC | Foreground notification + screen badge |

#### Protocol fit: `esp-xip-modules`, Wyoming, and wake/STT

- **ESP32 (`esp-xip-modules`):** Managed outside this repo's flakes in `/ws/esp-xip-modules`. Either expose raw I2S/SPI/I2C hardware as encrypted QUIC streams / USB-over-IP directly to the Linux host (which feeds `mesh-mic send` / `remote-audio`), or add a lightweight protocol module (bare UDP RTP + JSON `FocusNotice`, or Wyoming TCP).
- **Wyoming (`--wyoming-bind` in `mesh-mic`):** JSONL header + binary `audio-chunk` over TCP (`ping`/`describe`/`audio-start`/`audio-chunk`/`audio-stop`). Very easy to ingest in ~150 lines of Rust and works out of the box with Pi `wyoming-satellite` nodes (note stock `wyoming-satellite` expects wake-word bursts unless configured for continuous streaming).
- **Hotword + STT (`#voice-hub` flake output):** `mesh-mic hub` streams the selected `16 kHz` stream to `wyoming-openwakeword` (`--wake-wyoming`), captures pre-roll + speech until silence hangover, and dispatches the utterance to either local STT (`whisper-cpp` `whisper-server`/`whisper-cli` via `mesh-stt`, or `--asr-wyoming` for `wyoming-faster-whisper`) or cloud STT (`mesh-stt openai|groq|gemini`).
- **Music Assistant:** Kept in a separate standalone flake at [nix/music-assistant/flake.nix](../nix/music-assistant/flake.nix) (`~2.5 GiB` unpacked) so the core `remote-unlock` and voice flakes stay small.

## `/ws/dmesh` (`lmesh-ble-hci`) coexistence

`lmesh-ble-hci` already separates data-plane L2CAP sockets from controller setup:

- `coc.rs` opens kernel `AF_BLUETOOTH` `BTPROTO_L2CAP` `SOCK_SEQPACKET` sockets (`BT_SECURITY_LOW`, dynamic PSM `0x0080..=0x00ff`).
- `mgmt.rs` runs a one-shot `HCI_CHANNEL_CONTROL` setup (`OP_SET_POWERED(1)`, `OP_SET_LE(1)`), accepting `STATUS_REJECTED_ALREADY` (`0x0b`), and `coc.rs` treats setup failure as non-fatal if another daemon already configured the controller.

Because `bluetoothd` uses `HCI_CHANNEL_CONTROL` rather than exclusive `HCI_CHANNEL_USER`, existing `CocBearer` connections coexist without rewriting `coc.rs` (hardware check: verify `bluetoothd` does not disconnect idle unbonded LE ACL links while pairing). When extending `dmesh` with BLE scanning, advertising, GATT (`CID 4`), or BLE bonding on hosts that run `bluetoothd`, talk to `bt-bus` (`org.bluez.{Adapter1,LEAdvertisingManager1,GattManager1}`), retaining `mgmt.rs` as fallback on `bluetoothd`-less hosts (matching `lmesh-wpa`).

## `host6` target environment and deploy workflow

Observed baseline on `host6`:

- **Kernel / hardware:** Linux 7.3.8 (`x86_64`), Intel AX201 Bluetooth (`8087:0026`) live at `/sys/class/bluetooth/hci0` (`btusb`, `btintel`, `bluetooth` loaded).
- **Preinstalled tools:** BlueZ `5.87` (`/opt/ui/bin/bluetoothd`), `dbus-daemon` `1.16.2` (`/opt/ui/bin/dbus-daemon`).
- **Audio device nodes:** `/dev/snd` currently contains only `timer` (`snd-soc-skl_hda_dsp.ko` is absent so `sof-hda-generic` binds without PCM nodes). For Phase 3 local ALSA, run `/opt/remote-unlock/bin/enable-host-audio` (from `scripts/enable-host-audio.sh`) as root to reload with `snd_intel_dspcfg dsp_driver=1` (legacy HDA speakers/headphones/HDMI; onboard DMICs still need `CONFIG_SND_SOC_INTEL_SKL_HDA_DSP_GENERIC_MACH`).
- **Persistence:** `initos` (`src/boot.rs`) bind-mounts `/z/c/home/bluetooth` onto `/var/lib/bluetooth` at pivot when `/z/c/home/bluetooth` exists, and `bluetooth.toml` also sets `STATE_DIRECTORY = "/home/bluetooth"` for BlueZ `5.87` so headset link keys persist under `/home/bluetooth` across reboots and read-only rootfs updates.

Build static-musl binaries locally and deploy via the InitOS workflow ([desktop operations](desktop-operations.md)):

```sh
nix build .#default -o target/profile/remote-unlock
nix-initos push host6 remote-unlock
ssh host6 'mesh mesh-init mesh-init reload'
```

## Implementation phases, crate stack, and TODO

### Phase 1 — Bluetooth MVP
- Smoke-test `bt-bus` (`busd 0.8.0`) + `/opt/ui/bin/bluetoothd -n` on `host6` (`org.bluez` startup + `Acquire()` FD passing).
- Add `crates/remote-audio` to the workspace: `bt-bus`, `zbus` `Agent1` (master discovery/pairing) + `MediaEndpoint1` (`nanoaudio-sbc`) + Stage 1 RTP+Opus UDP receiver (`opus-decoder`).
- Test end-to-end from master PipeWire `module-rtp-sink` through `host6` to the nearby headset.

### Phase 2 — WebRTC (`str0m`)
- Add `POST /whip` and `POST /whep` endpoints via `str0m` sharing the same Opus/sink traits.
- Add `remote-audio bridge` (zero-transcode localhost PipeWire-RTP ↔ WHIP) and minimal browser control/capture UI over `ssh-mesh`, laying the transport base for video display streaming.

### Phase 3 — TODO (rough design)
- **Remote microphone mesh (LLM voice input / WebRTC / intercom):**
  1. Prototype live in [crates/mesh-mic](../crates/mesh-mic/README.md) (`MicRouter`, UDP RTP+hello, Wyoming TCP ingest, `libpipewire-module-rtp-source` output, and `lock-wayland --mic-state` `MIC ARMED` / `MIC IN USE` badge).
  2. `esp-xip-modules` integration (I2S-over-QUIC / USB-over-IP bridge or direct UDP RTP/Wyoming module) and old Android (`VOICE_COMMUNICATION`) contributors + playback-aware TTS ducking.
  3. Bluetooth headset direct uplink on headless hosts (`Profile1`/HFP or LE Audio CIS/LC3) + optional `GCC-PHAT` combining; laptop/ALSA onboard capture (`AlsaDirectSource`) deferred to last or omitted.
- **Notification daemon:** Separate UI-bus or standalone `zbus` `org.freedesktop.Notifications` receiver feeding locked-screen/TV overlays.

### Candidate static-musl Rust crates

| Crate | Role | Notes |
|---|---|---|
| `zbus` (`6.6`) | Pure-Rust D-Bus client/server | Supports `OwnedFd` / `SCM_RIGHTS` for `Acquire()` |
| `busd` (`0.8.0`) | Pure-Rust D-Bus broker | Wrapped by `bt-bus` binary; verify with `bluetoothd` + FD passing |
| `nanoaudio-sbc` (`0.1.1`) | A2DP SBC encoder | Pure Rust, `no_std`, block-based `SbcEncoder` |
| `opus-decoder` (`0.1.1`) | Opus decode + PLC | Pure Rust (`#![forbid(unsafe_code)]`), avoids `libopus` C linking |
| `rubato` | Adaptive resampler | Pure Rust PI clock-drift compensation |
| `str0m` | WebRTC (ICE/DTLS/SRTP/SCTP) | Sans-I/O pure Rust; powers Phase 2 WHIP/WHEP + video |
| `lc3-codec` | LE Audio LC3 codec | Pure Rust, `no_std`, Phase 3 LE Audio CIS |

## Related documents

- [Architecture and threat model](architecture.md)
- [Passive and remote displays](remote-display.md)
- [Experimental console sharing](console-sharing.md)
- [Desktop operations](desktop-operations.md)

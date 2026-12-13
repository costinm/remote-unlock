# `mesh-mic`

Multi-protocol remote microphone router, wake-word gate, STT dispatcher, and bridge prototype (`crates/mesh-mic`).

The mesh is **protocol-agnostic**: each device uses whatever protocol fits it best (UDP RTP, Wyoming TCP, `esp-xip-modules` I2S-over-QUIC/USB-over-IP or RTP modules, PipeWire, WebRTC) and adapts at a simple `16 kHz` mono PCM16 seam into `MicRouter`, while playback nodes can speak RTP, WebRTC, Bluetooth A2DP, Spotify Connect (`librespot`), Slimproto, or Music Assistant (`nix/music-assistant`).

## Seams

```text
UDP RTP+hello (:46100) ────────┐
Wyoming TCP (--wyoming-bind) ──┼─► MicRouter (off by default, headset priority, SNR hysteresis, 20 ms crossfade)
Host bridge (stdin -> send) ───┘         │
                                         ├─► Continuous RTP out (--rtp-out -> PipeWire libpipewire-module-rtp-source)
                                         ├─► Wyoming wake gate (--wake-wyoming -> wyoming-openwakeword)
                                         │     └─► Utterance -> Wyoming ASR (--asr-wyoming) OR --stt-cmd (mesh-stt)
                                         └─► Locker state (/run/mesh/remote-audio-mic.state -> lock-wayland)
```

- **Canonical wire format:** 16 kHz mono 16-bit PCM (`320` samples / `20 ms` frame, `256 kbps` uncompressed over LAN). Optional `--rtp-out-rate 48000` upsamples for standard 48 kHz PipeWire/RTP sinks.
- **Zero-config discovery, off by default:** Senders announce themselves (`HelloPacket` over UDP or Wyoming `audio-start`), start `armed = false`, and audio is dropped until enabled via `mesh-mic enable`.
- **Priority:** `pin` (intercom) > armed `headset` > highest speech-band SNR room mic (`+4 dB` hysteresis for `240 ms`).

## Nix flake outputs (opt-in, `x86_64-linux` and `aarch64-linux`)

`#default` (`remote-unlock`) stays lean static-musl binaries (`mesh-mic` included). Voice and media tools are separate opt-in bundles:

| Output | Contents | Use on |
|---|---|---|
| `#voice-satellite` | `mesh-mic`, `wyoming-satellite`, `librespot` | Raspberry Pis / Linux room nodes (voice satellite + Spotify Connect speaker) |
| `#voice-hub` | `mesh-mic`, `wyoming-openwakeword`, `whisper-cpp` (`whisper-cli`, `whisper-server`), `librespot`, `curl`, `mesh-stt` | Linux hub host (~400 MiB) |
| `#librespot` | `librespot` (`0.8.0`, ALSA + PulseAudio + `libmdns`) | Standalone Spotify Connect speaker daemon |
| `nix/music-assistant` (separate flake) | `music-assistant` (`mass`, ~2.5 GiB unpacked) | Standalone multi-protocol music server (`nix run path:nix/music-assistant`) |
| `devShells.<system>.audio` | `cargo`, `rustc`, `pkg-config`, `openssl`, `alsa-lib`, `libpulseaudio`, `librespot`, `pipewire` | Building/hacking Rust audio & `librespot` from source |

## Hotword + local/cloud STT setup

Start local hotword (`wyoming-openwakeword`) and optional local Whisper server (`whisper-cpp`):

```sh
wyoming-openwakeword --uri tcp://127.0.0.1:10400 --preload-model hey_jarvis &

# Local STT option A: whisper-cpp server (download ggml-base.en.bin once)
whisper-cpp-download-ggml-model base.en
whisper-server -m ggml-base.en.bin --host 127.0.0.1 --port 8080 &
```

Run `mesh-mic hub` with wake-word gating and local or cloud STT:

```sh
# Local whisper-server:
mesh-mic hub \
  --wake-wyoming 127.0.0.1:10400 --wake-model hey_jarvis \
  --stt-cmd "mesh-stt local-server" \
  --transcript-out /tmp/transcripts.jsonl \
  --state-file /tmp/mic.state

# Cloud STT (OpenAI / Groq / Gemini):
export OPENAI_API_KEY=...   # or GROQ_API_KEY / GEMINI_API_KEY
mesh-mic hub --wake-wyoming 127.0.0.1:10400 --stt-cmd "mesh-stt openai"

# External Wyoming ASR (e.g. wyoming-faster-whisper):
mesh-mic hub --wake-wyoming 127.0.0.1:10400 --asr-wyoming 127.0.0.1:10300

# Manual push-to-talk wake trigger (even without wyoming-openwakeword):
mesh-mic wake
```

While `--wake-wyoming` is active, armed mics show **`MIC ARMED`** on the locker until the hotword (or `mesh-mic wake`) fires, flipping to **`MIC IN USE`** for the spoken utterance.

## Quick local demo (without hotword / WebRTC call mode)

```sh
mesh-mic hub --rtp-bind 127.0.0.1:46100 --wyoming-bind 127.0.0.1:10401 --control-socket /tmp/mesh-mic.sock --rtp-out 127.0.0.1:46050 --state-file /tmp/mic.state
lock-wayland run --mic-state /tmp/mic.state

mesh-mic send --hub 127.0.0.1:46100 --id office-esp32 --room office --kind array --test-tone 600 --gain-db -16
mesh-mic send --hub 127.0.0.1:46100 --id kitchen-esp32 --room kitchen --kind array --test-tone 500 --gain-db -26
mesh-mic send --hub 127.0.0.1:46100 --id bt-headset --room mobile --kind headset --test-tone 700 --gain-db -20

mesh-mic enable --socket /tmp/mesh-mic.sock office kitchen
mesh-mic status --socket /tmp/mesh-mic.sock
mesh-mic enable --socket /tmp/mesh-mic.sock bt-headset   # headset preempts rooms
mesh-mic disable --socket /tmp/mesh-mic.sock all
```

## Real headset / PipeWire bridge

```sh
pw-record --rate 16000 --channels 1 --format s16 - \
  | mesh-mic send --hub <hub-ip>:46100 --id bt-headset --room mobile --kind headset --gate-on-armed
```

Expose the hub's selected stream (`--rtp-out 127.0.0.1:46050`) as a virtual Linux mic for LLMs and WebRTC calls (`~/.config/pipewire/pipewire.conf.d/mesh-mic-source.conf`):

```text
context.modules = [
  {
    name = libpipewire-module-rtp-source
    args = {
      local.ifname = "lo"
      source.ip = "127.0.0.1"
      source.port = 46050
      sess.latency.msec = 40
      audio.format = "S16BE"
      audio.rate = 16000
      audio.channels = 1
      stream.props = {
        node.name = "mesh-mic-input"
        node.description = "Mesh Mic (Active Room/Headset)"
        media.class = "Audio/Source"
      }
    }
  }
]
```

## Pi and ESP32 (`esp-xip-modules`) integration

- **Raspberry Pi (`#voice-satellite`):** Run `wyoming-satellite` pointing at `mesh-mic hub --wyoming-bind 0.0.0.0:10401`, or pipe `arecord`/`pw-record` into `mesh-mic send`.
- **ESP32 (`esp-xip-modules`):** Firmware and ESP tooling live in `/ws/esp-xip-modules` (no ESPHome flakes here). An ESP32 module can either:
  - Expose raw hardware peripherals (I2S mic/DAC, SPI, I2C) as encrypted QUIC streams or USB-over-IP to the Linux host (piped into `mesh-mic send` / `remote-audio`), or
  - Speak a lightweight mesh protocol directly: 12-byte RFC 3550 RTP headers (`V=2`, `PT=97` `s16le` or `PT=96` `s16be`, 16 kHz mono) + `640` bytes PCM16 every `20 ms`, plus periodic JSON hello `{"hello":true,"id":"kitchen-esp32","room":"kitchen","kind":"array","ssrc":12345,"notify_port":46101}` (with `FocusNotice` JSON returned to drive the status LED).

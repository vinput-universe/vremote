<div align="center">

<img src="data/icons/hicolor/scalable/apps/vremote-gui.svg" width="96" height="96" alt="">

# vremote

**General-purpose Linux voice remote daemon, persistent PipeWire virtual microphone, CLI, and native visual configurator**

[![License](https://img.shields.io/github/license/vinput-universe/vremote)](LICENSE)
[![CI](https://github.com/vinput-universe/vremote/actions/workflows/ci.yml/badge.svg)](https://github.com/vinput-universe/vremote/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/vinput-universe/vremote)](https://github.com/vinput-universe/vremote/releases)
[![Registry](https://img.shields.io/badge/profiles-vinput--registry-38bdf8)](https://github.com/vinput-universe/vinput-registry)

[English](README.md) | [中文](README_zh.md)

</div>

## Overview

Most Bluetooth and USB voice remotes (such as Xiaomi Mi Bluetooth Voice Remote 2 / Android TV Voice remotes) transmit microphone audio over proprietary GATT / HID protocols instead of standard USB Audio or Bluetooth HFP, so Linux cannot recognize them as microphones out of the box.

`vremote` solves this cleanly for the entire Linux desktop ecosystem:

- **Persistent PipeWire Virtual Microphone (`vremote`)** — exposes a single, always-available `16 kHz / mono / S16_LE` `Audio/Source` node (`vremote`) that works with any Linux application (meetings, voice chat, OBS, browsers, ASR engines) without disconnecting when a remote sleeps.
- **ATVV v0.4 & v1.0 BLE Voice Decoding** — native BlueZ GATT streaming, IMA-ADPCM decoding (8 kHz upsampling & 16 kHz native), per-device gain, and multi-device arbitration.
- **Programmable Gestures & Raw Key Remapping** — exclusive `evdev` capture with single tap, double tap, hold, and chords; outputs standard Linux keys via `/dev/uinput`, shell commands, or microphone actions.
- **Zero `input` Group Required** — strict per-device `udev TAG+="uaccess"` whitelist generated from synced profiles (`vremote udev generate`), never exposing your keyboard to unprivileged users.
- **Native Visual Configurator (`vremote-gui`)** — lightweight CPU-rendered Rust UI (`winit` + `softbuffer` + `resvg` + `freetype`/`fontconfig` + `AccessKit`) with vector-exact SVG button silhouettes, real-time button/audio feedback, native Wayland (`zwlr_layer_shell_v1` / `wl_keyboard`) & X11 (`x11rb`) raw `evdev` keycode capture, and built-in profile library sync.
- **Optional `vinput` Linkage** — a single toggle (`vinput_sync`, also bindable to any remote button) streams decoded 16 kHz PCM directly to `org.vinput.Daemon.TranscribeStream` for zero-hop voice typing.
- **Cloud Device Registry** — device profiles, vector SVGs, and i18n catalogs are maintained upstream in [`vinput-universe/vinput-registry`](https://github.com/vinput-universe/vinput-registry) with multi-mirror fallback and SHA-256 verification.

## Architecture

| Crate / Binary | Role |
|---|---|
| `vremote-core` | Versioned profile parser, device fingerprinting, IMA-ADPCM decoder, gesture FSM, udev rule generator, i18n |
| `vremote-dbus` | Typed Session D-Bus contract (`org.vremote.Daemon` / `/org/vremote/Daemon`) |
| `vremote-daemon` | Background service: BlueZ ATVV, PipeWire virtual mic, `evdev`/`uinput`, D-Bus server, local override persistence |
| `vremote` (`vremote-cli`) | Command-line tool for daemon status, device control, registry sync, and udev rule generation |
| `vremote-gui` | Native visual configurator (Wayland & X11, CPU-rendered) |

## Installation

### Arch Linux

Download `.pkg.tar.zst` from [GitHub Releases](https://github.com/vinput-universe/vremote/releases/latest) (or install via AUR `vremote-bin`):

```bash
sudo pacman -U vremote-*.pkg.tar.zst
```

### Fedora / openSUSE

Download `.rpm` from [GitHub Releases](https://github.com/vinput-universe/vremote/releases/latest) (or enable COPR):

```bash
sudo dnf install ./vremote-*.rpm
```

### Ubuntu / Debian

Download `.deb` from [GitHub Releases](https://github.com/vinput-universe/vremote/releases/latest):

```bash
sudo apt install ./vremote_*.deb
```

### Build from Source

Requires Rust >= 1.95 (managed via `mise.toml`) and Linux development headers (`pipewire`, `dbus`, `wayland`, `xcb`, `xkbcommon`, `xkbcommon-x11`, `fontconfig`, `freetype2`, `clang`).

```bash
git clone https://github.com/vinput-universe/vremote.git
cd vremote
mise install
mise exec -- cargo build --release --workspace
```

## Quick Start

1. **Sync upstream remote profiles & SVGs** (with SHA-256 verification):
   ```bash
   vremote profile sync
   vremote profile list
   ```

2. **Install per-device `udev` `uaccess` whitelist** (no `input` group needed):
   ```bash
   vremote udev generate
   sudo vremote udev install
   ```

3. **Open the configurator** (`vremote-gui`) and turn on **Start service at login** in the lower right. This starts the daemon now and at future desktop logins. Turning it off keeps the current session running. For one session, click **Start now**. These controls require the installed systemd user service. The equivalent command to enable it is `systemctl --user enable --now vremote-daemon.service`.

4. **Record a key** by pressing it, including Esc alone or as part of a shortcut. Click **Cancel** or outside the dialog to keep the previous binding.

## CLI Reference

```bash
vremote daemon status                          # Show daemon, PipeWire node, and vinput_sync status
vremote daemon reload                          # Reload configuration
vremote device list                            # List discovered/connected remotes
vremote device info <instance_id>              # Inspect device fingerprint, battery, and profile
vremote device set-profile <id> <profile_id>   # Override profile (or "auto" to restore auto-match)
vremote device set-gain <id> <db>              # Adjust per-device microphone gain (-12.0..+18.0 dB)
vremote profile sync                           # Sync profiles, SVGs, and i18n from vinput-registry
vremote profile list                           # List locally synced profiles
vremote profile info <profile_id>              # Show profile match rules and bindings
vremote udev generate                          # Print 99-vremote.rules to stdout
sudo vremote udev install                      # Write /etc/udev/rules.d/99-vremote.rules and reload udev
```

All commands support `-j` / `--json` for machine-readable output.

## Adding a New Remote

Device profiles and vector SVGs live in [`vinput-universe/vinput-registry`](https://github.com/vinput-universe/vinput-registry) under `resources/remotes/<vendor>/<model>/`:

- `profile.toml` — hardware match rules (`vid`/`pid`/`version`/`model_number`/`service_uuid`), audio transport/codec, button evdev map, and default bindings
- `layout.svg` — clean vector layout (no `<script>`, `<foreignObject>`, or `<text>`) with `id="btn-<button_id>"` groups

Remote index entries and profiles require `schema_version = "0.2.0"`. This marks the first release using the format. Keep it unchanged for software-only fixes. Local instance files record the current schema on save. A missing or different version does not block loading. Sync replaces the registry cache only. Restart the daemon to use the new profiles.

PRs for new remotes are welcome in `vinput-registry`!

## License

[GPL-3.0-or-later](LICENSE)

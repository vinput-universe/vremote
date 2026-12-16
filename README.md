# vinput-remote

Multi-device Linux voice remote daemon, persistent unified PipeWire virtual microphone, and native GPU button/gesture configurator (GPUI + `usvg`).

Part of the **vinput-universe** ecosystem; cloud device profiles and i18n dictionaries are hosted in [`vinput-registry`](https://github.com/vinput-universe/vinput-registry).

## Workspace Layout

- `crates/vinput-remote-core` — profile schema, i18n loader, gesture FSM, ATVV ADPCM decoder, `udev` rule generator
- `crates/vinput-remote-dbus` — shared Session D-Bus contract (`org.vinput.Remote1`)
- `crates/vinput-remote-daemon` — BlueZ + PipeWire virtual mic + `evdev`/`uinput` daemon
- `crates/vinput-remote-cli` — CLI (`vinput-remote`)
- `crates/vinput-remote-gui` — GPUI + `usvg` visual configurator

## Development Quickstart

```bash
mise trust
mise run hooks-install
mise run ci
```

See [docs/spec.md](docs/spec.md) for the full protocol and architecture specification.

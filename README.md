# vremote

Multi-device Linux voice remote daemon, persistent unified PipeWire virtual microphone, and native GPU button/gesture configurator (GPUI + `usvg`).

Part of the **vinput-universe** ecosystem; cloud device profiles and i18n dictionaries are hosted in [`vinput-registry`](https://github.com/vinput-universe/vinput-registry).

## Workspace Layout

- `crates/vremote-core` — profile schema, i18n loader, gesture FSM, ATVV ADPCM decoder, `udev` rule generator
- `crates/vremote-dbus` — shared Session D-Bus contract (`org.vremote.Daemon`)
- `crates/vremote-daemon` — BlueZ + PipeWire virtual mic + `evdev`/`uinput` daemon
- `crates/vremote-cli` — CLI (`vremote`)
- `crates/vremote-gui` — GPUI + `usvg` visual configurator

## Development Quickstart

```bash
mise trust
mise run hooks-install
mise run ci
```

See [docs/spec.md](docs/spec.md) for the full protocol and architecture specification.

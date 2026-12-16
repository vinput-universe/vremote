# Coding Standards

Tailored for `vinput-remote` (Rust 2024 workspace + PipeWire + BlueZ + evdev/uinput + GPUI).

## 1. Crate & Dependency Discipline

- Keep `vinput-remote-core` **pure and unit-testable without hardware**: no BlueZ, PipeWire, `evdev`, or GPUI dependencies.
- Keep `vinput-remote-dbus` **contract-only**: D-Bus types, signals, and proxy/interface traits shared by daemon, CLI, and GUI.
- Business logic (profile matching, i18n fallback, gesture FSM, ADPCM decoding, udev rendering) belongs in `core`, not inside daemon event loops or GUI views.

## 2. Error Handling & Safety

- Workspace lints deny `unsafe_code`, `clippy::unwrap_used`, `clippy::expect_used`, `clippy::panic`, and `clippy::dbg_macro`.
- Library crates (`core`, `dbus`) return typed errors (`thiserror`) and never print to stdout/stderr (enforced by `ast-grep`).
- Binary crates (`daemon`, `cli`, `gui`) use structured logging (`tracing`) and propagate errors cleanly at boundaries.
- Any unavoidable FFI `unsafe` (if ever required) must be isolated into a tiny, documented module with a `// SAFETY:` invariant comment.

## 3. Concurrency, Audio & Real-Time Rules

- **Dedicated PipeWire OS thread**: PipeWire's `MainLoopRc` is `!Send` and lives on its own OS thread. Communicate with Tokio tasks via lock-free/bounded ring buffers — never acquire blocking mutexes, allocate, or perform I/O inside the PipeWire process callback.
- **Persistent virtual mic**: configure `node.pause-on-idle = false` and `node.suspend-on-idle = false`; output silence when idle so downstream applications never lose their microphone on remote sleep/switch.
- **Never block async executors**: `std::thread::sleep` is banned in `vinput-remote-daemon` (enforced by `ast-grep`).

## 4. Hardware, Hotplug & Security

- **Instance identity**: always key runtime state by `instance_id = "<bus>:<vid>:<pid>:<uniq_or_serial>"`, never by transient `/dev/input/eventN` paths.
- **Reconnection resilience**: treat BLE sleep/disconnect and `evdev` node re-numbering as normal lifecycle events, not fatal errors.
- **Least privilege**: `udev` rules must match exact `id/bustype`, `id/vendor`, `id/product` with `TAG+="uaccess"`. Never instruct users to join the `input` group.

## 5. Internationalization & UI

- `profile.toml` and `layout.svg` must contain **zero hardcoded localized text**.
- Resolve display strings via `en_US` → system locale → `~/.config/vinput-remote/i18n/<locale>.json` (device titles `<id>.title`, button labels `<id>.button.<btn>` → `remote.button.<btn>` → `<btn>`).
- Keep complexity thresholds enforced by `clippy.toml` (`cognitive_complexity <= 15`, `too_many_lines <= 80`).

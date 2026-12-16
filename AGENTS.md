# vinput-remote Agent Guide

Routing index for `vinput-remote`. Detailed conventions live behind the pointers below.

> Language: reply in the user's conversational language.

## Crate Boundaries

- `crates/vinput-remote-core/` — pure domain types, `profile.toml` schema, `vinput-registry` i18n loader, gesture FSM, audio codecs (ATVV IMA-ADPCM), `udev` rule generator (no I/O daemon runtime)
- `crates/vinput-remote-dbus/` — shared Session D-Bus contract (`org.vinput.Remote` / `org.vinput.Remote1`)
- `crates/vinput-remote-daemon/` — background service: BlueZ (`bluer`), PipeWire virtual mic thread, `evdev`/`uinput` grab & injection, D-Bus server
- `crates/vinput-remote-cli/` — CLI (`sync`, `generate-udev`, `list`, `status`, `learn`)
- `crates/vinput-remote-gui/` — native GPU configurator (GPUI + `usvg`)

## Hard Invariants

1. **No WebView / No Python / No `input` Group** — native Rust + GPUI only; hardware access is granted strictly via per-device `udev TAG+="uaccess"` rules.
2. **Upstream Registry Single Source of Truth** — cloud device profiles, `layout.svg`, and `i18n/<locale>.json` live in `vinput-universe/vinput-registry` (`registry/remotes.json`, `resources/remotes/`). Never hardcode localized display strings in `profile.toml` or `layout.svg`.
3. **Zero Panics in Production** — `unwrap_used`, `expect_used`, `panic`, and `unsafe_code` are denied workspace-wide (tests may opt in with `#[allow(...)]` only where appropriate).
4. **Local Verification Before Commit** — run `mise run check:changed` (fast hooks) and `mise run ci` (`check` + `clippy` + `test`) locally before finishing a task.

## Pointers

| Topic | Document |
| --- | --- |
| Protocol & Architecture Spec | `docs/spec.md` |
| Rust & Systems Coding Standards | `CODING_STANDARDS.md` |
| Domain Vocabulary | `GLOSSARY.md` |

# Glossary

Canonical terminology for `vinput-remote` and its `vinput-registry` integration.

| Term | Meaning |
| --- | --- |
| **Profile** | Read-only hardware model definition (`profile.toml` + `layout.svg`) shared by all remotes of the same VID:PID, hosted in `vinput-registry` under `resources/remotes/<vendor>/<name>/`. |
| **Instance** (`instance_id`) | A specific physical remote discovered at runtime, uniquely identified by `<bus>:<vid>:<pid>:<uniq_or_serial>` (e.g. `bluetooth:2717:32b8:e8:55:40:e1:12:2d`). |
| **User Override** | Local user-editable bindings, layers, and per-device `gain_db` stored under `~/.config/vinput-remote/instances/`. |
| **Registry** | Upstream `vinput-universe/vinput-registry` repository (`registry/remotes.json` + `i18n/<locale>.json`). |
| **ATVV** | Google Android TV Voice over BLE GATT protocol (`ab5e0001-...`), streaming IMA/DVI ADPCM frames over RX/CTL notifications. |
| **Grab** (`EVIOCGRAB`) | Exclusive `evdev` capture preventing raw remote keys (e.g. `KEY_POWER`) from leaking to the desktop while `vinput-remote-daemon` translates gestures into `uinput` or D-Bus actions. |
| **Virtual Mic** | Persistent PipeWire `Audio/Source` node (`vinput_remote`, 16kHz mono S16_LE) shared across all connected remotes and all Linux desktop applications. |
| **Gesture** | Interpreted button interaction: `tap`, `double_tap`, `hold`, or `chord` (e.g. `home+right`). |
| **Layout SVG** | Single-file `layout.svg` parsed by `usvg` with semantic element IDs (`body`, `btn-<button_id>`, `mic-hole`, `led-status`) and zero embedded localized `<text>`. |
| **Learn Mode** | Temporary daemon mode (`SetLearnMode`) that suspends action execution and forwards raw `evdev` keycodes to the GUI for interactive button mapping. |
| **`uaccess`** | `systemd-logind` dynamic ACL (`TAG+="uaccess"`) granting active-seat access only to whitelisted remote `event*`/`hidraw*` nodes and `/dev/uinput`, without the `input` group. |

//! Background daemon managing Bluetooth/USB remotes, PipeWire virtual mic,
//! evdev/uinput gesture translation, and the `org.vinput.Remote1` D-Bus service.

fn main() {
    println!(
        "vinput-remote-daemon (schema v{}, bus {})",
        vinput_remote_core::PROFILE_SCHEMA_VERSION,
        vinput_remote_dbus::BUS_NAME,
    );
}

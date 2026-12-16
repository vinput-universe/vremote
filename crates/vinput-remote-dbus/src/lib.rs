//! Shared Session D-Bus contract (`org.vinput.Remote` / `org.vinput.Remote1`)
//! between `vinput-remote-daemon`, `vinput-remote-cli`, and `vinput-remote-gui`.

/// Well-known Session D-Bus service name.
pub const BUS_NAME: &str = "org.vinput.Remote";

/// Primary D-Bus object path.
pub const OBJECT_PATH: &str = "/org/vinput/Remote1";

/// Primary D-Bus interface name.
pub const INTERFACE_NAME: &str = "org.vinput.Remote1";

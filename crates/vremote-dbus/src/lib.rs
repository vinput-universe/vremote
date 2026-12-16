//! Shared Session D-Bus contract (`org.vremote.Daemon`)
//! between `vremote-daemon`, `vremote-cli`, and `vremote-gui`.

/// Well-known Session D-Bus service name.
pub const BUS_NAME: &str = "org.vremote.Daemon";

/// Primary D-Bus object path.
pub const OBJECT_PATH: &str = "/org/vremote/Daemon";

/// Primary D-Bus interface name.
pub const INTERFACE_NAME: &str = "org.vremote.Daemon";

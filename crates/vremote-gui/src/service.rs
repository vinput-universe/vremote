//! Manage the installed systemd user unit independently of the daemon's D-Bus API.

use std::process::Output;
use std::time::Duration;

use tokio::process::Command;
use tokio::time::timeout;

const UNIT: &str = "vremote-daemon.service";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceAction {
    Check,
    Start,
    Autostart(bool),
}

impl ServiceAction {
    fn args(self) -> &'static [&'static str] {
        match self {
            Self::Check => &["is-enabled"],
            Self::Start => &["start"],
            Self::Autostart(true) => &["enable", "--now"],
            // Keep the current microphone and remote session alive.
            Self::Autostart(false) => &["disable"],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceStatus {
    Ready { enabled: bool, failed: bool },
    Missing,
    Masked,
    Unavailable,
}

fn parse_status(state: &str, action: ServiceAction, success: bool) -> ServiceStatus {
    // `is-enabled` also exits successfully for some non-persistent states.
    let enabled = match state.trim() {
        "enabled" => true,
        "disabled" | "enabled-runtime" | "linked" | "linked-runtime" => false,
        "not-found" => return ServiceStatus::Missing,
        "masked" | "masked-runtime" => return ServiceStatus::Masked,
        _ => return ServiceStatus::Unavailable,
    };
    let failed = !success || matches!(action, ServiceAction::Autostart(want) if want != enabled);
    ServiceStatus::Ready { enabled, failed }
}

async fn systemctl(action: ServiceAction) -> Option<Output> {
    let mut cmd = Command::new("systemctl");
    cmd.args(["--user", "--no-ask-password"])
        .args(action.args())
        .arg(UNIT)
        .kill_on_drop(true);
    timeout(Duration::from_secs(10), cmd.output())
        .await
        .ok()?
        .ok()
}

pub async fn execute(action: ServiceAction) -> ServiceStatus {
    let success = action == ServiceAction::Check
        || systemctl(action).await.is_some_and(|o| o.status.success());
    // Enabling can succeed even when starting fails. Always read back the real state.
    let Some(output) = systemctl(ServiceAction::Check).await else {
        return ServiceStatus::Unavailable;
    };
    parse_status(&String::from_utf8_lossy(&output.stdout), action, success)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn autostart_only_starts_when_enabling() {
        assert_eq!(ServiceAction::Autostart(true).args(), ["enable", "--now"]);
        assert_eq!(ServiceAction::Autostart(false).args(), ["disable"]);
        assert_eq!(ServiceAction::Start.args(), ["start"]);
    }

    #[test]
    fn distinguishes_persistent_enablement_and_unavailable_units() {
        let check = |state| parse_status(state, ServiceAction::Check, true);
        assert_eq!(
            check("enabled\n"),
            ServiceStatus::Ready {
                enabled: true,
                failed: false
            }
        );
        assert_eq!(check("enabled-runtime"), check("disabled"));
        assert_eq!(check("not-found"), ServiceStatus::Missing);
        assert_eq!(check("masked"), ServiceStatus::Masked);
        assert_eq!(check(""), ServiceStatus::Unavailable);
    }

    #[test]
    fn failed_change_shows_the_observed_setting() {
        let enabled = ServiceStatus::Ready {
            enabled: true,
            failed: true,
        };
        assert_eq!(
            parse_status("enabled", ServiceAction::Autostart(true), false),
            enabled
        );
        assert_eq!(
            parse_status("enabled", ServiceAction::Autostart(false), true),
            enabled
        );
    }
}

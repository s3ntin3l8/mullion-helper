//! The seam through which the Helper asks the local Mullion install to add
//! this computer to a Mullion server.
//!
//! The Helper never redeems a pairing code itself and never stores a machine
//! credential: the Mullion daemon owns its identity file and rotates the
//! credential on every renewal, so a copy here would race it. Redeeming goes
//! only through an [`AgentTooling`] implementation that drives Mullion's own
//! installer / `mullion-host pair` CLI (a later slice). This version wires
//! [`UnavailableTooling`].

use serde::Serialize;

/// Whether the local Mullion tooling can add this computer to a server.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolingAvailability {
    /// Can't tell yet (no tooling is wired in this version).
    Unknown,
    // Reported by the real tooling slice; unused until then.
    #[allow(dead_code)]
    Available,
    #[allow(dead_code)]
    Missing,
}

/// One progress event, mirroring the Mullion installer's `-Json` events.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ToolingStep {
    pub step: String,
    pub status: StepStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
// Every status but the ones tests use is emitted only by the real tooling.
#[allow(dead_code)]
pub enum StepStatus {
    Start,
    Ok,
    Skip,
    Log,
    Fail,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToolingError {
    /// Mullion isn't installed here, or this version can't pair from the
    /// Helper. `reason` is shown to the user, so it must never echo the code.
    NotAvailable { reason: String },
    /// The tooling ran and failed. `message` must never echo the code.
    // Constructed only by the real tooling (and tests) for now.
    #[allow(dead_code)]
    Failed {
        exit_code: Option<i32>,
        message: String,
    },
}

/// The longest [`AgentTooling::pair`] may run before giving up.
// Referenced by the real tooling (#128); documentation-only until then.
#[allow(dead_code)]
pub const PAIR_DEADLINE: std::time::Duration = std::time::Duration::from_secs(5 * 60);

pub trait AgentTooling: Send + Sync {
    fn status(&self) -> ToolingAvailability;

    /// Adds this computer to the Mullion server at `origin` using `code`.
    ///
    /// Implementations may hand the code to a child process **only on its
    /// stdin** — never in argv (visible to every local user via the process
    /// list), an environment variable, a temp file or a log line.
    ///
    /// Must return within [`PAIR_DEADLINE`] (killing any child it started):
    /// while this runs, the request sits in `Redeeming`, where cancel, a new
    /// link and expiry all wait for it. Enforcement lands with the real
    /// tooling (#128).
    fn pair(
        &self,
        origin: &str,
        code: &crate::pairing_link::PairingCode,
        progress: &mut dyn FnMut(ToolingStep),
    ) -> Result<(), ToolingError>;
}

/// What this version wires in: no local tooling can redeem yet.
pub struct UnavailableTooling;

impl AgentTooling for UnavailableTooling {
    fn status(&self) -> ToolingAvailability {
        ToolingAvailability::Unknown
    }

    fn pair(
        &self,
        _origin: &str,
        _code: &crate::pairing_link::PairingCode,
        _progress: &mut dyn FnMut(ToolingStep),
    ) -> Result<(), ToolingError> {
        Err(ToolingError::NotAvailable {
            reason:
                "This version of Mullion Helper can't add this computer to Mullion by itself yet."
                    .into(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pairing_link::{parse_pairing_link, tests::link_for};

    #[test]
    fn unavailable_tooling_never_redeems() {
        let link = parse_pairing_link(&link_for("https://x.test")).unwrap();
        let mut steps = Vec::new();
        let tooling = UnavailableTooling;
        assert_eq!(tooling.status(), ToolingAvailability::Unknown);
        assert!(matches!(
            tooling.pair(&link.origin, &link.code, &mut |step| steps.push(step)),
            Err(ToolingError::NotAvailable { .. })
        ));
        assert!(steps.is_empty());
    }
}

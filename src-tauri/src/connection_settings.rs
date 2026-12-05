//! Saving the agent's connection settings, with Rust's own confirmation for
//! a new server URL.
//!
//! `agent configure` refuses a new primary URL on an agent that is added to a
//! server (exit 15) unless `--force` is given. Like `confirm_host_pairing`'s
//! generation, the window can't ask for `--force` itself: on that refusal
//! Rust issues a confirmation for that exact URL and returns the consequence
//! to show. Only a second save carrying that confirmation, for the same URL,
//! passes `--force`. A confirmation is used once.

use crate::mullion_install::{Configured, ConnectionChanges};
use std::sync::Mutex;

/// What changing the server of a computer added to one means.
pub const CONFIRM_SERVER_CHANGE: &str = "This computer is added to its current server, and that doesn't carry over to another one. After changing the server URL, add this computer to the new server again.";

#[derive(Default)]
struct Pending {
    last: u64,
    /// The confirmation issued, and the URL it is for.
    issued: Option<(u64, String)>,
}

#[derive(Default)]
pub struct ServerChangeConfirmations(Mutex<Pending>);

impl ServerChangeConfirmations {
    fn issue(&self, primary_url: &str) -> u64 {
        let mut pending = self.0.lock().expect("confirmations mutex poisoned");
        pending.last += 1;
        pending.issued = Some((pending.last, primary_url.to_owned()));
        pending.last
    }

    /// Uses up the confirmation; true only for the one issued, for this URL.
    fn redeem(&self, confirmation: u64, primary_url: Option<&str>) -> bool {
        let issued = self
            .0
            .lock()
            .expect("confirmations mutex poisoned")
            .issued
            .take();
        matches!(
            (issued, primary_url),
            (Some((id, url)), Some(asked)) if id == confirmation && url == asked
        )
    }

    /// Validates `changes`, turns a confirmation Rust issued into `--force`,
    /// runs `configure`, and turns a refused server change into a request
    /// for confirmation.
    pub fn save(
        &self,
        mut changes: ConnectionChanges,
        configure: impl FnOnce(&ConnectionChanges) -> Result<Configured, String>,
    ) -> Result<Configured, String> {
        // Whatever the window sent, only a redeemed confirmation forces.
        changes.force = false;
        changes.validate()?;
        if let Some(confirmation) = changes.confirmation {
            if !self.redeem(confirmation, changes.primary_url.as_deref()) {
                return Err(
                    "That confirmation is no longer valid. Save again to be asked again.".into(),
                );
            }
            changes.force = true;
        }
        match configure(&changes)? {
            Configured::PrimaryChangeRefused => {
                let url = changes.primary_url.as_deref().unwrap_or_default();
                Ok(Configured::NeedsConfirmation {
                    confirmation: self.issue(url),
                    message: CONFIRM_SERVER_CHANGE.into(),
                })
            }
            other => Ok(other),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    const URL: &str = "https://other.example.com";

    fn saved() -> Configured {
        Configured::Ok {
            changed: vec!["MULLION_PRIMARY_URL".into()],
            restarted: true,
            effective: None,
            warning: None,
        }
    }

    /// A fake `agent configure`: refuses a primary change without --force.
    fn fake(
        seen: &RefCell<Vec<ConnectionChanges>>,
    ) -> impl Fn(&ConnectionChanges) -> Result<Configured, String> + '_ {
        move |changes| {
            seen.borrow_mut().push(changes.clone());
            Ok(if changes.primary_url.is_some() && !changes.force {
                Configured::PrimaryChangeRefused
            } else {
                saved()
            })
        }
    }

    fn change(confirmation: Option<u64>) -> ConnectionChanges {
        ConnectionChanges {
            primary_url: Some(URL.into()),
            confirmation,
            ..Default::default()
        }
    }

    #[test]
    fn a_server_change_needs_the_confirmation_rust_issued() {
        let confirmations = ServerChangeConfirmations::default();
        let seen = RefCell::new(Vec::new());
        let Configured::NeedsConfirmation {
            confirmation,
            message,
        } = confirmations.save(change(None), fake(&seen)).unwrap()
        else {
            panic!("not asked");
        };
        assert_eq!(message, CONFIRM_SERVER_CHANGE);
        assert!(!message.to_lowercase().contains("pair"));
        assert_eq!(
            confirmations.save(change(Some(confirmation)), fake(&seen)),
            Ok(saved())
        );
        let seen = seen.into_inner();
        assert_eq!(seen.len(), 2);
        assert!(!seen[0].force && seen[1].force);
    }

    #[test]
    fn a_made_up_reused_or_retargeted_confirmation_never_forces() {
        let confirmations = ServerChangeConfirmations::default();
        let seen = RefCell::new(Vec::new());
        // Nothing issued yet.
        assert!(confirmations.save(change(Some(1)), fake(&seen)).is_err());
        let Configured::NeedsConfirmation { confirmation, .. } =
            confirmations.save(change(None), fake(&seen)).unwrap()
        else {
            panic!("not asked");
        };
        // Issued for one URL, used for another.
        let elsewhere = ConnectionChanges {
            primary_url: Some("https://third.example.com".into()),
            confirmation: Some(confirmation),
            ..Default::default()
        };
        assert!(confirmations.save(elsewhere, fake(&seen)).is_err());
        // That attempt used it up.
        assert!(confirmations
            .save(change(Some(confirmation)), fake(&seen))
            .is_err());
        // A window can't smuggle force in, and nothing forced ever ran.
        let mut forced = change(None);
        forced.force = true;
        assert!(matches!(
            confirmations.save(forced, fake(&seen)),
            Ok(Configured::NeedsConfirmation { .. })
        ));
        assert!(seen.borrow().iter().all(|changes| !changes.force));
    }

    #[test]
    fn invalid_values_are_refused_before_anything_runs() {
        let confirmations = ServerChangeConfirmations::default();
        let seen = RefCell::new(Vec::new());
        let bad = ConnectionChanges {
            name: Some("# not a name".into()),
            ..Default::default()
        };
        assert!(confirmations.save(bad, fake(&seen)).is_err());
        // A confirmation without a server URL.
        assert!(confirmations
            .save(
                ConnectionChanges {
                    name: Some("Desk".into()),
                    confirmation: Some(1),
                    ..Default::default()
                },
                fake(&seen)
            )
            .is_err());
        assert!(seen.borrow().is_empty());
    }
}

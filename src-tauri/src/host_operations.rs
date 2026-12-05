//! One Mullion operation at a time.
//!
//! Refreshing the server wrapper, saving the connection settings, adding
//! this computer to a server and starting a Mullion update each restart (or
//! replace) the local Mullion service. Two at once would restart it under
//! each other, so they share one in-flight guard: each refuses while another
//! runs. Refresh and save also refuse while a Mullion update is running (its
//! phases outlive `mullion-host update`, which only starts it) and while a
//! pairing is being redeemed.

use crate::agent_status::AgentReport;
use serde::Serialize;
use std::sync::{Arc, Mutex, OnceLock};

/// Emitted with a [`OperationView`] whenever an operation starts or ends.
pub const EVENT: &str = "host-operation";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Operation {
    WrapperRefresh,
    ConnectionSettings,
    AddToServer,
    MullionUpdate,
}

impl Operation {
    /// Why another operation is refused while this one runs.
    pub fn busy_message(self) -> &'static str {
        match self {
            Self::WrapperRefresh => "Mullion Server is being refreshed. Try again when it's done.",
            Self::ConnectionSettings => {
                "Mullion's connection settings are being saved. Try again when it's done."
            }
            Self::AddToServer => {
                "This computer is being added to a Mullion server. Try again when it's done."
            }
            Self::MullionUpdate => "A Mullion update is starting. Try again when it's done.",
        }
    }
}

/// What the window sees: the operation in flight, if any.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct OperationView {
    pub running: Option<Operation>,
}

type Notify = Box<dyn Fn(OperationView) + Send + Sync>;

#[derive(Clone, Default)]
pub struct HostOperations {
    current: Arc<Mutex<Option<Operation>>>,
    notify: Arc<OnceLock<Notify>>,
}

impl HostOperations {
    /// Called with the new view on every start and end (the tray menu and
    /// the window follow it). Set once, in setup.
    pub fn on_change(&self, notify: Notify) {
        let _ = self.notify.set(notify);
    }

    pub fn current(&self) -> Option<Operation> {
        *self.current.lock().expect("operations mutex poisoned")
    }

    pub fn view(&self) -> OperationView {
        OperationView {
            running: self.current(),
        }
    }

    /// Starts `operation`, or refuses with why while another runs. The
    /// operation ends when the guard is dropped.
    pub fn begin(&self, operation: Operation) -> Result<OperationGuard, String> {
        {
            let mut current = self.current.lock().expect("operations mutex poisoned");
            if let Some(running) = *current {
                return Err(running.busy_message().into());
            }
            *current = Some(operation);
        }
        self.changed();
        Ok(OperationGuard { ops: self.clone() })
    }

    fn changed(&self) {
        if let Some(notify) = self.notify.get() {
            notify(self.view());
        }
    }
}

pub struct OperationGuard {
    ops: HostOperations,
}

impl Drop for OperationGuard {
    fn drop(&mut self) {
        *self.ops.current.lock().expect("operations mutex poisoned") = None;
        self.ops.changed();
    }
}

/// Refresh and save restart Mullion: not while it updates itself or while a
/// pairing is being redeemed. `report.update_phase` is already `None` for an
/// update phase that went stale.
pub fn refuse_while_mullion_busy(report: &AgentReport, redeeming: bool) -> Result<(), String> {
    if report.update_phase.is_some() {
        return Err("Mullion is updating itself. Try again when the update is done.".into());
    }
    if redeeming {
        return Err(Operation::AddToServer.busy_message().into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_status::AgentStatus;

    #[test]
    fn one_operation_at_a_time_until_its_guard_drops() {
        let ops = HostOperations::default();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        ops.on_change(Box::new(move |view| log.lock().unwrap().push(view.running)));

        let guard = ops.begin(Operation::WrapperRefresh).unwrap();
        assert_eq!(ops.current(), Some(Operation::WrapperRefresh));
        for other in [
            Operation::WrapperRefresh,
            Operation::ConnectionSettings,
            Operation::AddToServer,
            Operation::MullionUpdate,
        ] {
            assert_eq!(
                ops.begin(other).err().as_deref(),
                Some(Operation::WrapperRefresh.busy_message())
            );
        }
        drop(guard);
        assert_eq!(ops.current(), None);
        let save = ops.begin(Operation::ConnectionSettings).unwrap();
        assert!(ops.begin(Operation::MullionUpdate).is_err());
        drop(save);
        assert_eq!(
            *seen.lock().unwrap(),
            [
                Some(Operation::WrapperRefresh),
                None,
                Some(Operation::ConnectionSettings),
                None
            ]
        );
        let view = serde_json::to_value(OperationView {
            running: Some(Operation::AddToServer),
        })
        .unwrap();
        assert_eq!(view["running"], "add_to_server");
    }

    #[test]
    fn a_guard_released_on_another_thread_frees_the_slot() {
        let ops = HostOperations::default();
        let guard = ops.begin(Operation::MullionUpdate).unwrap();
        std::thread::spawn(move || drop(guard)).join().unwrap();
        assert!(ops.begin(Operation::AddToServer).is_ok());
    }

    #[test]
    fn refresh_and_save_wait_for_an_update_or_a_pairing() {
        let mut report = AgentReport::bare(AgentStatus::NotDetected);
        assert!(refuse_while_mullion_busy(&report, false).is_ok());
        assert!(refuse_while_mullion_busy(&report, true)
            .unwrap_err()
            .contains("being added"));
        report.update_phase = Some("downloading".into());
        assert!(refuse_while_mullion_busy(&report, false)
            .unwrap_err()
            .contains("updating"));
    }
}

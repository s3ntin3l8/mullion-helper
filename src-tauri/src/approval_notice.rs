//! "SSH approval waiting" notification.
//!
//! The worker reports `sign_approval_overdue` when a sign request has had no
//! reply from the local SSH agent for a few seconds (its approval prompt,
//! e.g. 1Password's, is probably sitting unseen) and `sign_approval_resolved`
//! when that request is answered or its channel closes. Both events carry no
//! data, and nothing here logs or shows key names, fingerprints or requests.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use tauri::{AppHandle, Manager, Runtime};
use tauri_plugin_notification::NotificationExt;

const MIN_INTERVAL: Duration = Duration::from_secs(30);
const TITLE: &str = "SSH approval waiting";
const BODY: &str = "Check your SSH agent (for example 1Password) for an approval prompt.";

/// Decides when an overdue event deserves a notification: only for the
/// request that starts an overdue period (none overdue before it), and never
/// within 30 s of the previous notification.
#[derive(Default)]
pub struct ApprovalThrottle {
    overdue: u32,
    last_notified: Option<Instant>,
}

impl ApprovalThrottle {
    /// Records an overdue request; true when a notification should be shown.
    pub fn overdue(&mut self, now: Instant) -> bool {
        let starts_period = self.overdue == 0;
        self.overdue = self.overdue.saturating_add(1);
        let quiet = self
            .last_notified
            .is_none_or(|last| now.saturating_duration_since(last) >= MIN_INTERVAL);
        if starts_period && quiet {
            self.last_notified = Some(now);
            return true;
        }
        false
    }

    pub fn resolved(&mut self) {
        self.overdue = self.overdue.saturating_sub(1);
    }

    /// The worker restarted or reconnected: its channels (and any overdue
    /// requests on them) are gone.
    pub fn reset(&mut self) {
        self.overdue = 0;
    }
}

static DENIED_LOGGED: AtomicBool = AtomicBool::new(false);

/// Shows the notification. A `show()` failure is logged once and never
/// affects the bridge. On desktop the plugin always reports permission as
/// granted, so a system-level denial (macOS settings, Do Not Disturb, focus
/// assist) is invisible here: only `show()` errors can be reported.
pub fn notify<R: Runtime>(app: &AppHandle<R>) {
    if app
        .try_state::<tauri_plugin_notification::Notification<R>>()
        .is_none()
    {
        return;
    }
    if let Err(err) = app.notification().builder().title(TITLE).body(BODY).show() {
        log_once(&DENIED_LOGGED, &err.to_string());
    }
}

/// Logs the failure the first time `flag` is unset; returns whether it logged.
fn log_once(flag: &AtomicBool, reason: &str) -> bool {
    if flag.swap(true, Ordering::SeqCst) {
        return false;
    }
    log::warn!(
        "cannot show the SSH approval notification ({reason}); allow notifications \
         from Mullion in the system settings"
    );
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_notification_while_overdue_and_thirty_seconds_apart() {
        let mut throttle = ApprovalThrottle::default();
        let t0 = Instant::now();
        assert!(throttle.overdue(t0));
        // A second overdue request while the first is still waiting.
        assert!(!throttle.overdue(t0 + Duration::from_secs(5)));
        throttle.resolved();
        throttle.resolved();
        // New period, but under 30 s since the last notification.
        assert!(!throttle.overdue(t0 + Duration::from_secs(10)));
        throttle.resolved();
        assert!(throttle.overdue(t0 + Duration::from_secs(31)));
    }

    #[test]
    fn failure_is_logged_once_and_leaves_the_throttle_alone() {
        let flag = AtomicBool::new(false);
        assert!(log_once(&flag, "first"));
        assert!(!log_once(&flag, "second"));

        // The failure path never touches the throttle: a notification that
        // failed to show still counts as the period's notification.
        let mut throttle = ApprovalThrottle::default();
        let t0 = Instant::now();
        assert!(throttle.overdue(t0));
        log_once(&flag, "third");
        assert!(!throttle.overdue(t0 + Duration::from_secs(1)));
    }

    #[test]
    fn still_waiting_requests_do_not_renotify_after_the_interval() {
        let mut throttle = ApprovalThrottle::default();
        let t0 = Instant::now();
        assert!(throttle.overdue(t0));
        assert!(!throttle.overdue(t0 + Duration::from_secs(60)));
    }

    #[test]
    fn reset_and_unmatched_resolutions_never_underflow() {
        let mut throttle = ApprovalThrottle::default();
        throttle.resolved();
        let t0 = Instant::now();
        assert!(throttle.overdue(t0));
        throttle.reset();
        assert!(throttle.overdue(t0 + Duration::from_secs(40)));
    }
}

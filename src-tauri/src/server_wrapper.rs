//! Full Disk Access for "Mullion Server" on macOS (issue #129).
//!
//! On macOS the Mullion server runs from an ad-hoc-signed wrapper,
//! `Mullion Server.app`, so privacy grants name "Mullion Server" rather than
//! Homebrew's `node`. An ad-hoc grant is tied to the binary's hash: it is lost
//! whenever the wrapper is rebuilt for a new node. `mullion-host status
//! --json`'s `macosAppWrapper` reports the wrapper's state and `mullion-host
//! wrapper refresh` rebuilds it. The tray only shows that state and triggers
//! the refresh; it never builds or signs a bundle, and it can't grant the
//! permission (only the user can, in System Settings).

use crate::mullion_install::{MacosAppWrapper, WrapperRefreshed};
use serde::Serialize;
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

/// Emitted with a [`RefreshView`] whenever a refresh starts or ends.
pub const REFRESH_EVENT: &str = "wrapper-refresh";

/// System Settings → Privacy & Security → Full Disk Access.
pub const FULL_DISK_ACCESS_PANE: &str =
    "x-apple.systempreferences:com.apple.preference.security?Privacy_AllFiles";

/// The only scheme `open_full_disk_access` opens. `open_dashboard` allows
/// http(s) alone; this is a separate, equally narrow door.
const SETTINGS_SCHEME: &str = "x-apple.systempreferences";

/// `url` if it is a System Settings URL, checked by scheme explicitly.
pub fn settings_url(url: &str) -> Option<&str> {
    let parsed = url::Url::parse(url).ok()?;
    (parsed.scheme() == SETTINGS_SCHEME).then_some(url)
}

/// The tray's Full Disk Access line, and what the window shows with it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct FullDiskAccess {
    /// "Full Disk Access: Mullion Server", plus what needs doing.
    pub label: String,
    /// The bundle to add in Full Disk Access.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// The grant is gone (node changed, or the bundle is damaged): refresh
    /// the wrapper, then grant Full Disk Access again.
    pub needs_attention: bool,
    /// `wrapper refresh` can run: Mullion refuses it unless the server runs
    /// the wrapper (`state` `active`).
    pub can_refresh: bool,
    /// Whether the server says it has Full Disk Access. Only set for an
    /// active, healthy wrapper; `None` when it can't tell.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub granted: Option<bool>,
}

/// The Full Disk Access line for a wrapper check; `None` (no line at all)
/// for an opted-out wrapper or a state this tray doesn't know. `reported` is
/// `status --json`'s `macosFullDiskAccess`.
pub fn full_disk_access(
    wrapper: &MacosAppWrapper,
    reported: Option<&str>,
) -> Option<FullDiskAccess> {
    let path = wrapper.path.clone().filter(|path| !path.trim().is_empty());
    let line = |suffix: Option<&str>, needs_attention: bool, can_refresh: bool| {
        Some(FullDiskAccess {
            label: match suffix {
                Some(suffix) => format!("Full Disk Access: Mullion Server — {suffix}"),
                None => "Full Disk Access: Mullion Server".into(),
            },
            path: path.clone(),
            needs_attention,
            can_refresh,
            granted: None,
        })
    };
    match wrapper.state.as_str() {
        // `state` is what the installer recorded; if the server's job
        // doesn't run the bundle, a grant to it does nothing, and a refresh
        // (build + restart) doesn't change the job. Only the installer does.
        "active" if !wrapper.plist_points_at_wrapper => {
            line(Some("not in use (re-run the installer)"), true, false)
        }
        // A missing or broken bundle is rebuilt by the same refresh, and is
        // a new binary too.
        "active" if !wrapper.exists || !wrapper.signature_valid => {
            line(Some("refresh needed (wrapper damaged)"), true, true)
        }
        "active" if wrapper.stale => line(Some("re-grant needed (node changed)"), true, true),
        "active" => {
            let (granted, suffix) = match reported {
                Some("granted") => (Some(true), Some("granted")),
                Some("denied") => (Some(false), Some("not granted yet")),
                _ => (None, None),
            };
            line(suffix, false, true).map(|line| FullDiskAccess { granted, ..line })
        }
        // The wrapper couldn't be built, so the server runs node directly
        // (and any grant belongs to node). Only the installer changes that.
        "fallback" => line(Some("not in use (re-run the installer)"), true, false),
        _ => None,
    }
}

/// A wrapper refresh, as the window shows it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum RefreshView {
    #[default]
    Idle,
    Running,
    Done {
        #[serde(flatten)]
        outcome: WrapperRefreshed,
    },
    Failed {
        error: String,
    },
}

/// How long a finished refresh's outcome is still shown: long enough for a
/// window opened after a menu-started refresh, not hours later.
pub const OUTCOME_SHOWN_FOR: Duration = Duration::from_secs(10 * 60);

/// The last refresh, shared between the tray menu and the window: a menu
/// click starts one before the window may have mounted, so the window reads
/// this snapshot and then follows [`REFRESH_EVENT`]. A finished outcome
/// reads as idle after [`OUTCOME_SHOWN_FOR`].
#[derive(Clone, Default)]
pub struct WrapperRefresh(Arc<Mutex<(RefreshView, Option<Instant>)>>);

impl WrapperRefresh {
    pub fn view(&self) -> RefreshView {
        self.view_at(Instant::now())
    }

    fn view_at(&self, now: Instant) -> RefreshView {
        let (view, finished) = &*self.0.lock().expect("refresh mutex poisoned");
        match finished {
            Some(at) if now.saturating_duration_since(*at) >= OUTCOME_SHOWN_FOR => {
                RefreshView::Idle
            }
            _ => view.clone(),
        }
    }

    /// Marks a refresh as running; false if one already is (a second one
    /// would restart the server twice).
    pub fn begin(&self) -> bool {
        let mut state = self.0.lock().expect("refresh mutex poisoned");
        if state.0 == RefreshView::Running {
            return false;
        }
        *state = (RefreshView::Running, None);
        true
    }

    pub fn finish(&self, result: &Result<WrapperRefreshed, String>) -> RefreshView {
        let view = match result {
            Ok(outcome) => RefreshView::Done {
                outcome: outcome.clone(),
            },
            Err(error) => RefreshView::Failed {
                error: error.clone(),
            },
        };
        *self.0.lock().expect("refresh mutex poisoned") = (view.clone(), Some(Instant::now()));
        view
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wrapper(state: &str) -> MacosAppWrapper {
        MacosAppWrapper {
            path: Some("/Users/me/opt/mullion/Mullion Server.app".into()),
            exists: true,
            signature_valid: true,
            plist_points_at_wrapper: true,
            state: state.into(),
            node_source: Some("/opt/homebrew/Cellar/node/26.1.0/bin/node".into()),
            current_node: Some("/opt/homebrew/Cellar/node/26.1.0/bin/node".into()),
            stale: false,
        }
    }

    #[test]
    fn the_menu_line_follows_the_wrapper_check() {
        let healthy = full_disk_access(&wrapper("active"), None).unwrap();
        assert_eq!(healthy.label, "Full Disk Access: Mullion Server");
        assert_eq!(
            healthy.path.as_deref(),
            Some("/Users/me/opt/mullion/Mullion Server.app")
        );
        assert!(!healthy.needs_attention && healthy.can_refresh);

        let stale = full_disk_access(
            &MacosAppWrapper {
                stale: true,
                ..wrapper("active")
            },
            None,
        )
        .unwrap();
        assert_eq!(
            stale.label,
            "Full Disk Access: Mullion Server — re-grant needed (node changed)"
        );
        assert!(stale.needs_attention && stale.can_refresh);

        for damaged in [
            MacosAppWrapper {
                exists: false,
                ..wrapper("active")
            },
            MacosAppWrapper {
                signature_valid: false,
                stale: true,
                ..wrapper("active")
            },
        ] {
            let line = full_disk_access(&damaged, None).unwrap();
            assert_eq!(
                line.label,
                "Full Disk Access: Mullion Server — refresh needed (wrapper damaged)"
            );
            assert!(line.needs_attention && line.can_refresh);
        }

        // Recorded as active, but the job runs node: same as fallback.
        let unused = full_disk_access(
            &MacosAppWrapper {
                plist_points_at_wrapper: false,
                stale: true,
                ..wrapper("active")
            },
            None,
        )
        .unwrap();
        assert_eq!(
            unused.label,
            "Full Disk Access: Mullion Server — not in use (re-run the installer)"
        );
        assert!(unused.needs_attention && !unused.can_refresh);

        let fallback = full_disk_access(&wrapper("fallback"), None).unwrap();
        assert_eq!(
            fallback.label,
            "Full Disk Access: Mullion Server — not in use (re-run the installer)"
        );
        assert!(!fallback.can_refresh);

        // Opted out (Mullion sends null, but tolerate the state too) or a
        // state this tray doesn't know: no line at all.
        assert_eq!(full_disk_access(&wrapper("opt-out"), None), None);
        assert_eq!(full_disk_access(&wrapper("something-new"), None), None);
        assert_eq!(full_disk_access(&MacosAppWrapper::default(), None), None);
    }

    #[test]
    fn a_healthy_wrapper_says_whether_access_is_granted() {
        for (reported, label, granted) in [
            (
                Some("granted"),
                "Full Disk Access: Mullion Server — granted",
                Some(true),
            ),
            (
                Some("denied"),
                "Full Disk Access: Mullion Server — not granted yet",
                Some(false),
            ),
            (Some("unknown"), "Full Disk Access: Mullion Server", None),
            (
                Some("something-new"),
                "Full Disk Access: Mullion Server",
                None,
            ),
            (None, "Full Disk Access: Mullion Server", None),
        ] {
            let line = full_disk_access(&wrapper("active"), reported).unwrap();
            assert_eq!(line.label, label, "{reported:?}");
            assert_eq!(line.granted, granted, "{reported:?}");
            assert!(!line.needs_attention && line.can_refresh, "{reported:?}");
        }
    }

    #[test]
    fn the_grant_changes_nothing_for_other_wrapper_states() {
        for other in [
            wrapper("fallback"),
            wrapper("opt-out"),
            MacosAppWrapper {
                exists: false,
                ..wrapper("active")
            },
            MacosAppWrapper {
                signature_valid: false,
                ..wrapper("active")
            },
            MacosAppWrapper {
                stale: true,
                ..wrapper("active")
            },
            MacosAppWrapper {
                plist_points_at_wrapper: false,
                ..wrapper("active")
            },
        ] {
            let without = full_disk_access(&other, None);
            for reported in ["granted", "denied", "unknown"] {
                assert_eq!(full_disk_access(&other, Some(reported)), without);
            }
        }
    }

    #[test]
    fn only_a_system_settings_url_is_opened() {
        assert_eq!(
            settings_url(FULL_DISK_ACCESS_PANE),
            Some(FULL_DISK_ACCESS_PANE)
        );
        for url in [
            "https://example.com",
            "file:///System/Applications",
            "x-apple.systempreferencesx:foo",
            "javascript:alert(1)",
            "not a url",
        ] {
            assert_eq!(settings_url(url), None, "{url}");
        }
    }

    #[test]
    fn one_refresh_at_a_time_and_its_outcome_is_kept() {
        let refresh = WrapperRefresh::default();
        assert_eq!(refresh.view(), RefreshView::Idle);
        assert!(refresh.begin());
        assert!(!refresh.begin());
        let outcome = WrapperRefreshed {
            path: Some("/x/Mullion Server.app".into()),
            rebuilt: true,
            restarted: true,
            warning: None,
        };
        refresh.finish(&Ok(outcome.clone()));
        assert_eq!(refresh.view(), RefreshView::Done { outcome });
        let json = serde_json::to_value(refresh.view()).unwrap();
        assert_eq!(json["state"], "done");
        assert_eq!(json["rebuilt"], true);
        assert_eq!(json["path"], "/x/Mullion Server.app");
        assert!(refresh.begin());
        refresh.finish(&Err("nope".into()));
        assert_eq!(
            refresh.view(),
            RefreshView::Failed {
                error: "nope".into()
            }
        );
        // An old outcome isn't what a window opened hours later shows.
        let later = Instant::now() + OUTCOME_SHOWN_FOR;
        assert_eq!(refresh.view_at(later), RefreshView::Idle);
        // A running refresh never expires.
        assert!(refresh.begin());
        assert_eq!(refresh.view_at(later), RefreshView::Running);
    }
}

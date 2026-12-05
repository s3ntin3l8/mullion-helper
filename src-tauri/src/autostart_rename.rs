//! Moves the launch-at-login entry across the "Mullion Helper" → "Mullion"
//! product rename.
//!
//! `tauri-plugin-autostart` names its entry after `package_info().name`
//! (the `productName`): the Windows `HKCU\…\Run` value and the macOS
//! `~/Library/LaunchAgents/<name>.plist` file. After the rename the plugin
//! only sees the new name, so an entry created by "Mullion Helper" would keep
//! launching the app at login while the settings window reported "Launch at
//! login" as off, and toggling it would add a second entry. This replaces the
//! old entry with one under the new name instead of duplicating it.

/// The product name every release before the rename shipped under. Only used
/// to find what those releases left behind.
pub const LEGACY_PRODUCT_NAME: &str = "Mullion Helper";

/// One launch-at-login entry, abstracted so the decision is testable without
/// touching the registry or `~/Library/LaunchAgents`.
pub trait LaunchEntry {
    fn is_enabled(&self) -> Result<bool, String>;
    fn enable(&self) -> Result<(), String>;
    fn disable(&self) -> Result<(), String>;
}

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// No old-name entry was active; any leftover was removed.
    NothingToMove,
    /// The old-name entry was active; it now exists under the new name only.
    Moved,
    /// Enabling under the new name failed, so the old entry was kept to
    /// avoid silently losing launch at login. Retried on the next launch.
    KeptLegacy(String),
    /// The new entry exists but the old one could not be removed.
    LegacyNotRemoved(String),
}

/// Replaces `legacy` with `current`: re-enables under the new name only if
/// the old entry was enabled, and always removes the old one. An entry the
/// user disabled in Task Manager reads as not enabled but still has a Run
/// value, which is removed without enabling the new entry.
pub fn migrate(legacy: &dyn LaunchEntry, current: &dyn LaunchEntry) -> Outcome {
    let legacy_enabled = legacy.is_enabled().unwrap_or(false);
    if !legacy_enabled {
        // Best effort: removing an entry that does not exist is a no-op.
        let _ = legacy.disable();
        return Outcome::NothingToMove;
    }
    if !current.is_enabled().unwrap_or(false) {
        if let Err(error) = current.enable() {
            return Outcome::KeptLegacy(error);
        }
    }
    match legacy.disable() {
        Ok(()) => Outcome::Moved,
        Err(error) => Outcome::LegacyNotRemoved(error),
    }
}

/// The old-name entry, built the way the autostart plugin built it for the
/// releases that shipped as "Mullion Helper" (LaunchAgent mode on macOS).
/// Only `is_enabled` and `disable` are ever called on it; neither depends on
/// the app path, which is set only because the builder requires one.
struct LegacyEntry(auto_launch::AutoLaunch);

impl LaunchEntry for LegacyEntry {
    fn is_enabled(&self) -> Result<bool, String> {
        self.0.is_enabled().map_err(|error| error.to_string())
    }
    fn enable(&self) -> Result<(), String> {
        Err("the legacy launch-at-login entry is never re-created".into())
    }
    fn disable(&self) -> Result<(), String> {
        self.0.disable().map_err(|error| error.to_string())
    }
}

struct CurrentEntry<'a>(&'a tauri_plugin_autostart::AutoLaunchManager);

impl LaunchEntry for CurrentEntry<'_> {
    fn is_enabled(&self) -> Result<bool, String> {
        self.0.is_enabled().map_err(|error| error.to_string())
    }
    fn enable(&self) -> Result<(), String> {
        self.0.enable().map_err(|error| error.to_string())
    }
    fn disable(&self) -> Result<(), String> {
        self.0.disable().map_err(|error| error.to_string())
    }
}

/// Runs the migration against the real entries. Cheap and idempotent, so it
/// runs on every launch: a failed attempt is simply retried next time.
pub fn migrate_legacy_entry<R: tauri::Runtime>(app: &tauri::AppHandle<R>) {
    use tauri_plugin_autostart::ManagerExt;

    if app.package_info().name == LEGACY_PRODUCT_NAME {
        return;
    }
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let mut builder = auto_launch::AutoLaunchBuilder::new();
    builder
        .set_app_name(LEGACY_PRODUCT_NAME)
        .set_app_path(&exe.display().to_string())
        .set_args(&["--background"]);
    #[cfg(target_os = "macos")]
    builder.set_macos_launch_mode(auto_launch::MacOSLaunchMode::LaunchAgent);
    let legacy = match builder.build() {
        Ok(entry) => LegacyEntry(entry),
        Err(error) => {
            log::warn!("could not inspect the legacy launch-at-login entry: {error}");
            return;
        }
    };
    let current = app.autolaunch();
    match migrate(&legacy, &CurrentEntry(current.inner())) {
        Outcome::NothingToMove => {}
        Outcome::Moved => log::info!(
            "moved launch at login from \"{LEGACY_PRODUCT_NAME}\" to \"{}\"",
            app.package_info().name
        ),
        Outcome::KeptLegacy(error) => log::warn!(
            "kept the \"{LEGACY_PRODUCT_NAME}\" launch-at-login entry; enabling it under the new name failed: {error}"
        ),
        Outcome::LegacyNotRemoved(error) => log::warn!(
            "launch at login now uses the new name, but the \"{LEGACY_PRODUCT_NAME}\" entry could not be removed: {error}"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    #[derive(Default)]
    struct Fake {
        enabled: Cell<bool>,
        is_enabled_fails: bool,
        enable_fails: bool,
        disable_fails: bool,
        calls: RefCell<Vec<&'static str>>,
    }

    impl Fake {
        fn enabled() -> Self {
            let fake = Fake::default();
            fake.enabled.set(true);
            fake
        }
    }

    impl LaunchEntry for Fake {
        fn is_enabled(&self) -> Result<bool, String> {
            if self.is_enabled_fails {
                return Err("unreadable".into());
            }
            Ok(self.enabled.get())
        }
        fn enable(&self) -> Result<(), String> {
            self.calls.borrow_mut().push("enable");
            if self.enable_fails {
                return Err("enable failed".into());
            }
            self.enabled.set(true);
            Ok(())
        }
        fn disable(&self) -> Result<(), String> {
            self.calls.borrow_mut().push("disable");
            if self.disable_fails {
                return Err("disable failed".into());
            }
            self.enabled.set(false);
            Ok(())
        }
    }

    #[test]
    fn an_enabled_legacy_entry_moves_to_the_new_name() {
        let (legacy, current) = (Fake::enabled(), Fake::default());
        assert_eq!(migrate(&legacy, &current), Outcome::Moved);
        assert!(current.enabled.get());
        assert!(!legacy.enabled.get());
        assert_eq!(*current.calls.borrow(), ["enable"]);
    }

    #[test]
    fn no_legacy_entry_never_enables_the_new_one() {
        let (legacy, current) = (Fake::default(), Fake::default());
        assert_eq!(migrate(&legacy, &current), Outcome::NothingToMove);
        assert!(!current.enabled.get());
        assert!(current.calls.borrow().is_empty());
        // The leftover (e.g. a Run value disabled in Task Manager) is still removed.
        assert_eq!(*legacy.calls.borrow(), ["disable"]);
    }

    #[test]
    fn an_unreadable_legacy_entry_is_treated_as_off() {
        let legacy = Fake {
            is_enabled_fails: true,
            ..Fake::default()
        };
        let current = Fake::default();
        assert_eq!(migrate(&legacy, &current), Outcome::NothingToMove);
        assert!(current.calls.borrow().is_empty());
    }

    #[test]
    fn an_existing_new_entry_is_not_rewritten() {
        let (legacy, current) = (Fake::enabled(), Fake::enabled());
        assert_eq!(migrate(&legacy, &current), Outcome::Moved);
        assert!(current.calls.borrow().is_empty());
        assert!(!legacy.enabled.get());
    }

    #[test]
    fn a_failed_enable_keeps_the_legacy_entry() {
        let legacy = Fake::enabled();
        let current = Fake {
            enable_fails: true,
            ..Fake::default()
        };
        assert_eq!(
            migrate(&legacy, &current),
            Outcome::KeptLegacy("enable failed".into())
        );
        assert!(legacy.enabled.get());
        assert!(legacy.calls.borrow().is_empty());
    }

    #[test]
    fn a_failed_legacy_removal_is_reported() {
        let legacy = Fake {
            disable_fails: true,
            ..Fake::enabled()
        };
        let current = Fake::default();
        assert_eq!(
            migrate(&legacy, &current),
            Outcome::LegacyNotRemoved("disable failed".into())
        );
        assert!(current.enabled.get());
    }
}

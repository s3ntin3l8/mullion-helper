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

// The plist sync is only called on macOS; it is compiled and tested everywhere.
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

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

/// The LaunchAgent plist, abstracted like [`LaunchEntry`] so the path check
/// is testable without `~/Library/LaunchAgents`.
pub trait PlistFile {
    /// `None` when the file does not exist or cannot be read.
    fn read(&self) -> Option<String>;
    fn write(&self, contents: &str) -> Result<(), String>;
}

#[derive(Debug, PartialEq, Eq)]
pub enum SyncOutcome {
    /// Launch at login is off (for the LaunchAgent that includes "the plist
    /// does not exist"); nothing is ever created.
    Disabled,
    /// Running from a disk image or a translocated copy: the path will not
    /// exist at the next login, so the plist is left alone.
    TransientPath,
    /// `ProgramArguments[0]` already is the running executable.
    InSync,
    /// The plist pointed elsewhere and now points at the running executable.
    Rewritten,
    /// The plist exists but could not be read or parsed; it was re-created
    /// by the autostart plugin.
    Recreated,
    Failed(String),
}

/// Keeps the macOS LaunchAgent pointing at the running bundle. The plugin
/// records the app's path once, when launch at login is enabled, so moving
/// or renaming the bundle would otherwise break it silently. Other
/// `ProgramArguments` (`--background`) are left as they are.
pub fn sync_program_path(entry: &dyn LaunchEntry, plist: &dyn PlistFile, exe: &str) -> SyncOutcome {
    if !entry.is_enabled().unwrap_or(false) {
        return SyncOutcome::Disabled;
    }
    if is_transient_path(exe) {
        return SyncOutcome::TransientPath;
    }
    let Some(contents) = plist.read() else {
        return recreate(entry);
    };
    match first_program_argument(&contents) {
        Some(current) if current == exe => SyncOutcome::InSync,
        Some(_) => match replace_first_program_argument(&contents, exe) {
            Some(updated) => match plist.write(&updated) {
                Ok(()) => SyncOutcome::Rewritten,
                Err(error) => SyncOutcome::Failed(error),
            },
            None => recreate(entry),
        },
        None => recreate(entry),
    }
}

/// Mounted disk images and Gatekeeper's randomized read-only copies.
pub(crate) fn is_transient_path(exe: &str) -> bool {
    exe.starts_with("/Volumes/") || exe.contains("/AppTranslocation/")
}

fn recreate(entry: &dyn LaunchEntry) -> SyncOutcome {
    match entry.enable() {
        Ok(()) => SyncOutcome::Recreated,
        Err(error) => SyncOutcome::Failed(error),
    }
}

/// Byte range of the first `<string>` value inside `ProgramArguments`.
fn program_argument_span(plist: &str) -> Option<(usize, usize)> {
    let key = plist.find("<key>ProgramArguments</key>")?;
    let array = key + plist[key..].find("<array>")?;
    let open = array + plist[array..].find("<string>")? + "<string>".len();
    let close = open + plist[open..].find("</string>")?;
    // A `<string>` after the array's end belongs to another key.
    if plist[array..open].contains("</array>") {
        return None;
    }
    Some((open, close))
}

fn first_program_argument(plist: &str) -> Option<String> {
    let (open, close) = program_argument_span(plist)?;
    Some(xml_unescape(&plist[open..close]))
}

fn replace_first_program_argument(plist: &str, exe: &str) -> Option<String> {
    let (open, close) = program_argument_span(plist)?;
    Some(format!(
        "{}{}{}",
        &plist[..open],
        xml_escape(exe),
        &plist[close..]
    ))
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn xml_unescape(value: &str) -> String {
    value
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

#[cfg(target_os = "macos")]
struct LaunchAgentPlist(std::path::PathBuf);

#[cfg(target_os = "macos")]
impl PlistFile for LaunchAgentPlist {
    fn read(&self) -> Option<String> {
        std::fs::read_to_string(&self.0).ok()
    }
    fn write(&self, contents: &str) -> Result<(), String> {
        // Temp file + same-directory rename, so a crash never leaves launchd
        // a truncated plist.
        let temp = self.0.with_extension("plist.tmp");
        std::fs::write(&temp, contents)
            .and_then(|()| std::fs::rename(&temp, &self.0))
            .map_err(|error| {
                let _ = std::fs::remove_file(&temp);
                error.to_string()
            })
    }
}

/// Applies [`sync_program_path`] to the real LaunchAgent for `exe`. Cheap, so
/// it runs on every launch. A no-op outside macOS.
#[cfg(target_os = "macos")]
pub fn sync_launch_agent_path<R: tauri::Runtime>(app: &tauri::AppHandle<R>, exe: &std::path::Path) {
    use tauri_plugin_autostart::ManagerExt;

    let Some(home) = std::env::var_os("HOME") else {
        return;
    };
    let plist = LaunchAgentPlist(
        std::path::Path::new(&home)
            .join("Library/LaunchAgents")
            .join(format!("{}.plist", app.package_info().name)),
    );
    let current = app.autolaunch();
    match sync_program_path(
        &CurrentEntry(current.inner()),
        &plist,
        &exe.display().to_string(),
    ) {
        SyncOutcome::Disabled | SyncOutcome::InSync => {}
        SyncOutcome::TransientPath => {
            log::info!("not updating launch at login: running from a temporary location")
        }
        SyncOutcome::Rewritten => log::info!("launch at login now points at {}", exe.display()),
        SyncOutcome::Recreated => {
            log::info!("re-created the launch-at-login entry for {}", exe.display())
        }
        SyncOutcome::Failed(error) => {
            log::warn!("could not update the launch-at-login path: {error}")
        }
    }
}

#[cfg(not(target_os = "macos"))]
pub fn sync_launch_agent_path<R: tauri::Runtime>(
    _app: &tauri::AppHandle<R>,
    _exe: &std::path::Path,
) {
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

    struct FakePlist {
        contents: RefCell<Option<String>>,
        writes: Cell<u32>,
        write_fails: bool,
    }

    impl FakePlist {
        fn with(contents: Option<&str>) -> Self {
            Self {
                contents: RefCell::new(contents.map(str::to_owned)),
                writes: Cell::new(0),
                write_fails: false,
            }
        }
    }

    impl PlistFile for FakePlist {
        fn read(&self) -> Option<String> {
            self.contents.borrow().clone()
        }
        fn write(&self, contents: &str) -> Result<(), String> {
            if self.write_fails {
                return Err("read-only".into());
            }
            self.writes.set(self.writes.get() + 1);
            *self.contents.borrow_mut() = Some(contents.to_owned());
            Ok(())
        }
    }

    fn plist_for(exe: &str) -> String {
        format!(
            "<?xml version=\"1.0\"?>\n<plist version=\"1.0\"><dict>\n<key>Label</key><string>Mullion</string>\n<key>ProgramArguments</key>\n<array>\n<string>{exe}</string>\n<string>--background</string>\n</array>\n<key>RunAtLoad</key><true/></dict></plist>"
        )
    }

    const OLD: &str = "/Applications/Mullion Helper.app/Contents/MacOS/mullion-helper";
    const NEW: &str = "/Applications/Mullion.app/Contents/MacOS/mullion-helper";

    #[test]
    fn a_matching_plist_is_not_written() {
        let (entry, plist) = (Fake::enabled(), FakePlist::with(Some(&plist_for(NEW))));
        assert_eq!(sync_program_path(&entry, &plist, NEW), SyncOutcome::InSync);
        assert_eq!(plist.writes.get(), 0);
        assert!(entry.calls.borrow().is_empty());
    }

    #[test]
    fn a_stale_path_is_rewritten_and_keeps_the_other_arguments() {
        let (entry, plist) = (Fake::enabled(), FakePlist::with(Some(&plist_for(OLD))));
        assert_eq!(
            sync_program_path(&entry, &plist, NEW),
            SyncOutcome::Rewritten
        );
        assert_eq!(
            plist.contents.borrow().as_deref(),
            Some(plist_for(NEW).as_str())
        );
        assert!(entry.calls.borrow().is_empty());
    }

    #[test]
    fn paths_with_xml_metacharacters_round_trip() {
        let exe = "/Applications/R&D <x>.app/Contents/MacOS/mullion-helper";
        let (entry, plist) = (Fake::enabled(), FakePlist::with(Some(&plist_for(OLD))));
        assert_eq!(
            sync_program_path(&entry, &plist, exe),
            SyncOutcome::Rewritten
        );
        let written = plist.contents.borrow().clone().unwrap();
        assert_eq!(first_program_argument(&written).as_deref(), Some(exe));
        assert_eq!(sync_program_path(&entry, &plist, exe), SyncOutcome::InSync);
    }

    #[test]
    fn a_missing_plist_means_launch_at_login_is_off_and_is_never_created() {
        // The plugin reports "enabled" as "the plist exists", so a missing
        // plist reads as disabled.
        let (entry, plist) = (Fake::default(), FakePlist::with(None));
        assert_eq!(
            sync_program_path(&entry, &plist, NEW),
            SyncOutcome::Disabled
        );
        assert!(entry.calls.borrow().is_empty());
        assert_eq!(plist.writes.get(), 0);
    }

    #[test]
    fn a_disk_image_or_translocated_path_never_rewrites_the_plist() {
        for exe in [
            "/Volumes/Mullion/Mullion.app/Contents/MacOS/mullion-helper",
            "/private/var/folders/x/AppTranslocation/ABC/d/Mullion.app/Contents/MacOS/mullion-helper",
        ] {
            let (entry, plist) = (Fake::enabled(), FakePlist::with(Some(&plist_for(NEW))));
            assert_eq!(sync_program_path(&entry, &plist, exe), SyncOutcome::TransientPath);
            assert_eq!(plist.writes.get(), 0);
            assert!(entry.calls.borrow().is_empty());
        }
    }

    #[test]
    fn an_unparseable_plist_is_recreated() {
        let (entry, plist) = (Fake::enabled(), FakePlist::with(Some("bplist00\u{1}")));
        assert_eq!(
            sync_program_path(&entry, &plist, NEW),
            SyncOutcome::Recreated
        );
    }

    #[test]
    fn launch_at_login_off_never_creates_or_writes() {
        for contents in [None, Some(plist_for(OLD))] {
            let (entry, plist) = (Fake::default(), FakePlist::with(contents.as_deref()));
            assert_eq!(
                sync_program_path(&entry, &plist, NEW),
                SyncOutcome::Disabled
            );
            assert_eq!(plist.writes.get(), 0);
            assert!(entry.calls.borrow().is_empty());
        }
    }

    #[test]
    fn a_failed_write_is_reported() {
        let entry = Fake::enabled();
        let plist = FakePlist {
            write_fails: true,
            ..FakePlist::with(Some(&plist_for(OLD)))
        };
        assert_eq!(
            sync_program_path(&entry, &plist, NEW),
            SyncOutcome::Failed("read-only".into())
        );
    }
}

//! macOS: renames an upgraded `Mullion Helper.app` to `Mullion.app`.
//!
//! The in-app updater replaces the bundle at its existing path, so an install
//! that predates the "Mullion Helper" → "Mullion" rename keeps the old file
//! name, and macOS takes the Dock and Finder name from that file name. The
//! decision is a pure function over a small filesystem trait so every case is
//! unit-tested with fakes; nothing is ever copied or deleted.

// The decision logic is only called by the macOS paths; it is still
// compiled and tested everywhere.
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use std::path::{Path, PathBuf};

pub const OLD_BUNDLE: &str = "Mullion Helper.app";
pub const NEW_BUNDLE: &str = "Mullion.app";

/// The filesystem operations the decision needs.
pub trait Fs {
    /// Anything at `path`, including a dangling symlink.
    fn exists(&self, path: &Path) -> bool;
    fn is_file(&self, path: &Path) -> bool;
    /// Whether entries can be created in (and so renamed within) `dir`.
    fn dir_writable(&self, dir: &Path) -> bool;
    fn rename(&self, from: &Path, to: &Path) -> Result<(), String>;
}

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Not an installed `Mullion Helper.app` (already renamed, dev run, …).
    NotApplicable,
    /// Renamed. `executable` is where the running binary lives now.
    Renamed { executable: PathBuf },
    /// Left under the old name; the reason is for the log.
    Skipped(String),
}

/// `…/Mullion Helper.app/Contents/MacOS/<bin>` → `…/Mullion Helper.app`.
fn bundle_of(exe: &Path) -> Option<&Path> {
    let bundle = exe.parent()?.parent()?.parent()?;
    (exe.parent()?.file_name()? == "MacOS" && exe.parent()?.parent()?.file_name()? == "Contents")
        .then_some(bundle)
}

pub fn rename_running_bundle(fs: &dyn Fs, exe: &Path) -> Outcome {
    let Some(bundle) = bundle_of(exe) else {
        return Outcome::NotApplicable;
    };
    if bundle.file_name().and_then(|name| name.to_str()) != Some(OLD_BUNDLE) {
        return Outcome::NotApplicable;
    }
    // A disk image or translocated copy is not an install; renaming it would
    // only relaunch once per launch-from-image.
    if crate::autostart_rename::is_transient_path(&exe.to_string_lossy()) {
        return Outcome::NotApplicable;
    }
    // A `cargo run`/dev binary is never inside such a folder, but a stray
    // folder with this name is not a bundle either.
    if !fs.is_file(&bundle.join("Contents/Info.plist")) {
        return Outcome::NotApplicable;
    }
    let Some(parent) = bundle.parent() else {
        return Outcome::NotApplicable;
    };
    let target = parent.join(NEW_BUNDLE);
    if fs.exists(&target) {
        return Outcome::Skipped(format!(
            "{} already exists next to the app",
            target.display()
        ));
    }
    if !fs.dir_writable(parent) {
        return Outcome::Skipped(format!("{} is not writable", parent.display()));
    }
    if let Err(error) = fs.rename(bundle, &target) {
        return Outcome::Skipped(format!("rename failed: {error}"));
    }
    let executable = target
        .join("Contents/MacOS")
        .join(exe.file_name().unwrap_or_default());
    Outcome::Renamed { executable }
}

#[cfg(target_os = "macos")]
struct RealFs;

#[cfg(target_os = "macos")]
impl Fs for RealFs {
    fn exists(&self, path: &Path) -> bool {
        std::fs::symlink_metadata(path).is_ok()
    }
    fn is_file(&self, path: &Path) -> bool {
        path.is_file()
    }
    fn dir_writable(&self, dir: &Path) -> bool {
        // Probe by creating and removing a uniquely named file: permission
        // bits alone miss ACLs and read-only volumes.
        let probe = dir.join(format!(".mullion-rename-probe-{}", std::process::id()));
        let writable = std::fs::File::create_new(&probe).is_ok();
        let _ = std::fs::remove_file(&probe);
        writable
    }
    fn rename(&self, from: &Path, to: &Path) -> Result<(), String> {
        std::fs::rename(from, to).map_err(|error| error.to_string())
    }
}

/// Renames the running bundle and relaunches from the new path. The process
/// keeps stale path state after a rename (`current_exe`, which the updater
/// uses to find the bundle to replace, and the worker/resource lookups), so
/// a fresh start is the only consistent state. Returns only if the app should
/// keep running under whatever name it has.
#[cfg(target_os = "macos")]
pub fn rename_and_relaunch() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    match rename_running_bundle(&RealFs, &exe) {
        Outcome::NotApplicable => {}
        Outcome::Skipped(reason) => {
            log::info!("keeping the \"{OLD_BUNDLE}\" bundle name: {reason}")
        }
        Outcome::Renamed { executable } => {
            let bundle = executable
                .ancestors()
                .nth(3)
                .map(Path::to_path_buf)
                .unwrap_or_default();
            // Wait for this process to exit (single-instance) before the new
            // copy starts; `open` also makes LaunchServices register the new
            // path, so `mullion://` keeps resolving without `lsregister`.
            let background = std::env::args().any(|arg| arg == "--background");
            let mut command = std::process::Command::new("/bin/sh");
            command
                .arg("-c")
                .arg("sleep 1; exec /usr/bin/open \"$@\"")
                .arg("sh")
                .arg(&bundle);
            if background {
                command.args(["--args", "--background"]);
            }
            match command.spawn() {
                Ok(_) => {
                    log::info!(
                        "renamed {OLD_BUNDLE} to {NEW_BUNDLE}; relaunching from {}",
                        bundle.display()
                    );
                    std::process::exit(0);
                }
                Err(error) => {
                    // Keep one consistent state: back under the old name.
                    let restored = std::fs::rename(&bundle, bundle.with_file_name(OLD_BUNDLE));
                    log::warn!(
                        "renamed {OLD_BUNDLE} but could not relaunch ({error}); rename undone: {}",
                        restored.is_ok()
                    );
                }
            }
        }
    }
}

#[cfg(not(target_os = "macos"))]
pub fn rename_and_relaunch() {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::HashSet;

    #[derive(Default)]
    struct FakeFs {
        present: HashSet<PathBuf>,
        read_only: HashSet<PathBuf>,
        rename_fails: bool,
        renames: RefCell<Vec<(PathBuf, PathBuf)>>,
    }

    impl FakeFs {
        /// An installed bundle named `name` inside `dir`, with its Info.plist.
        fn with_bundle(dir: &str, name: &str) -> Self {
            let mut fs = FakeFs::default();
            fs.present.insert(PathBuf::from(dir).join(name));
            fs.present
                .insert(PathBuf::from(dir).join(name).join("Contents/Info.plist"));
            fs
        }
    }

    impl Fs for FakeFs {
        fn exists(&self, path: &Path) -> bool {
            self.present.contains(path)
        }
        fn is_file(&self, path: &Path) -> bool {
            self.present.contains(path)
        }
        fn dir_writable(&self, dir: &Path) -> bool {
            !self.read_only.contains(dir)
        }
        fn rename(&self, from: &Path, to: &Path) -> Result<(), String> {
            if self.rename_fails {
                return Err("operation not permitted".into());
            }
            self.renames
                .borrow_mut()
                .push((from.to_path_buf(), to.to_path_buf()));
            Ok(())
        }
    }

    fn exe(dir: &str, name: &str) -> PathBuf {
        PathBuf::from(dir)
            .join(name)
            .join("Contents/MacOS/mullion-helper")
    }

    #[test]
    fn renames_in_applications() {
        let fs = FakeFs::with_bundle("/Applications", OLD_BUNDLE);
        assert_eq!(
            rename_running_bundle(&fs, &exe("/Applications", OLD_BUNDLE)),
            Outcome::Renamed {
                executable: exe("/Applications", NEW_BUNDLE)
            }
        );
        assert_eq!(
            *fs.renames.borrow(),
            [(
                PathBuf::from("/Applications/Mullion Helper.app"),
                PathBuf::from("/Applications/Mullion.app")
            )]
        );
    }

    #[test]
    fn renames_outside_applications_in_the_same_directory() {
        let fs = FakeFs::with_bundle("/Users/a/Apps", OLD_BUNDLE);
        assert_eq!(
            rename_running_bundle(&fs, &exe("/Users/a/Apps", OLD_BUNDLE)),
            Outcome::Renamed {
                executable: exe("/Users/a/Apps", NEW_BUNDLE)
            }
        );
    }

    #[test]
    fn an_existing_target_is_left_alone() {
        let mut fs = FakeFs::with_bundle("/Applications", OLD_BUNDLE);
        fs.present
            .insert(PathBuf::from("/Applications/Mullion.app"));
        assert!(matches!(
            rename_running_bundle(&fs, &exe("/Applications", OLD_BUNDLE)),
            Outcome::Skipped(_)
        ));
        assert!(fs.renames.borrow().is_empty());
    }

    #[test]
    fn a_read_only_parent_is_left_alone() {
        let mut fs = FakeFs::with_bundle("/Applications", OLD_BUNDLE);
        fs.read_only.insert(PathBuf::from("/Applications"));
        assert!(matches!(
            rename_running_bundle(&fs, &exe("/Applications", OLD_BUNDLE)),
            Outcome::Skipped(_)
        ));
        assert!(fs.renames.borrow().is_empty());
    }

    #[test]
    fn a_failed_rename_is_reported_not_raised() {
        let mut fs = FakeFs::with_bundle("/Applications", OLD_BUNDLE);
        fs.rename_fails = true;
        assert_eq!(
            rename_running_bundle(&fs, &exe("/Applications", OLD_BUNDLE)),
            Outcome::Skipped("rename failed: operation not permitted".into())
        );
    }

    #[test]
    fn other_names_and_dev_runs_are_not_applicable() {
        let fs = FakeFs::with_bundle("/Applications", NEW_BUNDLE);
        for path in [
            exe("/Applications", NEW_BUNDLE),
            PathBuf::from("/repo/src-tauri/target/debug/mullion-helper"),
            PathBuf::from("/Applications/Mullion Helper.app/mullion-helper"),
        ] {
            assert_eq!(rename_running_bundle(&fs, &path), Outcome::NotApplicable);
        }
        assert!(fs.renames.borrow().is_empty());
    }

    #[test]
    fn disk_images_and_translocated_copies_are_not_renamed() {
        for dir in [
            "/Volumes/Mullion",
            "/private/var/folders/x/AppTranslocation/ABC/d",
        ] {
            let fs = FakeFs::with_bundle(dir, OLD_BUNDLE);
            assert_eq!(
                rename_running_bundle(&fs, &exe(dir, OLD_BUNDLE)),
                Outcome::NotApplicable
            );
            assert!(fs.renames.borrow().is_empty());
        }
    }

    #[test]
    fn a_folder_without_an_info_plist_is_not_a_bundle() {
        let mut fs = FakeFs::default();
        fs.present
            .insert(PathBuf::from("/Applications/Mullion Helper.app"));
        assert_eq!(
            rename_running_bundle(&fs, &exe("/Applications", OLD_BUNDLE)),
            Outcome::NotApplicable
        );
    }
}

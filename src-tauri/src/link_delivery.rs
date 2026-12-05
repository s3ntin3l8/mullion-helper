//! Getting `mullion://` links from the OS into `HostPairing` safely.
//!
//! - [`StartupGate`] holds links delivered before setup has run (macOS can
//!   deliver `RunEvent::Opened` on a cold launch before setup) and releases
//!   them once it has.
//! - [`ConsumedLinks`] stops a startup-argv link being accepted twice. On
//!   Windows/Linux the link is an argument of the Helper process, and a restart
//!   or update relaunch could hand the same argument back. Only a SHA-256 of
//!   the link and when it was seen are stored, never the link or its code.
//! - [`without_pairing_links`] strips links from the argv that Tauri keeps
//!   for `app.restart()` and the Windows updater's relaunch (`/ARGS`).

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
};

/// How long a consumed startup link stays remembered. Longer than the
/// pending-request TTL, so a relaunch can't resurrect a link the user already
/// saw, confirmed, cancelled or let expire.
const CONSUMED_WINDOW_MINUTES: i64 = 15;
const CONSUMED_FILE: &str = "consumed-pairing-links.json";

/// Whether an argument is a `mullion:` link (case-insensitive scheme).
pub fn is_pairing_link(argument: &str) -> bool {
    argument
        .get(..8)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("mullion:"))
}

/// `args` with every `mullion:` link removed, keeping the executable path and
/// everything else in order. A non-UTF-8 argument can't be a link and is kept.
pub fn without_pairing_links(args: Vec<OsString>) -> Vec<OsString> {
    args.into_iter()
        .filter(|argument| !argument.to_str().is_some_and(is_pairing_link))
        .collect()
}

/// Links that arrived before setup, released once setup has run.
#[derive(Default)]
pub struct StartupGate {
    ready: bool,
    queued: Vec<String>,
}

impl StartupGate {
    /// Links to ingest now: all of them once setup has run, none before
    /// (they're queued instead).
    pub fn offer(&mut self, links: Vec<String>) -> Vec<String> {
        if self.ready {
            links
        } else {
            self.queued.extend(links);
            Vec::new()
        }
    }

    /// Marks setup as done and returns what was queued, in arrival order.
    pub fn open(&mut self) -> Vec<String> {
        self.ready = true;
        std::mem::take(&mut self.queued)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Record {
    sha256: String,
    seen_at: DateTime<Utc>,
}

fn digest(link: &str) -> String {
    Sha256::digest(link.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Prunes stale records and records `link`. Returns whether it was already
/// seen within the window.
fn check_and_record(records: &mut Vec<Record>, link: &str, now: DateTime<Utc>) -> bool {
    let window = Duration::minutes(CONSUMED_WINDOW_MINUTES);
    // A record from the future (clock moved back) is kept until it ages out
    // of the window from its own timestamp; it still blocks a replay.
    records.retain(|record| now - record.seen_at < window);
    let sha256 = digest(link);
    let seen = records.iter().any(|record| record.sha256 == sha256);
    if !seen {
        records.push(Record {
            sha256,
            seen_at: now,
        });
    }
    seen
}

/// The on-disk "consumed startup links" record in the app data directory.
pub struct ConsumedLinks {
    path: PathBuf,
}

impl ConsumedLinks {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            path: data_dir.join(CONSUMED_FILE),
        }
    }

    /// Keeps only the startup links not consumed within the window, recording
    /// each as consumed. Never logs a link. A storage failure fails open (the
    /// link is still accepted): the confirm screen remains the real defence.
    pub fn filter_fresh(&self, links: Vec<String>, now: DateTime<Utc>) -> Vec<String> {
        if links.is_empty() {
            return links;
        }
        let mut records: Vec<Record> = std::fs::read(&self.path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        let fresh: Vec<String> = links
            .into_iter()
            .filter(|link| {
                let replayed = check_and_record(&mut records, link, now);
                if replayed {
                    log::info!(
                        "ignored a pairing link from startup arguments that was already used"
                    );
                }
                !replayed
            })
            .collect();
        if let Some(parent) = self.path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(bytes) = serde_json::to_vec(&records) {
            if let Err(error) = std::fs::write(&self.path, bytes) {
                log::warn!("could not record consumed pairing links: {error}");
            }
        }
        fresh
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pairing_link::tests::{link_for, CODE};

    #[test]
    fn strips_only_pairing_links_from_relaunch_args() {
        let args: Vec<OsString> = [
            "/Applications/Mullion Helper",
            "MULLION://pair?url=x&code=y",
            "--background",
            "https://x.test",
            "mullion:",
        ]
        .into_iter()
        .map(OsString::from)
        .collect();
        assert_eq!(
            without_pairing_links(args),
            [
                "/Applications/Mullion Helper",
                "--background",
                "https://x.test"
            ]
            .map(OsString::from)
        );
    }

    #[test]
    fn the_gate_queues_until_setup_then_passes_through() {
        let mut gate = StartupGate::default();
        assert!(gate.offer(vec!["a".into()]).is_empty());
        assert!(gate.offer(vec!["b".into()]).is_empty());
        assert_eq!(gate.open(), ["a", "b"]);
        assert_eq!(gate.offer(vec!["c".into()]), ["c"]);
        assert!(gate.open().is_empty());
    }

    #[test]
    fn a_consumed_link_is_refused_within_the_window_only() {
        let link = link_for("https://a.test");
        let start = Utc::now();
        let mut records = Vec::new();
        assert!(!check_and_record(&mut records, &link, start));
        assert!(check_and_record(
            &mut records,
            &link,
            start + Duration::minutes(14)
        ));
        assert!(!check_and_record(
            &mut records,
            &link_for("https://b.test"),
            start + Duration::minutes(1)
        ));
        assert!(!check_and_record(
            &mut records,
            &link,
            start + Duration::minutes(15)
        ));
    }

    #[test]
    fn the_record_on_disk_holds_hashes_not_links() {
        let dir = std::env::temp_dir().join(format!(
            "helper-consumed-links-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        let consumed = ConsumedLinks::new(&dir);
        let link = link_for("https://a.test");
        let now = Utc::now();
        assert_eq!(
            consumed.filter_fresh(vec![link.clone()], now),
            std::slice::from_ref(&link)
        );
        // A relaunch with the same argument is ignored; a new link isn't.
        let other = link_for("https://b.test");
        assert_eq!(
            consumed.filter_fresh(vec![link.clone(), other.clone()], now),
            [other]
        );
        let stored = std::fs::read_to_string(dir.join(CONSUMED_FILE)).unwrap();
        assert!(!stored.contains(CODE), "{stored}");
        assert!(!stored.contains("a.test"), "{stored}");
        assert!(stored.contains(&digest(&link)));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_unreadable_record_fails_open() {
        let dir = std::env::temp_dir().join(format!(
            "helper-consumed-links-bad-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(CONSUMED_FILE), b"not json").unwrap();
        let link = link_for("https://a.test");
        assert_eq!(
            ConsumedLinks::new(&dir).filter_fresh(vec![link.clone()], Utc::now()),
            [link]
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}

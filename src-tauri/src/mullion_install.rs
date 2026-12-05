//! Finding the local Mullion install and reading it through `mullion-host`.
//!
//! The contract is Mullion's own (deploy/README.md, "Machine-level commands
//! (`mullion-host`)"): every install writes `<home>/install.json`, whose
//! `hostCli` is the exact argv that runs `mullion-host`. The Helper never
//! reads the install's `.env`, identity or credential files itself.
//!
//! Where an install is looked for, in order:
//! 1. `mullionHome` in the Helper's own `mullion.json` (in its app data
//!    directory), for an install somewhere else;
//! 2. the install root the Helper's own installer run uses
//!    ([`default_install_root`]): `%LOCALAPPDATA%\Mullion` on Windows (the
//!    Windows installer's default), `~/opt/mullion` elsewhere;
//! 3. on macOS/Linux, `~/opt/mullion-agent` (the agent example in Mullion's
//!    docs).

use crate::child_run::{self, RunError};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    path::{Path, PathBuf},
    time::Duration,
};

pub const INSTALL_JSON: &str = "install.json";
/// The Helper's own file naming a non-default install root.
pub const CONFIG_FILE: &str = "mullion.json";
/// The `status --json` schema this Helper understands. Mullion bumps it only
/// when a field is removed, renamed or changes meaning.
pub const SUPPORTED_SCHEMA: u64 = 1;
/// `status` waits up to ~2 s for GitHub; Node's startup adds a little.
const STATUS_DEADLINE: Duration = Duration::from_secs(20);
/// `update` resolves the release before it answers.
const UPDATE_DEADLINE: Duration = Duration::from_secs(120);

/// What `install.sh` writes to `<home>/install.json`. Every field is optional:
/// an older release may write fewer.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct InstallJson {
    pub role: Option<String>,
    pub version: Option<String>,
    pub home: Option<String>,
    pub env_file: Option<String>,
    pub log_file: Option<String>,
    pub service: Option<String>,
    /// Windows only; the same as `service`.
    pub task_name: Option<String>,
    pub node: Option<String>,
    /// `[node, "<home>/current/dist/cli/host.mjs"]`. Absent before
    /// `mullion-host` existed.
    pub host_cli: Option<Vec<String>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Install {
    pub dir: PathBuf,
    pub info: InstallJson,
}

impl Install {
    /// `mullion-host`, if this install has one.
    pub fn host_cli(&self) -> Option<HostCli> {
        let argv = self.info.host_cli.as_ref()?;
        if argv.is_empty() || argv.iter().any(|part| part.trim().is_empty()) {
            return None;
        }
        Some(HostCli { argv: argv.clone() })
    }

    pub fn is_primary(&self) -> bool {
        self.info.role.as_deref() == Some("primary")
    }
}

fn home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    let home = std::env::var_os("USERPROFILE");
    #[cfg(not(windows))]
    let home = std::env::var_os("HOME");
    home.filter(|home| !home.is_empty()).map(PathBuf::from)
}

/// Where the Helper's installer run puts Mullion, and the first default place
/// it looks for an install.
pub fn default_install_root() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("LOCALAPPDATA")
            .filter(|dir| !dir.is_empty())
            .map(|dir| PathBuf::from(dir).join("Mullion"))
    }
    #[cfg(not(windows))]
    {
        home_dir().map(|home| home.join("opt").join("mullion"))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct HelperConfig {
    mullion_home: Option<String>,
}

fn configured_home(data_dir: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(data_dir.join(CONFIG_FILE)).ok()?;
    let config: HelperConfig = serde_json::from_str(&text).ok()?;
    let home = config.mullion_home?;
    let home = home.trim();
    if home.is_empty() {
        return None;
    }
    // `~/…` is the form people write; expand it.
    match home.strip_prefix("~/").or(home.strip_prefix("~\\")) {
        Some(rest) => home_dir().map(|dir| dir.join(rest)),
        None => Some(PathBuf::from(home)),
    }
}

/// `mullion-host`, relative to an install root.
const HOST_CLI_SCRIPT: &str = "current/dist/cli/host.mjs";

/// A release directory without a usable `install.json`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Leftover {
    #[default]
    None,
    /// `mullion-host` is there: `install.sh` links `current` and pairs
    /// *before* it writes `install.json`, so a run that failed at pairing
    /// (an invalid code, a deadline kill) leaves this. The installer is
    /// idempotent into the same root, so it is simply run again.
    Partial,
    /// A release from before `mullion-host` (and `install.json`): too old
    /// to pair from the Helper.
    Legacy,
}

/// The ordered install roots to look in. See the module docs.
#[derive(Clone, Debug)]
pub struct Locator {
    candidates: Vec<PathBuf>,
}

impl Locator {
    #[cfg(test)]
    pub fn new(candidates: Vec<PathBuf>) -> Self {
        Self { candidates }
    }

    pub fn for_data_dir(data_dir: &Path) -> Self {
        let mut candidates = Vec::new();
        candidates.extend(configured_home(data_dir));
        candidates.extend(default_install_root());
        #[cfg(not(windows))]
        candidates.extend(home_dir().map(|home| home.join("opt").join("mullion-agent")));
        candidates.dedup();
        Self { candidates }
    }

    /// What the first candidate holding a release (`current`) but no usable
    /// `install.json` is, if there is one.
    pub fn leftover(&self) -> Leftover {
        let Some(dir) = self
            .candidates
            .iter()
            .find(|dir| dir.join("current").exists())
        else {
            return Leftover::None;
        };
        if dir.join(HOST_CLI_SCRIPT).exists() {
            Leftover::Partial
        } else {
            Leftover::Legacy
        }
    }

    /// The first candidate holding a well-formed `install.json`.
    pub fn find(&self) -> Option<Install> {
        self.candidates.iter().find_map(|dir| {
            let text = std::fs::read_to_string(dir.join(INSTALL_JSON)).ok()?;
            let info = serde_json::from_str::<InstallJson>(&text).ok()?;
            Some(Install {
                dir: dir.clone(),
                info,
            })
        })
    }
}

/// `status --json`'s `sessions`.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct Sessions {
    pub alive: u64,
    pub tracked: u64,
}

/// `status --json`'s `channel` (agent only).
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Channel {
    pub state: String,
    pub primary_origin: Option<String>,
    pub last_error: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UpdateInfo {
    #[serde(default)]
    pub available: bool,
    pub target_version: Option<String>,
}

/// `mullion-host status --json`, schema 1. Unknown fields are ignored (an
/// added field doesn't bump the schema).
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct HostStatus {
    pub schema_version: u64,
    #[serde(default)]
    pub installed: bool,
    pub role: Option<String>,
    pub version: Option<String>,
    pub home: Option<String>,
    #[serde(default)]
    pub running: bool,
    pub sessions: Option<Sessions>,
    #[serde(default)]
    pub paired: bool,
    pub channel: Option<Channel>,
    pub dashboard_url: Option<String>,
    pub update: Option<UpdateInfo>,
    pub update_phase: Option<String>,
    /// Not sent by any release yet: s3ntin3l8/mullion-session-manager#3865
    /// adds it (additively, no schema bump). When present, its `stale` is
    /// Mullion's own verdict on an in-flight phase.
    pub update_status: Option<UpdateStatus>,
}

/// `status --json`'s `updateStatus` (mullion-session-manager#3865).
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UpdateStatus {
    pub phase: Option<String>,
    #[serde(default)]
    pub stale: bool,
}

impl HostStatus {
    #[cfg(test)]
    pub fn is_agent(&self) -> bool {
        self.role.as_deref() == Some("agent")
    }

    pub fn is_primary(&self) -> bool {
        self.role.as_deref() == Some("primary")
    }

    /// The version an available update goes to.
    pub fn update_target(&self) -> Option<&str> {
        let update = self.update.as_ref()?;
        if !update.available {
            return None;
        }
        update.target_version.as_deref()
    }

    /// An update is running: `updatePhase` is one of Mullion's in-flight
    /// phases (`IN_FLIGHT_PHASES` in its update-apply.ts). A finished or
    /// failed update leaves its last phase behind, which isn't running.
    pub fn updating(&self) -> bool {
        if self
            .update_status
            .as_ref()
            .is_some_and(|status| status.stale)
        {
            return false;
        }
        matches!(
            self.update_phase.as_deref(),
            Some("downloading" | "installing" | "verifying" | "restarting")
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StatusReport {
    Known(Box<HostStatus>),
    /// A `schemaVersion` this Helper doesn't know: "update Mullion to use this".
    UnsupportedSchema(u64),
}

/// Parses `status --json`'s one object.
pub fn parse_status(stdout: &str) -> Option<StatusReport> {
    let value: Value = serde_json::from_str(stdout.trim()).ok()?;
    let schema = value.get("schemaVersion")?.as_u64()?;
    if schema != SUPPORTED_SCHEMA {
        return Some(StatusReport::UnsupportedSchema(schema));
    }
    serde_json::from_value(value)
        .ok()
        .map(|status| StatusReport::Known(Box::new(status)))
}

/// What the status probe last saw, shared with the tooling so the confirm
/// screen never has to run a program.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Observation {
    pub install: Option<Install>,
    /// `None` when there is no `mullion-host` to ask.
    pub report: Option<Result<StatusReport, String>>,
    /// Something answered Mullion's `/ready` on this computer.
    pub mullion_running: bool,
    /// No `install.json`, but a release directory (see [`Leftover`]).
    pub leftover: Leftover,
}

#[derive(Clone, Default)]
pub struct SharedObservation(std::sync::Arc<std::sync::Mutex<Observation>>);

impl SharedObservation {
    pub fn get(&self) -> Observation {
        self.0.lock().expect("observation mutex poisoned").clone()
    }

    pub fn set(&self, observation: Observation) {
        *self.0.lock().expect("observation mutex poisoned") = observation;
    }
}

/// What `update --json` answered.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct UpdateStarted {
    pub version: Option<String>,
    pub phase: Option<String>,
}

/// `mullion-host`, as `install.json`'s `hostCli` names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostCli {
    argv: Vec<String>,
}

impl HostCli {
    #[cfg(test)]
    pub fn new(argv: Vec<String>) -> Self {
        Self { argv }
    }

    /// A command running `mullion-host` with `args` (no console window on
    /// Windows). Never pass a secret here: argv is visible to every local
    /// user.
    pub fn command(&self, args: &[&str]) -> std::process::Command {
        let mut command = crate::headless_process::command(&self.argv[0]);
        command.args(&self.argv[1..]).args(args);
        command
    }

    pub fn status(&self) -> Result<StatusReport, String> {
        self.status_within(STATUS_DEADLINE)
    }

    /// [`Self::status`], waiting at most `limit` (and never longer than
    /// its own deadline): a pairing passes what is left of its own.
    pub fn status_within(&self, limit: Duration) -> Result<StatusReport, String> {
        let mut stdout = String::new();
        let finished = child_run::run(
            self.command(&["status", "--json"]),
            None,
            limit.min(STATUS_DEADLINE),
            &mut |line| {
                if stdout.len() < 64 * 1024 {
                    stdout.push_str(line);
                    stdout.push('\n');
                }
            },
        )
        .map_err(run_error)?;
        if finished.code != Some(0) {
            return Err(format!(
                "mullion-host status exited with {:?}",
                finished.code
            ));
        }
        parse_status(&stdout).ok_or_else(|| "mullion-host status printed no status".into())
    }

    /// Starts Mullion's self-update. The update runs on after this returns;
    /// `status`'s `updatePhase` follows it.
    pub fn update(&self) -> Result<UpdateStarted, String> {
        let mut last = None;
        let finished = child_run::run(
            self.command(&["update", "--json"]),
            None,
            UPDATE_DEADLINE,
            &mut |line| {
                if let Ok(value) = serde_json::from_str::<Value>(line) {
                    last = Some(value);
                }
            },
        )
        .map_err(run_error)?;
        let field = |name: &str| {
            last.as_ref()
                .and_then(|value| value.get(name))
                .and_then(Value::as_str)
                .map(str::to_owned)
        };
        match finished.code {
            Some(0) => Ok(UpdateStarted {
                version: field("version"),
                phase: field("phase"),
            }),
            // Already running: show its progress rather than an error.
            Some(12) => Ok(UpdateStarted {
                version: None,
                phase: None,
            }),
            code => Err(update_failure(code, field("error"))),
        }
    }
}

fn run_error(error: RunError) -> String {
    match error {
        RunError::Spawn(error) => format!("couldn't run mullion-host: {error}"),
        RunError::TimedOut => "mullion-host didn't answer in time".into(),
    }
}

/// Caps a child-controlled string for display. (`mullion-host update` never
/// sees a pairing code, so there is nothing to scrub here.)
fn cap(text: &str) -> String {
    if text.chars().count() > 500 {
        text.chars().take(500).collect::<String>() + "…"
    } else {
        text.to_owned()
    }
}

/// `update`'s exit codes (deploy/README.md) as a sentence for the window.
fn update_failure(code: Option<i32>, error: Option<String>) -> String {
    let summary = match code {
        Some(3) => "Mullion isn't installed here.",
        Some(11) => "There's no Mullion update to install.",
        Some(13) => "Mullion couldn't find the release to update to. Try again later.",
        Some(14) => "Mullion couldn't start the update.",
        _ => "Updating Mullion failed.",
    };
    match error.filter(|error| !error.trim().is_empty()) {
        // Child-controlled: capped like every other such string.
        Some(error) => format!("{summary} ({})", cap(error.trim())),
        None => summary.into(),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// `status --json` exactly as deploy/README.md documents it.
    pub const README_STATUS: &str = r#"{
  "schemaVersion": 1,
  "installed": true,
  "role": "agent",
  "version": "1.2.3",
  "home": "/Users/me/opt/mullion",
  "service": "com.mullion.agent",
  "running": true,
  "sessions": { "alive": 2, "tracked": 3 },
  "paired": true,
  "channel": {
    "state": "ready",
    "primaryOrigin": "https://mullion.example.com",
    "connectedAt": 1767225600000,
    "lastError": null,
    "updatedAt": 1767225600000
  },
  "dashboardUrl": "https://mullion.example.com",
  "update": { "available": true, "targetVersion": "1.3.0" },
  "updatePhase": "idle"
}"#;

    /// `notInstalledStatus` in src/host-cli/status.ts.
    pub const NOT_INSTALLED_STATUS: &str = r#"{"schemaVersion":1,"installed":false,"role":null,"version":null,"home":"/Users/me/opt/mullion","service":null,"running":false,"sessions":null,"paired":false,"channel":null,"dashboardUrl":null,"update":null,"updatePhase":null}"#;

    pub fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "helper-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parses_the_documented_status() {
        let Some(StatusReport::Known(status)) = parse_status(README_STATUS) else {
            panic!("not parsed");
        };
        assert!(status.installed && status.running && status.paired && status.is_agent());
        assert_eq!(status.version.as_deref(), Some("1.2.3"));
        assert_eq!(
            status.sessions,
            Some(Sessions {
                alive: 2,
                tracked: 3
            })
        );
        let channel = status.channel.as_ref().unwrap();
        assert_eq!(channel.state, "ready");
        assert_eq!(
            channel.primary_origin.as_deref(),
            Some("https://mullion.example.com")
        );
        assert_eq!(
            status.dashboard_url.as_deref(),
            Some("https://mullion.example.com")
        );
        assert_eq!(status.update_target(), Some("1.3.0"));
        assert!(!status.updating());
    }

    #[test]
    fn parses_not_installed_and_tolerates_added_fields() {
        let Some(StatusReport::Known(status)) = parse_status(NOT_INSTALLED_STATUS) else {
            panic!("not parsed");
        };
        assert!(!status.installed);
        assert_eq!(status.role, None);
        let added = README_STATUS.replacen('{', r#"{"somethingNew": [1, 2],"#, 1);
        assert!(matches!(parse_status(&added), Some(StatusReport::Known(_))));
    }

    #[test]
    fn an_unknown_schema_version_is_reported_not_parsed() {
        let newer = README_STATUS.replace("\"schemaVersion\": 1", "\"schemaVersion\": 2");
        assert_eq!(
            parse_status(&newer),
            Some(StatusReport::UnsupportedSchema(2))
        );
        // Even a v2 whose fields no longer parse as v1.
        assert_eq!(
            parse_status(r#"{"schemaVersion":7,"installed":"maybe"}"#),
            Some(StatusReport::UnsupportedSchema(7))
        );
        assert_eq!(parse_status(r#"{"installed":true}"#), None);
        assert_eq!(parse_status("not json"), None);
    }

    #[test]
    fn update_phase_and_target() {
        let status = HostStatus {
            update: Some(UpdateInfo {
                available: false,
                target_version: Some("1.2.3".into()),
            }),
            update_phase: Some("downloading".into()),
            ..Default::default()
        };
        assert_eq!(status.update_target(), None);
        assert!(status.updating());
        // Mullion's own staleness verdict (#3865), when it sends one, wins.
        let stale = HostStatus {
            update_phase: Some("downloading".into()),
            update_status: Some(UpdateStatus {
                phase: Some("downloading".into()),
                stale: true,
            }),
            ..Default::default()
        };
        assert!(!stale.updating());
        let parsed = parse_status(&README_STATUS.replacen(
            '{',
            r#"{"updateStatus":{"phase":"downloading","updatedAt":1767225600000,"stale":true},"#,
            1,
        ));
        let Some(StatusReport::Known(parsed)) = parsed else {
            panic!("not parsed");
        };
        assert!(parsed.update_status.unwrap().stale);
        for phase in ["idle", "failed", "done", ""] {
            let done = HostStatus {
                update_phase: Some(phase.into()),
                ..Default::default()
            };
            assert!(!done.updating(), "{phase}");
        }
    }

    #[test]
    fn the_locator_takes_the_first_well_formed_install_json() {
        let root = temp_dir("locator");
        let (broken, missing, good) = (root.join("a"), root.join("b"), root.join("c"));
        std::fs::create_dir_all(&broken).unwrap();
        std::fs::create_dir_all(&good).unwrap();
        std::fs::write(broken.join(INSTALL_JSON), "{not json").unwrap();
        std::fs::write(
            good.join(INSTALL_JSON),
            r#"{"role":"agent","version":"1.2.3","home":"/h","envFile":"/h/.env","logFile":"/h/logs/mullion.log","service":"com.mullion.agent","node":"/usr/bin/node","hostCli":["/usr/bin/node","/h/current/dist/cli/host.mjs"]}"#,
        )
        .unwrap();
        let found = Locator::new(vec![broken, missing, good.clone()])
            .find()
            .unwrap();
        assert_eq!(found.dir, good);
        assert_eq!(found.info.service.as_deref(), Some("com.mullion.agent"));
        assert_eq!(
            found.host_cli(),
            Some(HostCli::new(vec![
                "/usr/bin/node".into(),
                "/h/current/dist/cli/host.mjs".into()
            ]))
        );
        assert!(!found.is_primary());
        // A release without install.json is a leftover, not an install:
        // legacy without mullion-host, partial with it.
        let legacy = root.join("legacy");
        std::fs::create_dir_all(legacy.join("current")).unwrap();
        let locator = Locator::new(vec![legacy.clone()]);
        assert_eq!(locator.find(), None);
        assert_eq!(locator.leftover(), Leftover::Legacy);
        std::fs::create_dir_all(legacy.join("current/dist/cli")).unwrap();
        std::fs::write(legacy.join(HOST_CLI_SCRIPT), "").unwrap();
        assert_eq!(locator.leftover(), Leftover::Partial);
        assert_eq!(
            Locator::new(vec![root.join("none")]).leftover(),
            Leftover::None
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn an_old_install_json_has_no_host_cli() {
        // The Windows-only first version of the file (before mullion-host).
        let install = Install {
            dir: PathBuf::from("/h"),
            info: serde_json::from_str(
                r#"{"role":"agent","version":"0.3.1","home":"C:/Users/me/AppData/Local/Mullion","taskName":"Mullion-agent"}"#,
            )
            .unwrap(),
        };
        assert_eq!(install.host_cli(), None);
        let empty = Install {
            dir: PathBuf::from("/h"),
            info: InstallJson {
                host_cli: Some(vec!["node".into(), " ".into()]),
                ..Default::default()
            },
        };
        assert_eq!(empty.host_cli(), None);
    }

    #[test]
    fn the_configured_home_comes_first() {
        let data = temp_dir("config");
        std::fs::write(data.join(CONFIG_FILE), r#"{"mullionHome": "/srv/mullion"}"#).unwrap();
        let locator = Locator::for_data_dir(&data);
        assert_eq!(locator.candidates[0], PathBuf::from("/srv/mullion"));
        assert!(locator.candidates.len() >= 2);
        std::fs::write(data.join(CONFIG_FILE), r#"{"mullionHome": "  "}"#).unwrap();
        assert_eq!(
            Locator::for_data_dir(&data).candidates.first(),
            default_install_root().as_ref()
        );
        let _ = std::fs::remove_dir_all(data);
    }

    #[test]
    fn update_failures_read_as_sentences() {
        assert_eq!(
            update_failure(Some(11), Some("already on the latest release".into())),
            "There's no Mullion update to install. (already on the latest release)"
        );
        assert_eq!(update_failure(None, None), "Updating Mullion failed.");
        let long = update_failure(Some(14), Some("x".repeat(900)));
        assert!(long.chars().count() < 560, "{}", long.len());
    }

    #[cfg(unix)]
    #[test]
    fn the_cli_runs_status_and_update() {
        let dir = temp_dir("cli");
        let script = dir.join("host.sh");
        std::fs::write(
            &script,
            format!(
                "case \"$1\" in\n status) cat <<'EOF'\n{README_STATUS}\nEOF\n;;\n update) echo '{{\"schemaVersion\":1,\"status\":\"started\",\"exitCode\":0,\"version\":\"1.3.0\",\"phase\":\"downloading\"}}' ;;\nesac\n"
            ),
        )
        .unwrap();
        let cli = HostCli::new(vec!["sh".into(), script.display().to_string()]);
        assert!(matches!(cli.status(), Ok(StatusReport::Known(_))));
        assert_eq!(
            cli.update(),
            Ok(UpdateStarted {
                version: Some("1.3.0".into()),
                phase: Some("downloading".into())
            })
        );
        std::fs::write(
            &script,
            "echo '{\"schemaVersion\":1,\"status\":\"fail\",\"exitCode\":12,\"error\":\"in progress\"}'; exit 12\n",
        )
        .unwrap();
        assert!(cli.update().is_ok());
        std::fs::write(
            &script,
            "echo '{\"schemaVersion\":1,\"status\":\"fail\",\"exitCode\":13,\"error\":\"no asset\"}'; exit 13\n",
        )
        .unwrap();
        assert_eq!(
            cli.update().unwrap_err(),
            "Mullion couldn't find the release to update to. Try again later. (no asset)"
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}

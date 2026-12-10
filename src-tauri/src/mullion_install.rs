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

/// The Helper's own `mullion.json` as a JSON object. Each key is read and
/// type-checked on its own, so a mistake in one never disables another. A
/// file that exists but is not a JSON object is logged (the filename only,
/// never its content) and treated as empty.
fn warn_once(message: String) {
    use std::sync::{Mutex, OnceLock};
    static SEEN: OnceLock<Mutex<std::collections::HashSet<String>>> = OnceLock::new();
    let seen = SEEN.get_or_init(Default::default);
    if seen
        .lock()
        .expect("warn mutex poisoned")
        .insert(message.clone())
    {
        log::warn!("{message}");
    }
}

fn read_config(data_dir: &Path) -> Option<serde_json::Map<String, Value>> {
    let text = std::fs::read_to_string(data_dir.join(CONFIG_FILE)).ok()?;
    match serde_json::from_str::<Value>(&text) {
        Ok(Value::Object(map)) => Some(map),
        _ => {
            warn_once(format!("ignoring {CONFIG_FILE}: not a JSON object"));
            None
        }
    }
}

fn config_string(data_dir: &Path, key: &str) -> Option<String> {
    match read_config(data_dir)?.get(key)? {
        Value::String(text) => Some(text.clone()),
        _ => {
            warn_once(format!("ignoring `{key}` in {CONFIG_FILE}: not a string"));
            None
        }
    }
}

/// The optional `dashboardUrl` in the Helper's own `mullion.json`: where
/// "Open dashboard" goes instead of what the agent reports. Returned as
/// written (the caller validates it); `None` when the file or key is absent.
pub fn configured_dashboard_url(data_dir: &Path) -> Option<String> {
    config_string(data_dir, "dashboardUrl")
}

fn configured_home(data_dir: &Path) -> Option<PathBuf> {
    let home = config_string(data_dir, "mullionHome")?;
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

    /// The directories looked in, for the log.
    pub fn candidates_text(&self) -> String {
        self.candidates
            .iter()
            .map(|dir| dir.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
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
    /// macOS only: the "Mullion Server.app" wrapper
    /// (mullion-session-manager#3855, Mullion 0.3.75). Null elsewhere, when
    /// the install opted out, or when the check couldn't answer; absent on
    /// an older Mullion. A malformed object reads as absent rather than
    /// failing the whole status.
    #[serde(default, deserialize_with = "lenient")]
    pub macos_app_wrapper: Option<MacosAppWrapper>,
    /// macOS only: whether the server has Full Disk Access, as the server
    /// itself reports it (`granted`, `denied` or `unknown`); absent or null
    /// on an older server. A non-string reads as absent.
    #[serde(default, deserialize_with = "lenient")]
    pub macos_full_disk_access: Option<String>,
}

/// `status --json`'s `macosAppWrapper`: `macos-app-wrapper.sh check --json`'s
/// object plus the bundle's `path`. Every field is optional here: a reader
/// ignores what it doesn't know and tolerates what isn't there.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct MacosAppWrapper {
    pub path: Option<String>,
    pub exists: bool,
    pub signature_valid: bool,
    pub plist_points_at_wrapper: bool,
    /// `active`, `opt-out` or `fallback`.
    pub state: String,
    pub node_source: Option<String>,
    pub current_node: Option<String>,
    pub stale: bool,
}

/// `None` for a value that doesn't parse as `T`, instead of an error.
fn lenient<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::de::DeserializeOwned,
{
    let value = Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).ok())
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

/// What `wrapper refresh --json` did.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct WrapperRefreshed {
    /// The bundle, for the "add it in Full Disk Access" hint.
    pub path: Option<String>,
    /// A new binary: Full Disk Access must be granted to it again.
    pub rebuilt: bool,
    pub restarted: bool,
    /// Done, but restarting the server failed (exit 9).
    pub warning: Option<String>,
}

/// The connection settings `agent configure` changes. `None` leaves a value
/// as it is; `Some("")` clears it (the name and the roots). None of these is
/// a secret, so they go in argv; a field that ever is one must go to the
/// child on stdin instead, like `pair`'s code. Rust validates every value
/// ([`Self::validate`]) before anything is spawned.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ConnectionChanges {
    pub primary_url: Option<String>,
    pub name: Option<String>,
    /// The `.env`'s comma-separated form.
    pub projects_roots: Option<String>,
    /// The confirmation Rust issued when it asked the user to confirm this
    /// server URL change (`connection_settings`); only that turns on
    /// `force`.
    pub confirmation: Option<u64>,
    /// `--force`. Never read from the window: set by Rust once a
    /// `confirmation` it issued checks out.
    #[serde(skip)]
    pub force: bool,
}

/// The longest name Mullion accepts (`NAME_MAX` in its configure.ts).
const NAME_MAX: usize = 100;

/// Why a value would not read back from the agent's `.env` as written (the
/// same refusals as `envValueProblem` in Mullion's configure.ts), if it
/// wouldn't.
fn env_value_problem(value: &str) -> Option<&'static str> {
    if value.chars().any(char::is_control) {
        return Some("contains a line break or control character");
    }
    if value.contains('#') {
        return Some("contains '#'");
    }
    if value != value.trim() {
        return Some("starts or ends with whitespace");
    }
    let quote = |c: char| matches!(c, '"' | '\'' | '`');
    if value.starts_with(quote) || value.ends_with(quote) {
        return Some("starts or ends with a quote");
    }
    if !cfg!(windows) && value.contains('\\') {
        return Some("contains a backslash");
    }
    None
}

/// An http(s) base URL with no credentials, query or fragment; a path
/// prefix is allowed (Mullion's `normalizePrimaryBase`).
fn primary_url_problem(url: &str) -> Option<&'static str> {
    const PROBLEM: &str = "The server URL must be an http(s) address (like https://mullion.example.com), with no user name, password, query or fragment.";
    if env_value_problem(url).is_some() {
        return Some(PROBLEM);
    }
    let Ok(parsed) = url::Url::parse(url) else {
        return Some(PROBLEM);
    };
    let fine = matches!(parsed.scheme(), "http" | "https")
        && parsed.host_str().is_some_and(|host| !host.is_empty())
        && parsed.username().is_empty()
        && parsed.password().is_none()
        && parsed.query().is_none()
        && parsed.fragment().is_none()
        // `url` drops an empty `?`/`#`; the text still carries them.
        && !url.contains('?');
    (!fine).then_some(PROBLEM)
}

/// A root the agent can use: absolute, or under the home directory.
fn absolute_root(root: &str) -> bool {
    if root == "~" || root.starts_with("~/") || root.starts_with('/') {
        return true;
    }
    cfg!(windows) && {
        let bytes = root.as_bytes();
        root.starts_with("\\\\")
            || (bytes.len() >= 3
                && bytes[0].is_ascii_alphabetic()
                && bytes[1] == b':'
                && matches!(bytes[2], b'\\' | b'/'))
    }
}

impl ConnectionChanges {
    /// Nothing to change: `agent configure` only reports the values.
    pub fn is_empty(&self) -> bool {
        self.primary_url.is_none() && self.name.is_none() && self.projects_roots.is_none()
    }

    /// Every value as Mullion would accept it, checked here before anything
    /// is spawned (the window is not trusted to have done it).
    pub fn validate(&self) -> Result<(), String> {
        if (self.force || self.confirmation.is_some()) && self.primary_url.is_none() {
            return Err("Only a new server URL needs confirming.".into());
        }
        if let Some(problem) = self.primary_url.as_deref().and_then(primary_url_problem) {
            return Err(problem.into());
        }
        if let Some(name) = &self.name {
            if let Some(problem) = env_value_problem(name) {
                return Err(format!("The name {problem}."));
            }
            if name.chars().count() > NAME_MAX {
                return Err(format!("The name is longer than {NAME_MAX} characters."));
            }
        }
        if let Some(roots) = &self.projects_roots {
            for root in roots
                .split(',')
                .map(str::trim)
                .filter(|root| !root.is_empty())
            {
                if let Some(problem) = env_value_problem(root) {
                    return Err(format!("A project folder {problem}."));
                }
                if !absolute_root(root) {
                    return Err(
                        "Every project folder must be an absolute path (or start with ~/).".into(),
                    );
                }
            }
        }
        Ok(())
    }

    fn args(&self) -> Vec<&str> {
        let mut args = vec!["agent", "configure", "--json"];
        // `--flag value` as two tokens: mullion-host has no `--flag=value`.
        for (flag, value) in [
            ("--primary-url", &self.primary_url),
            ("--name", &self.name),
            ("--projects-roots", &self.projects_roots),
        ] {
            if let Some(value) = value {
                args.extend([flag, value.as_str()]);
            }
        }
        if self.force {
            args.push("--force");
        }
        args
    }
}

/// `agent configure --json`'s `effective`: what the agent runs with.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct EffectiveConnection {
    pub primary_url: Option<String>,
    pub name: Option<String>,
    pub projects_roots: Vec<String>,
    /// `override` when roots saved from the server's Settings → Hosts win
    /// over the `.env`'s; `env` otherwise.
    pub projects_roots_source: String,
}

/// What `agent configure` answered, for the window.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum Configured {
    Ok {
        changed: Vec<String>,
        restarted: bool,
        effective: Option<EffectiveConnection>,
        /// Saved, but restarting the agent failed (exit 9).
        #[serde(skip_serializing_if = "Option::is_none")]
        warning: Option<String>,
    },
    /// A new server URL on an agent that is added to a server (exit 15).
    /// Never sent to the window as is: `connection_settings` turns it into
    /// [`Configured::NeedsConfirmation`].
    PrimaryChangeRefused,
    /// The window must show `message` and, only if the user confirms, send
    /// the change again with `confirmation`.
    NeedsConfirmation { confirmation: u64, message: String },
    /// This Mullion has no `agent configure` (before 0.3.75).
    UpdateMullion,
}

/// `wrapper refresh` runs a check (5 s), `build` (up to 120 s) and a
/// restart (up to 30 s) in Mullion, after Node's own startup; killing it
/// early would report a failure for a refresh that went through.
const WRAPPER_REFRESH_DEADLINE: Duration = Duration::from_secs(240);
/// `agent configure` writes the `.env`, then restarts the service (up to
/// 30 s in Mullion): a deadline cut short would call a saved change failed.
const CONFIGURE_DEADLINE: Duration = Duration::from_secs(90);

/// A finished `--json` command: its exit code and its last JSON object.
struct JsonRun {
    code: Option<i32>,
    last: Option<Value>,
}

impl JsonRun {
    fn str(&self, name: &str) -> Option<String> {
        self.last
            .as_ref()
            .and_then(|value| value.get(name))
            .and_then(Value::as_str)
            .filter(|text| !text.trim().is_empty())
            .map(|text| cap(text.trim()))
    }

    fn flag(&self, name: &str) -> bool {
        self.last
            .as_ref()
            .and_then(|value| value.get(name))
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }

    /// An object in a schema this Helper doesn't know.
    fn unknown_schema(&self) -> bool {
        self.last
            .as_ref()
            .and_then(|value| value.get("schemaVersion"))
            .and_then(Value::as_u64)
            .is_some_and(|schema| schema != SUPPORTED_SCHEMA)
    }
}

/// Appends a child-controlled error to a sentence of our own.
fn with_detail(summary: &str, error: Option<String>) -> String {
    match error {
        Some(error) => format!("{summary} ({error})"),
        None => summary.into(),
    }
}

/// `wrapper refresh`'s exit codes (deploy/README.md) as an outcome.
fn wrapper_refresh_outcome(run: &JsonRun) -> Result<WrapperRefreshed, String> {
    if run.unknown_schema() {
        return Err(UPDATE_MULLION.into());
    }
    let refreshed = || WrapperRefreshed {
        path: run.str("path"),
        rebuilt: run.flag("rebuilt"),
        restarted: run.flag("restarted"),
        warning: None,
    };
    match run.code {
        Some(0) => Ok(refreshed()),
        // Rebuilt (so the grant is gone) even though the restart failed.
        Some(9) if run.last.is_some() => Ok(WrapperRefreshed {
            warning: Some(with_detail(
                "Restarting the Mullion server failed; restart it, or restart this computer.",
                run.str("error"),
            )),
            ..refreshed()
        }),
        // A Mullion before `wrapper refresh` answers with usage text only.
        Some(2) if run.last.is_none() => Err(UPDATE_MULLION.into()),
        Some(2) => Err("Refreshing the server wrapper only works on macOS.".into()),
        Some(3) => Err("Mullion isn't installed here.".into()),
        Some(16) => Err(
            "The Mullion server doesn't run from Mullion Server.app on this computer. Re-run the Mullion installer to set it up."
                .into(),
        ),
        Some(17) => Err(with_detail(
            "Mullion Server.app couldn't be built or signed.",
            run.str("error"),
        )),
        _ => Err(with_detail(
            "Refreshing the server wrapper failed.",
            run.str("error"),
        )),
    }
}

/// `agent configure`'s exit codes (deploy/README.md) as an outcome.
/// `probing`: the call carried no option (the window loading the values),
/// where a usage error can only mean a Mullion without the command.
fn configure_outcome(run: &JsonRun, probing: bool) -> Result<Configured, String> {
    if run.unknown_schema() {
        return Err(UPDATE_MULLION.into());
    }
    let effective = || {
        run.last
            .as_ref()
            .and_then(|value| value.get("effective"))
            .and_then(|value| serde_json::from_value::<EffectiveConnection>(value.clone()).ok())
    };
    let changed = || {
        run.last
            .as_ref()
            .and_then(|value| value.get("changed"))
            .and_then(|value| serde_json::from_value::<Vec<String>>(value.clone()).ok())
            .unwrap_or_default()
    };
    match run.code {
        Some(0) => Ok(Configured::Ok {
            changed: changed(),
            restarted: run.flag("restarted"),
            effective: effective(),
            warning: None,
        }),
        // The .env was written; only the restart failed.
        Some(9) if run.last.is_some() => Ok(Configured::Ok {
            changed: changed(),
            restarted: false,
            effective: effective(),
            warning: Some(with_detail(
                "Saved, but restarting Mullion failed; restart it, or restart this computer.",
                run.str("error"),
            )),
        }),
        Some(15) => Ok(Configured::PrimaryChangeRefused),
        Some(2) if probing && run.last.is_none() => Ok(Configured::UpdateMullion),
        Some(2) => Err(with_detail("Mullion refused that value.", run.str("error"))),
        Some(3) => Err("Mullion isn't installed here.".into()),
        Some(10) => Err(
            "This computer runs a Mullion server; these settings are for a computer added to one."
                .into(),
        ),
        _ => Err(with_detail(
            "Changing the connection settings failed.",
            run.str("error"),
        )),
    }
}

/// Also the answer to a `schemaVersion` this tray doesn't know, as for
/// `status` (Mullion's schemaVersion policy).
const UPDATE_MULLION: &str = "Update Mullion to use this.";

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

    /// Runs a `--json` command (nothing on stdin) and keeps its last JSON
    /// object.
    fn run_json(&self, args: &[&str], deadline: Duration) -> Result<JsonRun, String> {
        let mut last = None;
        let finished = child_run::run(self.command(args), None, deadline, &mut |line| {
            if let Ok(value @ Value::Object(_)) = serde_json::from_str::<Value>(line) {
                last = Some(value);
            }
        })
        .map_err(run_error)?;
        Ok(JsonRun {
            code: finished.code,
            last,
        })
    }

    /// macOS: rebuilds "Mullion Server.app" if it needs it and restarts the
    /// server (`wrapper refresh --json`). Mullion builds and signs the
    /// bundle; the Helper only asks it to.
    pub fn wrapper_refresh(&self) -> Result<WrapperRefreshed, String> {
        let run = self.run_json(&["wrapper", "refresh", "--json"], WRAPPER_REFRESH_DEADLINE)?;
        wrapper_refresh_outcome(&run)
    }

    /// `agent configure --json`, the one writer of the agent's connection
    /// settings: the Helper never edits its `.env`. With no change it only
    /// reports the values the agent runs with.
    pub fn agent_configure(&self, changes: &ConnectionChanges) -> Result<Configured, String> {
        changes.validate()?;
        let args = changes.args();
        let run = self.run_json(&args, CONFIGURE_DEADLINE)?;
        configure_outcome(&run, changes.is_empty())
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
    fn a_bad_key_does_not_disable_the_other() {
        let data = temp_dir("config-independent");
        std::fs::write(
            data.join(CONFIG_FILE),
            r#"{"mullionHome": "/srv/mullion", "dashboardUrl": 8080}"#,
        )
        .unwrap();
        assert_eq!(configured_dashboard_url(&data), None);
        assert_eq!(configured_home(&data), Some(PathBuf::from("/srv/mullion")));
        std::fs::write(
            data.join(CONFIG_FILE),
            r#"{"mullionHome": true, "dashboardUrl": "https://m.example.com"}"#,
        )
        .unwrap();
        assert_eq!(configured_home(&data), None);
        assert_eq!(
            configured_dashboard_url(&data).as_deref(),
            Some("https://m.example.com")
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

    /// `macosAppWrapper` exactly as deploy/README.md documents it.
    const README_WRAPPER: &str = r#"{"path": "/Users/me/opt/mullion/Mullion Server.app", "exists": true,
"signatureValid": true, "plistPointsAtWrapper": true, "state": "active",
"nodeSource": "/opt/homebrew/Cellar/node/26.1.0/bin/node", "currentNode":
"/opt/homebrew/Cellar/node/26.2.0/bin/node", "stale": true}"#;

    fn with_wrapper(wrapper: &str) -> HostStatus {
        let json = README_STATUS.replacen('{', &format!(r#"{{"macosAppWrapper": {wrapper},"#), 1);
        match parse_status(&json) {
            Some(StatusReport::Known(status)) => *status,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn parses_the_wrapper_check_and_tolerates_its_absence() {
        let wrapper = with_wrapper(README_WRAPPER).macos_app_wrapper.unwrap();
        assert_eq!(
            wrapper,
            MacosAppWrapper {
                path: Some("/Users/me/opt/mullion/Mullion Server.app".into()),
                exists: true,
                signature_valid: true,
                plist_points_at_wrapper: true,
                state: "active".into(),
                node_source: Some("/opt/homebrew/Cellar/node/26.1.0/bin/node".into()),
                current_node: Some("/opt/homebrew/Cellar/node/26.2.0/bin/node".into()),
                stale: true,
            }
        );
        // Null (not macOS, opted out) and absent (an older Mullion).
        assert_eq!(with_wrapper("null").macos_app_wrapper, None);
        let Some(StatusReport::Known(old)) = parse_status(README_STATUS) else {
            panic!("not parsed");
        };
        assert_eq!(old.macos_app_wrapper, None);
        // A partial object reads with defaults; a malformed one reads as
        // absent without costing the rest of the status.
        let partial = with_wrapper(r#"{"state": "fallback"}"#)
            .macos_app_wrapper
            .unwrap();
        assert_eq!(partial.state, "fallback");
        assert!(!partial.exists && !partial.stale && partial.path.is_none());
        for malformed in [r#"{"exists": "yes"}"#, "[1, 2]", "\"active\""] {
            let status = with_wrapper(malformed);
            assert_eq!(status.macos_app_wrapper, None, "{malformed}");
            assert!(status.running && status.paired, "{malformed}");
        }
    }

    #[test]
    fn parses_the_full_disk_access_report_and_tolerates_its_absence() {
        let with = |value: &str| {
            let json =
                README_STATUS.replacen('{', &format!(r#"{{"macosFullDiskAccess": {value},"#), 1);
            match parse_status(&json) {
                Some(StatusReport::Known(status)) => *status,
                other => panic!("{other:?}"),
            }
        };
        assert_eq!(
            with(r#""granted""#).macos_full_disk_access.as_deref(),
            Some("granted")
        );
        for absent in ["null", "true", "{}"] {
            let status = with(absent);
            assert_eq!(status.macos_full_disk_access, None, "{absent}");
            assert!(status.running && status.paired, "{absent}");
        }
        let Some(StatusReport::Known(old)) = parse_status(README_STATUS) else {
            panic!("not parsed");
        };
        assert_eq!(old.macos_full_disk_access, None);
    }

    fn json_run(code: i32, last: Option<&str>) -> JsonRun {
        JsonRun {
            code: Some(code),
            last: last.map(|text| serde_json::from_str(text).unwrap()),
        }
    }

    #[test]
    fn wrapper_refresh_exit_codes_read_as_outcomes() {
        // deploy/README.md's documented success.
        let ok = json_run(
            0,
            Some(
                r#"{"schemaVersion":1,"status":"ok","exitCode":0,"path":"/x/Mullion Server.app","rebuilt":true,"nodeSource":"/n","nodeSha256":"ab","restarted":true}"#,
            ),
        );
        assert_eq!(
            wrapper_refresh_outcome(&ok),
            Ok(WrapperRefreshed {
                path: Some("/x/Mullion Server.app".into()),
                rebuilt: true,
                restarted: true,
                warning: None,
            })
        );
        let restart_failed = wrapper_refresh_outcome(&json_run(
            9,
            Some(
                r#"{"schemaVersion":1,"status":"fail","exitCode":9,"error":"kickstart failed","path":"/x/Mullion Server.app","rebuilt":true,"restarted":false}"#,
            ),
        ))
        .unwrap();
        assert!(restart_failed.rebuilt && !restart_failed.restarted);
        assert!(restart_failed
            .warning
            .unwrap()
            .ends_with("(kickstart failed)"));
        // An older Mullion: a usage error, no JSON.
        assert_eq!(
            wrapper_refresh_outcome(&json_run(2, None)),
            Err(UPDATE_MULLION.into())
        );
        let fail = |code: i32| {
            wrapper_refresh_outcome(&json_run(
                code,
                Some(&format!(
                    r#"{{"schemaVersion":1,"status":"fail","exitCode":{code},"error":"why"}}"#
                )),
            ))
            .unwrap_err()
        };
        assert_eq!(
            fail(2),
            "Refreshing the server wrapper only works on macOS."
        );
        assert_eq!(fail(3), "Mullion isn't installed here.");
        assert!(
            fail(16).contains("Re-run the Mullion installer"),
            "{}",
            fail(16)
        );
        assert_eq!(
            fail(17),
            "Mullion Server.app couldn't be built or signed. (why)"
        );
        assert_eq!(fail(1), "Refreshing the server wrapper failed. (why)");
        assert_eq!(
            wrapper_refresh_outcome(&json_run(0, Some(r#"{"schemaVersion":2}"#))),
            Err(UPDATE_MULLION.into())
        );
    }

    #[test]
    fn agent_configure_exit_codes_read_as_outcomes() {
        let documented = r#"{"schemaVersion":1,"status":"ok","exitCode":0,"changed":["MULLION_AGENT_NAME"],"restarted":true,"effective":{"primaryUrl":"https://mullion.example.com","name":"Studio Mac","projectsRoots":["~/projects"],"projectsRootsSource":"env"}}"#;
        let effective = EffectiveConnection {
            primary_url: Some("https://mullion.example.com".into()),
            name: Some("Studio Mac".into()),
            projects_roots: vec!["~/projects".into()],
            projects_roots_source: "env".into(),
        };
        assert_eq!(
            configure_outcome(&json_run(0, Some(documented)), false),
            Ok(Configured::Ok {
                changed: vec!["MULLION_AGENT_NAME".into()],
                restarted: true,
                effective: Some(effective.clone()),
                warning: None,
            })
        );
        // The .env was written even though the restart failed.
        let Ok(Configured::Ok {
            changed,
            restarted,
            effective: saved,
            warning,
        }) = configure_outcome(
            &json_run(
                9,
                Some(&documented.replace("\"exitCode\":0", "\"exitCode\":9,\"error\":\"down\"")),
            ),
            false,
        )
        else {
            panic!("not saved");
        };
        assert_eq!(changed, ["MULLION_AGENT_NAME"]);
        assert!(!restarted);
        assert_eq!(saved, Some(effective));
        assert!(warning.unwrap().ends_with("(down)"));
        let fail = |code: i32| {
            json_run(
                code,
                Some(&format!(
                    r#"{{"schemaVersion":1,"status":"fail","exitCode":{code},"error":"why"}}"#
                )),
            )
        };
        assert_eq!(
            configure_outcome(&fail(15), false),
            Ok(Configured::PrimaryChangeRefused)
        );
        // Only an option-less call reads a bare usage error as "too old".
        assert_eq!(
            configure_outcome(&json_run(2, None), true),
            Ok(Configured::UpdateMullion)
        );
        assert!(configure_outcome(&json_run(2, None), false).is_err());
        assert_eq!(
            configure_outcome(&fail(2), true),
            Err("Mullion refused that value. (why)".into())
        );
        assert_eq!(
            configure_outcome(&fail(3), false),
            Err("Mullion isn't installed here.".into())
        );
        assert!(configure_outcome(&fail(10), false)
            .unwrap_err()
            .contains("Mullion server"));
    }

    #[test]
    fn configure_sends_only_what_changed_as_separate_tokens() {
        assert_eq!(
            ConnectionChanges::default().args(),
            ["agent", "configure", "--json"]
        );
        let changes = ConnectionChanges {
            primary_url: Some("https://m.example.com".into()),
            name: Some(String::new()),
            projects_roots: None,
            confirmation: None,
            force: true,
        };
        assert_eq!(
            changes.args(),
            [
                "agent",
                "configure",
                "--json",
                "--primary-url",
                "https://m.example.com",
                "--name",
                "",
                "--force"
            ]
        );
        // The window's JSON: camelCase. It can't say `force` (or anything
        // else this struct doesn't name).
        let parsed: ConnectionChanges =
            serde_json::from_str(r#"{"projectsRoots":"~/a,~/b","confirmation":3}"#).unwrap();
        assert_eq!(parsed.projects_roots.as_deref(), Some("~/a,~/b"));
        assert_eq!(parsed.confirmation, Some(3));
        assert!(!parsed.force);
        for smuggled in [
            r#"{"force":true}"#,
            r#"{"primaryUrl":"https://m","extra":1}"#,
        ] {
            assert!(
                serde_json::from_str::<ConnectionChanges>(smuggled).is_err(),
                "{smuggled}"
            );
        }
    }

    #[test]
    fn connection_values_are_validated_like_mullion_does() {
        let url = |url: &str| ConnectionChanges {
            primary_url: Some(url.into()),
            ..Default::default()
        };
        for good in [
            "https://mullion.example.com",
            "http://10.0.0.5:3000",
            "https://example.com/mullion/",
        ] {
            assert_eq!(url(good).validate(), Ok(()), "{good}");
        }
        for bad in [
            "",
            "mullion.example.com",
            "ftp://example.com",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "https://user:pass@example.com",
            "https://user@example.com",
            "https://example.com/?x=1",
            "https://example.com/?",
            "https://example.com/#frag",
            " https://example.com",
            "https://example.com\n",
        ] {
            assert!(url(bad).validate().is_err(), "{bad:?}");
        }

        let name = |name: &str| ConnectionChanges {
            name: Some(name.into()),
            ..Default::default()
        };
        for good in ["", "Studio Mac", "Björn's Mac", &"x".repeat(NAME_MAX)] {
            assert_eq!(name(good).validate(), Ok(()), "{good}");
        }
        for bad in [
            &"x".repeat(NAME_MAX + 1),
            "Mac # 2",
            " Mac",
            "Mac ",
            "\"Mac\"",
            "'Mac",
            "Mac`",
            "Mac\nOther",
            "Mac\tOther",
        ] {
            assert!(name(bad).validate().is_err(), "{bad:?}");
        }

        let roots = |roots: &str| ConnectionChanges {
            projects_roots: Some(roots.into()),
            ..Default::default()
        };
        for good in ["", "~/projects", "~", "/srv/code, ~/a", " ~/a , ~/b ,"] {
            assert_eq!(roots(good).validate(), Ok(()), "{good}");
        }
        for bad in ["projects", "~other/x", "./x", "/a,relative", "/a#b"] {
            assert!(roots(bad).validate().is_err(), "{bad:?}");
        }

        // A confirmation or force is only for a server URL change.
        let mut forced = name("Desk");
        forced.force = true;
        assert!(forced.validate().is_err());
        let confirmed = ConnectionChanges {
            confirmation: Some(1),
            ..name("Desk")
        };
        assert!(confirmed.validate().is_err());
        assert!(ConnectionChanges {
            confirmation: Some(1),
            ..url("https://m.example.com")
        }
        .validate()
        .is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn the_cli_runs_wrapper_refresh_and_configure() {
        let dir = temp_dir("cli-wrapper");
        let script = dir.join("host.sh");
        let argv = dir.join("argv");
        // Records its argv (one per line) and answers like Mullion.
        std::fs::write(
            &script,
            format!(
                "printf '%s\\n' \"$@\" > '{}'\ncase \"$1\" in\n wrapper) echo '{{\"schemaVersion\":1,\"status\":\"ok\",\"exitCode\":0,\"path\":\"/x/Mullion Server.app\",\"rebuilt\":false,\"restarted\":true}}' ;;\n agent) echo '{{\"schemaVersion\":1,\"status\":\"ok\",\"exitCode\":0,\"changed\":[],\"restarted\":false,\"effective\":{{\"primaryUrl\":null,\"name\":null,\"projectsRoots\":[],\"projectsRootsSource\":\"env\"}}}}' ;;\nesac\n",
                argv.display()
            ),
        )
        .unwrap();
        let cli = HostCli::new(vec!["sh".into(), script.display().to_string()]);
        let refreshed = cli.wrapper_refresh().unwrap();
        assert!(!refreshed.rebuilt && refreshed.restarted);
        assert_eq!(
            std::fs::read_to_string(&argv).unwrap(),
            "wrapper\nrefresh\n--json\n"
        );
        let configured = cli
            .agent_configure(&ConnectionChanges {
                name: Some("Studio Mac".into()),
                ..Default::default()
            })
            .unwrap();
        assert!(matches!(
            configured,
            Configured::Ok {
                restarted: false,
                ..
            }
        ));
        assert_eq!(
            std::fs::read_to_string(&argv).unwrap(),
            "agent\nconfigure\n--json\n--name\nStudio Mac\n"
        );
        // An invalid value never reaches the program.
        std::fs::remove_file(&argv).unwrap();
        assert!(cli
            .agent_configure(&ConnectionChanges {
                name: Some("# nope".into()),
                ..Default::default()
            })
            .is_err());
        assert!(!argv.exists());

        // A server change: Mullion refuses it without --force (exit 15),
        // and the tray passes --force only for the confirmation it issued.
        std::fs::write(
            &script,
            format!(
                "printf '%s\\n' \"$@\" > '{}'\ncase \" $* \" in\n *' --force '*) echo '{{\"schemaVersion\":1,\"status\":\"ok\",\"exitCode\":0,\"changed\":[\"MULLION_PRIMARY_URL\"],\"restarted\":true,\"effective\":null}}' ;;\n *) echo '{{\"schemaVersion\":1,\"status\":\"fail\",\"exitCode\":15,\"error\":\"paired\"}}'; exit 15 ;;\nesac\n",
                argv.display()
            ),
        )
        .unwrap();
        let confirmations = crate::connection_settings::ServerChangeConfirmations::default();
        let change = |confirmation| ConnectionChanges {
            primary_url: Some("https://other.example.com".into()),
            confirmation,
            ..Default::default()
        };
        let Ok(Configured::NeedsConfirmation { confirmation, .. }) =
            confirmations.save(change(None), |changes| cli.agent_configure(changes))
        else {
            panic!("not asked to confirm");
        };
        assert_eq!(
            std::fs::read_to_string(&argv).unwrap(),
            "agent\nconfigure\n--json\n--primary-url\nhttps://other.example.com\n"
        );
        assert!(matches!(
            confirmations.save(change(Some(confirmation)), |changes| cli
                .agent_configure(changes)),
            Ok(Configured::Ok {
                restarted: true,
                ..
            })
        ));
        assert!(std::fs::read_to_string(&argv)
            .unwrap()
            .contains("--primary-url\nhttps://other.example.com\n--force\n"));

        // A Mullion before these commands: usage on stderr, exit 2.
        std::fs::write(
            &script,
            "echo 'mullion-host: unknown command' >&2; exit 2\n",
        )
        .unwrap();
        assert_eq!(cli.wrapper_refresh(), Err(UPDATE_MULLION.into()));
        assert_eq!(
            cli.agent_configure(&ConnectionChanges::default()),
            Ok(Configured::UpdateMullion)
        );
        let _ = std::fs::remove_dir_all(dir);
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

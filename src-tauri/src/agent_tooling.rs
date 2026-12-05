//! The seam through which the Helper asks the local Mullion install to add
//! this computer to a Mullion server.
//!
//! The Helper never redeems a pairing code itself and never stores a machine
//! credential: the Mullion daemon owns its identity file and rotates the
//! credential on every renewal, so a copy here would race it. Redeeming goes
//! only through Mullion's own tooling:
//!
//! - [`HostCliTooling`] runs `mullion-host pair <origin>` when Mullion is
//!   installed (found through `install.json`, see [`crate::mullion_install`]);
//! - [`InstallerTooling`] downloads Mullion's installer at run time (never
//!   bundled) and runs it in JSON mode when nothing is installed;
//! - [`LocalTooling`] picks between them, or blocks ("Update Mullion to pair
//!   from the Helper").
//!
//! In every case the code reaches the child **only on its stdin**, and every
//! child-controlled string is scrubbed of it before it is shown or logged.

use crate::child_run::{self, RunError};
use crate::mullion_install::{
    HostCli, Install, Locator, Observation, SharedObservation, StatusReport,
};
use crate::pairing_link::PairingCode;
use serde::Serialize;
use serde_json::Value;
use std::{
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    time::{Duration, Instant},
};

/// One progress event, mirroring the Mullion installer's `-Json` events.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ToolingStep {
    pub step: String,
    pub status: StepStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    Start,
    Ok,
    Skip,
    Log,
    Fail,
}

impl StepStatus {
    fn parse(status: &str) -> Self {
        match status {
            "start" => Self::Start,
            "ok" => Self::Ok,
            "skip" => Self::Skip,
            "fail" => Self::Fail,
            _ => Self::Log,
        }
    }
}

/// Whether this computer is already added to a Mullion server.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ExistingPairing {
    /// The Helper can't tell (yet).
    Unknown,
    None,
    Paired {
        #[serde(skip_serializing_if = "Option::is_none")]
        primary_origin: Option<String>,
    },
}

/// What the confirm screen should say before anything runs. Cheap: read
/// from the last status probe, never by running a program.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Preflight {
    /// Set when the local tooling can't add this computer.
    pub blocked: Option<String>,
    /// Set when confirming downloads and installs Mullion here first.
    pub installs_into: Option<String>,
    pub existing: ExistingPairing,
}

/// A successful pairing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Paired {
    /// It worked, but something after it didn't (the code is spent, so this
    /// must not be offered as a retry).
    pub warning: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToolingError {
    /// Mullion isn't installed here, or this version can't pair from the
    /// Helper. `reason` is shown to the user, so it must never echo the code.
    NotAvailable { reason: String },
    /// This computer is already added to a server and the user hasn't
    /// confirmed replacing it.
    AlreadyPaired,
    /// The tooling ran and failed. `message` must never echo the code.
    Failed {
        exit_code: Option<i32>,
        message: String,
    },
}

/// The longest [`AgentTooling::pair`] may run, download included, before its
/// child is killed and it returns [`ToolingError::Failed`].
pub const PAIR_DEADLINE: Duration = Duration::from_secs(5 * 60);

pub trait AgentTooling: Send + Sync {
    fn preflight(&self) -> Preflight;

    /// Adds this computer to the Mullion server at `origin` using `code`.
    /// `replace_existing` is set only after the user explicitly confirmed
    /// replacing an existing pairing.
    ///
    /// Implementations may hand the code to a child process **only on its
    /// stdin** — never in argv (visible to every local user via the process
    /// list), an environment variable, a temp file or a log line.
    ///
    /// Must return within [`PAIR_DEADLINE`], killing any child it started:
    /// while this runs, the request sits in `Redeeming`, where cancel, a new
    /// link and expiry all wait for it.
    fn pair(
        &self,
        origin: &str,
        code: &PairingCode,
        replace_existing: bool,
        progress: &mut dyn FnMut(ToolingStep),
    ) -> Result<Paired, ToolingError>;
}

pub const TOO_OLD: &str =
    "This version of Mullion can't add this computer from the Helper. Update Mullion to pair from the Helper.";
pub const PRIMARY: &str =
    "This computer runs a Mullion server, so it can't be added to another one as a host.";
pub const NOT_FOUND: &str = "Mullion is running on this computer, but the Helper can't find its install. Name its folder as \"mullionHome\" in the Helper's mullion.json (see the README), then try again.";
/// The note from the code-signing issue (#6): Mullion's programs are unsigned.
pub const UNSIGNED_NOTE: &str = "Mullion's programs aren't code-signed yet, so macOS Gatekeeper or Windows SmartScreen may block them the first time. Allow them, then try again.";

/// Removes every occurrence of the code from a child-controlled string, and
/// caps its length.
pub fn scrub(text: &str, code: &PairingCode) -> String {
    let mut text = text.replace(code.expose(), "[redacted]");
    // Also in either case, in case a child normalised it.
    text = text.replace(&code.expose().to_ascii_uppercase(), "[redacted]");
    if text.chars().count() > 500 {
        text = text.chars().take(500).collect::<String>() + "…";
    }
    text
}

/// One JSON progress line (installer or `mullion-host pair --json`).
struct Line {
    step: ToolingStep,
    host_id: bool,
}

fn parse_line(line: &str, code: &PairingCode) -> Option<Line> {
    let value: Value = serde_json::from_str(line.trim()).ok()?;
    let step = value.get("step")?.as_str()?;
    let status = value.get("status").and_then(Value::as_str).unwrap_or("log");
    let detail = value
        .get("detail")
        .and_then(Value::as_str)
        .filter(|detail| !detail.trim().is_empty())
        .map(|detail| scrub(detail, code));
    Some(Line {
        step: ToolingStep {
            step: scrub(step, code),
            status: StepStatus::parse(status),
            detail,
        },
        host_id: value
            .get("hostId")
            .and_then(Value::as_str)
            .is_some_and(|id| !id.is_empty()),
    })
}

/// Runs a pairing child: code on stdin, JSON lines streamed as progress.
struct PairRun {
    code: Option<i32>,
    last_failure: Option<String>,
    host_id: bool,
    /// The code was redeemed (a `pair`/`ok` step or a `hostId`): a retry
    /// can't use it again, whatever happens next.
    spent: bool,
    /// `install.sh` ignored the code because this computer is already
    /// paired (its "==> Already paired (…)" line).
    ignored_as_paired: bool,
    /// Set when the child couldn't run or was killed at the deadline.
    error: Option<RunError>,
}

/// `install.sh`'s line when an identity exists and the code goes unused.
fn says_already_paired(detail: &str) -> bool {
    detail.contains("Already paired (") && detail.contains("pairing code is ignored")
}

const SPENT_BUT_UNFINISHED: &str = "This computer was added, but Mullion's setup didn't finish in time. Check that Mullion is running (restart it if not) — don't use the code again.";

/// The outcome when the child didn't finish normally, if it didn't.
fn interrupted(run: &PairRun, what: &str) -> Option<Result<Paired, ToolingError>> {
    match run.error.as_ref()? {
        RunError::TimedOut if run.spent => Some(Ok(Paired {
            warning: Some(SPENT_BUT_UNFINISHED.into()),
        })),
        RunError::TimedOut => Some(Err(timed_out(what))),
        RunError::Spawn(error) => Some(Err(ToolingError::Failed {
            exit_code: None,
            message: format!("Couldn't run {what}: {error}"),
        })),
    }
}

fn run_pairing_child(
    command: Command,
    code: &PairingCode,
    deadline: Instant,
    progress: &mut dyn FnMut(ToolingStep),
) -> PairRun {
    let mut run = PairRun {
        code: None,
        last_failure: None,
        host_id: false,
        spent: false,
        ignored_as_paired: false,
        error: None,
    };
    let stdin = format!("{}\n", code.expose());
    let finished = child_run::run(
        command,
        Some(stdin.as_bytes()),
        deadline.saturating_duration_since(Instant::now()),
        &mut |line| {
            let Some(line) = parse_line(line, code) else {
                return;
            };
            if line.step.status == StepStatus::Fail {
                if let Some(detail) = &line.step.detail {
                    run.last_failure = Some(detail.clone());
                }
            }
            run.host_id |= line.host_id;
            run.spent |=
                line.host_id || (line.step.step == "pair" && line.step.status == StepStatus::Ok);
            run.ignored_as_paired |= line.step.detail.as_deref().is_some_and(says_already_paired);
            progress(line.step);
        },
    );
    let finished = match finished {
        Ok(finished) => finished,
        Err(error) => {
            run.error = Some(error);
            return run;
        }
    };
    run.code = finished.code;
    if run.last_failure.is_none() {
        run.last_failure = finished
            .stderr_tail
            .iter()
            .rev()
            .find(|line| !line.trim().is_empty())
            .map(|line| scrub(line.trim(), code));
    }
    run
}

fn with_detail(summary: &str, detail: Option<&str>) -> String {
    match detail {
        Some(detail) => format!("{summary} ({detail})"),
        None => summary.to_owned(),
    }
}

fn timed_out(what: &str) -> ToolingError {
    ToolingError::Failed {
        exit_code: None,
        message: format!(
            "{what} didn't finish within {} minutes and was stopped. Try again.",
            PAIR_DEADLINE.as_secs() / 60
        ),
    }
}

/// `mullion-host pair <origin> --json`, the code on stdin.
pub struct HostCliTooling {
    cli: HostCli,
}

impl HostCliTooling {
    pub fn new(cli: HostCli) -> Self {
        Self { cli }
    }

    /// [`AgentTooling::pair`] with a shorter deadline (tests).
    #[cfg(test)]
    pub fn pair_within(
        &self,
        origin: &str,
        code: &PairingCode,
        replace_existing: bool,
        deadline: Duration,
        progress: &mut dyn FnMut(ToolingStep),
    ) -> Result<Paired, ToolingError> {
        self.pair_until(
            origin,
            code,
            replace_existing,
            Instant::now() + deadline,
            progress,
        )
    }

    /// The argv for a pair run: the code is never in it.
    fn pair_args(origin: &str, replace_existing: bool) -> Vec<&str> {
        let mut args = vec!["pair", origin, "--json"];
        if replace_existing {
            args.push("--force");
        }
        args
    }

    fn pair_until(
        &self,
        origin: &str,
        code: &PairingCode,
        replace_existing: bool,
        deadline: Instant,
        progress: &mut dyn FnMut(ToolingStep),
    ) -> Result<Paired, ToolingError> {
        let command = self.cli.command(&Self::pair_args(origin, replace_existing));
        let run = run_pairing_child(command, code, deadline, progress);
        interrupted(&run, "Mullion's mullion-host").unwrap_or_else(|| pair_outcome(run, origin))
    }
}

/// `mullion-host pair`'s exit codes (deploy/README.md) as an outcome.
fn pair_outcome(run: PairRun, origin: &str) -> Result<Paired, ToolingError> {
    let detail = run.last_failure.as_deref();
    let failed = |message: String| ToolingError::Failed {
        exit_code: run.code,
        message,
    };
    match run.code {
        Some(0) => Ok(Paired::default()),
        Some(4) => Err(ToolingError::AlreadyPaired),
        Some(3) => Err(ToolingError::NotAvailable {
            reason: "Mullion isn't installed here anymore.".into(),
        }),
        Some(10) => Err(ToolingError::NotAvailable {
            reason: PRIMARY.into(),
        }),
        Some(2) => Err(failed(with_detail(
            "Mullion refused the server address.",
            detail,
        ))),
        Some(5) => Err(failed("The Mullion server didn't accept this code: it is invalid, expired or already used. Generate a new code in Mullion and open the link again.".into())),
        Some(6) => Err(failed("The Mullion server is limiting pairing attempts. Wait a minute, then try again.".into())),
        Some(7) => Err(failed(with_detail(
            &format!("Couldn't reach the Mullion server at {origin}. Check the address and the connection, then try again."),
            detail,
        ))),
        Some(8) => Err(failed("A sign-in page answered instead of the Mullion server. Use the server's direct address, not one behind a login gateway.".into())),
        // Paired; the code is spent. Never offer it as a retry.
        Some(9) => Ok(Paired {
            warning: Some("Mullion couldn't restart afterwards. Restart Mullion (or sign out and back in) — don't use the code again.".into()),
        }),
        _ if run.host_id => Ok(Paired {
            warning: Some(with_detail(
                "Finishing Mullion's setup failed afterwards. Check Mullion's log — don't use the code again.",
                detail,
            )),
        }),
        _ => Err(failed(with_detail(
            "Adding this computer to Mullion failed.",
            detail,
        ))),
    }
}

impl AgentTooling for HostCliTooling {
    fn preflight(&self) -> Preflight {
        Preflight {
            blocked: None,
            installs_into: None,
            existing: ExistingPairing::Unknown,
        }
    }

    fn pair(
        &self,
        origin: &str,
        code: &PairingCode,
        replace_existing: bool,
        progress: &mut dyn FnMut(ToolingStep),
    ) -> Result<Paired, ToolingError> {
        self.pair_until(
            origin,
            code,
            replace_existing,
            Instant::now() + PAIR_DEADLINE,
            progress,
        )
    }
}

/// Which installer this platform runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstallerKind {
    /// `mullion-install.sh --json` (macOS, Linux).
    Sh,
    /// `mullion-install.ps1 -Json` (Windows).
    PowerShell,
}

impl InstallerKind {
    pub fn current() -> Self {
        if cfg!(windows) {
            Self::PowerShell
        } else {
            Self::Sh
        }
    }

    pub fn script_name(self) -> &'static str {
        match self {
            Self::Sh => "mullion-install.sh",
            Self::PowerShell => "mullion-install.ps1",
        }
    }
}

pub const INSTALLER_BASE_URL: &str =
    "https://github.com/s3ntin3l8/mullion-session-manager/releases/latest/download/";

/// The program, arguments and environment that run the installer. Pure, so
/// both platforms' variants are tested everywhere. The code is never here.
#[derive(Debug, PartialEq, Eq)]
pub struct InstallerInvocation {
    pub program: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}

pub fn installer_invocation(
    kind: InstallerKind,
    script: &Path,
    install_root: &Path,
    origin: &str,
) -> InstallerInvocation {
    let script = script.display().to_string();
    let root = install_root.display().to_string();
    match kind {
        InstallerKind::Sh => InstallerInvocation {
            program: "sh".into(),
            args: vec![
                script,
                "--json".into(),
                "--pairing-code-stdin".into(),
                "--role".into(),
                "agent".into(),
                root,
            ],
            env: vec![("MULLION_AGENT_PRIMARY_URL".into(), origin.into())],
        },
        InstallerKind::PowerShell => InstallerInvocation {
            program: "powershell.exe".into(),
            args: vec![
                "-NoProfile".into(),
                "-NonInteractive".into(),
                "-ExecutionPolicy".into(),
                "Bypass".into(),
                "-File".into(),
                script,
                "-Json".into(),
                "-InstallRoot".into(),
                root,
                "-PrimaryUrl".into(),
                origin.into(),
                "-PairingCodeFromStdin".into(),
            ],
            env: Vec::new(),
        },
    }
}

impl InstallerInvocation {
    fn command(&self) -> Command {
        let mut command = crate::headless_process::command(&self.program);
        command.args(&self.args);
        // Only stdin may carry the code: never let an inherited variable do.
        for name in [
            "MULLION_AGENT_PAIRING_CODE",
            "MULLION_AGENT_PAIRING_CODE_STDIN",
            "MULLION_AGENT_PAIRING_FORCE",
        ] {
            command.env_remove(name);
        }
        for (name, value) in &self.env {
            command.env(name, value);
        }
        #[cfg(target_os = "macos")]
        {
            // A GUI app's PATH is /usr/bin:/bin:/usr/sbin:/sbin; the
            // installer needs Node, which Homebrew puts elsewhere.
            let path = std::env::var("PATH").unwrap_or_default();
            command.env("PATH", format!("{path}:/opt/homebrew/bin:/usr/local/bin"));
        }
        command
    }
}

/// Downloads a URL to a file.
pub trait Fetch: Send + Sync {
    fn fetch(&self, url: &str, dest: &Path, timeout: Duration) -> Result<(), String>;
}

/// `curl`, which macOS ships, Windows 10+ ships as `curl.exe`, and the
/// installer itself requires — no HTTP client crate for one download.
pub struct CurlFetch;

impl Fetch for CurlFetch {
    fn fetch(&self, url: &str, dest: &Path, timeout: Duration) -> Result<(), String> {
        let program = if cfg!(windows) { "curl.exe" } else { "curl" };
        let mut command = crate::headless_process::command(program);
        command
            .args([
                "-fsSL",
                "--proto",
                "=https",
                "--proto-redir",
                "=https",
                "--tlsv1.2",
                "--max-time",
            ])
            .arg(timeout.as_secs().max(1).to_string())
            .arg("-o")
            .arg(dest)
            .arg(url);
        match child_run::run(command, None, timeout + Duration::from_secs(5), &mut |_| {}) {
            Ok(finished) if finished.code == Some(0) => Ok(()),
            Ok(finished) => Err(format!("curl exited with {:?}", finished.code)),
            Err(RunError::TimedOut) => Err("the download timed out".into()),
            Err(RunError::Spawn(error)) => Err(format!("couldn't run {program}: {error}")),
        }
    }
}

/// A fresh directory only this user can read, removed on drop.
struct PrivateTempDir(PathBuf);

impl PrivateTempDir {
    fn create() -> std::io::Result<Self> {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default();
        let dir = std::env::temp_dir().join(format!(
            "mullion-helper-installer-{}-{nanos}",
            std::process::id()
        ));
        // create_dir, not create_dir_all: fails if something is already there.
        std::fs::create_dir(&dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
        }
        Ok(Self(dir))
    }
}

impl Drop for PrivateTempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Downloads Mullion's installer and runs it in JSON mode, pairing in the
/// same run.
pub struct InstallerTooling {
    kind: InstallerKind,
    base_url: String,
    install_root: PathBuf,
    fetch: Box<dyn Fetch>,
}

impl InstallerTooling {
    pub fn new(install_root: PathBuf) -> Self {
        Self {
            kind: InstallerKind::current(),
            base_url: INSTALLER_BASE_URL.into(),
            install_root,
            fetch: Box::new(CurlFetch),
        }
    }

    fn pair_until(
        &self,
        origin: &str,
        code: &PairingCode,
        deadline: Instant,
        progress: &mut dyn FnMut(ToolingStep),
    ) -> Result<Paired, ToolingError> {
        let script_name = self.kind.script_name();
        let failed = |message: String| ToolingError::Failed {
            exit_code: None,
            message,
        };
        let dir = PrivateTempDir::create().map_err(|error| {
            failed(format!(
                "Couldn't create a folder for Mullion's installer: {error}"
            ))
        })?;
        let script = dir.0.join(script_name);
        progress(ToolingStep {
            step: "download".into(),
            status: StepStatus::Start,
            detail: Some(format!("downloading {script_name}")),
        });
        let url = format!("{}{script_name}", self.base_url);
        let left = deadline.saturating_duration_since(Instant::now());
        if let Err(error) = self.fetch.fetch(&url, &script, left) {
            if Instant::now() >= deadline {
                return Err(timed_out("Downloading Mullion's installer"));
            }
            return Err(failed(format!(
                "Couldn't download Mullion's installer. Check the internet connection and try again. ({error})"
            )));
        }
        progress(ToolingStep {
            step: "download".into(),
            status: StepStatus::Ok,
            detail: None,
        });
        let invocation = installer_invocation(self.kind, &script, &self.install_root, origin);
        let run = run_pairing_child(invocation.command(), code, deadline, progress);
        let what = format!("Mullion's installer ({})", invocation.program);
        interrupted(&run, &what).unwrap_or_else(|| installer_outcome(run))
    }
}

/// The installers' exit codes (deploy/README.md) as an outcome.
fn installer_outcome(run: PairRun) -> Result<Paired, ToolingError> {
    let detail = run.last_failure.as_deref();
    let message = match run.code {
        // An identity was already there: the code went unused. The second
        // confirmation then goes through `mullion-host pair --force`.
        Some(0) if run.ignored_as_paired => return Err(ToolingError::AlreadyPaired),
        Some(0) => return Ok(Paired::default()),
        Some(2) => with_detail(
            "Mullion can't be installed on this computer as it is.",
            detail,
        ),
        Some(3) => with_detail(
            "Couldn't download Mullion. Check the internet connection and try again.",
            detail,
        ),
        Some(4) => format!(
            "{} {UNSIGNED_NOTE}",
            with_detail("Mullion's installer failed.", detail)
        ),
        Some(5) => with_detail("Mullion refused to change while sessions are running.", detail),
        Some(6) => with_detail(
            "Mullion was installed, but the server didn't accept the code. Generate a new code in Mullion and open the link again.",
            detail,
        ),
        _ => format!(
            "{} {UNSIGNED_NOTE}",
            with_detail("Mullion's installer stopped unexpectedly.", detail)
        ),
    };
    Err(ToolingError::Failed {
        exit_code: run.code,
        message,
    })
}

impl AgentTooling for InstallerTooling {
    fn preflight(&self) -> Preflight {
        Preflight {
            blocked: None,
            installs_into: Some(self.install_root.display().to_string()),
            existing: ExistingPairing::None,
        }
    }

    fn pair(
        &self,
        origin: &str,
        code: &PairingCode,
        _replace_existing: bool,
        progress: &mut dyn FnMut(ToolingStep),
    ) -> Result<Paired, ToolingError> {
        self.pair_until(origin, code, Instant::now() + PAIR_DEADLINE, progress)
    }
}

/// Which tooling a pairing goes through.
#[derive(Debug, PartialEq, Eq)]
pub enum Selection {
    HostCli(HostCli),
    Installer,
    Blocked(String),
}

/// `install.json` present and `mullion-host` understood → `mullion-host`;
/// nothing installed → the installer; installed but too old (no
/// `install.json` beside its `current`, no `hostCli`, or an unknown
/// `schemaVersion`) → blocked. `report` is `None` before the CLI has been
/// asked.
pub fn select(
    install: Option<&Install>,
    legacy_install: bool,
    report: Option<&Result<StatusReport, String>>,
    mullion_running: bool,
) -> Selection {
    let Some(install) = install else {
        return if legacy_install {
            Selection::Blocked(TOO_OLD.into())
        } else if mullion_running {
            Selection::Blocked(NOT_FOUND.into())
        } else {
            Selection::Installer
        };
    };
    if install.is_primary() {
        return Selection::Blocked(PRIMARY.into());
    }
    let Some(cli) = install.host_cli() else {
        return Selection::Blocked(TOO_OLD.into());
    };
    match report {
        Some(Ok(StatusReport::Known(status))) if status.is_primary() => {
            Selection::Blocked(PRIMARY.into())
        }
        Some(Ok(StatusReport::UnsupportedSchema(_))) => Selection::Blocked(TOO_OLD.into()),
        Some(Err(error)) => Selection::Blocked(format!(
            "The Helper couldn't ask Mullion about this computer ({error}). Update or reinstall Mullion, then try again."
        )),
        Some(Ok(StatusReport::Known(_))) | None => Selection::HostCli(cli),
    }
}

/// What the last status probe says about an existing pairing.
pub fn existing_pairing(observation: &Observation) -> ExistingPairing {
    match (&observation.install, &observation.report) {
        (_, Some(Ok(StatusReport::Known(status)))) if status.installed => {
            if status.paired {
                ExistingPairing::Paired {
                    primary_origin: status
                        .channel
                        .as_ref()
                        .and_then(|channel| channel.primary_origin.clone())
                        .or_else(|| status.dashboard_url.clone()),
                }
            } else {
                ExistingPairing::None
            }
        }
        (None, _) if !observation.mullion_running && !observation.legacy_install => {
            ExistingPairing::None
        }
        _ => ExistingPairing::Unknown,
    }
}

/// The tooling the app wires: re-selects on every pairing, so an install
/// that appears (or is updated) while the Helper runs is picked up.
pub struct LocalTooling {
    locator: Locator,
    observation: SharedObservation,
    installer: InstallerTooling,
    deadline: Duration,
}

impl LocalTooling {
    pub fn new(locator: Locator, observation: SharedObservation, install_root: PathBuf) -> Self {
        Self {
            locator,
            observation,
            installer: InstallerTooling::new(install_root),
            deadline: PAIR_DEADLINE,
        }
    }
}

impl AgentTooling for LocalTooling {
    fn preflight(&self) -> Preflight {
        let observation = self.observation.get();
        let install = self.locator.find();
        let legacy = install.is_none() && self.locator.legacy_root().is_some();
        // The probe may not have seen this install yet (a link at startup).
        let current = install == observation.install;
        let existing = if current {
            existing_pairing(&observation)
        } else {
            ExistingPairing::Unknown
        };
        let report = current.then_some(observation.report.as_ref()).flatten();
        match select(
            install.as_ref(),
            legacy,
            report,
            observation.mullion_running,
        ) {
            Selection::HostCli(_) => Preflight {
                blocked: None,
                installs_into: None,
                existing,
            },
            Selection::Installer => self.installer.preflight(),
            Selection::Blocked(reason) => Preflight {
                blocked: Some(reason),
                installs_into: None,
                existing,
            },
        }
    }

    fn pair(
        &self,
        origin: &str,
        code: &PairingCode,
        replace_existing: bool,
        progress: &mut dyn FnMut(ToolingStep),
    ) -> Result<Paired, ToolingError> {
        let deadline = Instant::now() + self.deadline;
        let install = self.locator.find();
        // Ask the CLI fresh: the cached probe may be up to a minute old.
        let report = install
            .as_ref()
            .and_then(Install::host_cli)
            .map(|cli| cli.status());
        let mullion_running = self.observation.get().mullion_running;
        let legacy = install.is_none() && self.locator.legacy_root().is_some();
        match select(install.as_ref(), legacy, report.as_ref(), mullion_running) {
            Selection::Blocked(reason) => Err(ToolingError::NotAvailable { reason }),
            Selection::Installer => self.installer.pair_until(origin, code, deadline, progress),
            Selection::HostCli(cli) => HostCliTooling::new(cli).pair_until(
                origin,
                code,
                replace_existing,
                deadline,
                progress,
            ),
        }
    }
}

/// The tooling before setup has found the app's data directory: a link can
/// arrive (and be shown) before then, but nothing can be redeemed.
#[derive(Default)]
pub struct DeferredTooling(std::sync::OnceLock<Arc<dyn AgentTooling>>);

impl DeferredTooling {
    pub fn set(&self, tooling: Arc<dyn AgentTooling>) {
        let _ = self.0.set(tooling);
    }
}

impl AgentTooling for DeferredTooling {
    fn preflight(&self) -> Preflight {
        match self.0.get() {
            Some(tooling) => tooling.preflight(),
            None => Preflight {
                blocked: None,
                installs_into: None,
                existing: ExistingPairing::Unknown,
            },
        }
    }

    fn pair(
        &self,
        origin: &str,
        code: &PairingCode,
        replace_existing: bool,
        progress: &mut dyn FnMut(ToolingStep),
    ) -> Result<Paired, ToolingError> {
        match self.0.get() {
            Some(tooling) => tooling.pair(origin, code, replace_existing, progress),
            None => Err(ToolingError::NotAvailable {
                reason: "Mullion Helper is still starting. Try again in a moment.".into(),
            }),
        }
    }
}

/// Builds the shared tooling for the app.
pub fn local(data_dir: &Path, observation: SharedObservation) -> Arc<LocalTooling> {
    let install_root =
        crate::mullion_install::default_install_root().unwrap_or_else(|| data_dir.join("mullion"));
    Arc::new(LocalTooling::new(
        Locator::for_data_dir(data_dir),
        observation,
        install_root,
    ))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::mullion_install::{tests::temp_dir, HostStatus, InstallJson};
    use crate::pairing_link::{parse_pairing_link, tests::link_for, tests::CODE};

    pub fn code() -> PairingCode {
        parse_pairing_link(&link_for("https://x.test"))
            .unwrap()
            .code
    }

    fn install(host_cli: Option<Vec<String>>, role: &str) -> Install {
        Install {
            dir: PathBuf::from("/h"),
            info: InstallJson {
                role: Some(role.into()),
                host_cli,
                ..Default::default()
            },
        }
    }

    fn cli_argv() -> Vec<String> {
        vec!["node".into(), "/h/current/dist/cli/host.mjs".into()]
    }

    fn known(status: HostStatus) -> Result<StatusReport, String> {
        Ok(StatusReport::Known(Box::new(status)))
    }

    #[test]
    fn selection_follows_the_install() {
        assert_eq!(select(None, false, None, false), Selection::Installer);
        // A release from before install.json: `current` but no install.json.
        assert_eq!(
            select(None, true, None, false),
            Selection::Blocked(TOO_OLD.into())
        );
        assert_eq!(
            select(None, false, None, true),
            Selection::Blocked(NOT_FOUND.into())
        );
        let old = install(None, "agent");
        assert_eq!(
            select(Some(&old), false, None, true),
            Selection::Blocked(TOO_OLD.into())
        );
        let current = install(Some(cli_argv()), "agent");
        assert_eq!(
            select(Some(&current), false, None, false),
            Selection::HostCli(HostCli::new(cli_argv()))
        );
        let agent = HostStatus {
            schema_version: 1,
            installed: true,
            role: Some("agent".into()),
            ..Default::default()
        };
        assert_eq!(
            select(Some(&current), false, Some(&known(agent)), false),
            Selection::HostCli(HostCli::new(cli_argv()))
        );
        assert_eq!(
            select(
                Some(&current),
                false,
                Some(&Ok(StatusReport::UnsupportedSchema(2))),
                false
            ),
            Selection::Blocked(TOO_OLD.into())
        );
        let primary = HostStatus {
            schema_version: 1,
            installed: true,
            role: Some("primary".into()),
            ..Default::default()
        };
        assert_eq!(
            select(Some(&current), false, Some(&known(primary)), false),
            Selection::Blocked(PRIMARY.into())
        );
        assert_eq!(
            select(
                Some(&install(Some(cli_argv()), "primary")),
                false,
                None,
                false
            ),
            Selection::Blocked(PRIMARY.into())
        );
        assert!(matches!(
            select(Some(&current), false, Some(&Err("boom".into())), false),
            Selection::Blocked(reason) if reason.contains("boom")
        ));
    }

    #[test]
    fn existing_pairing_comes_from_the_status() {
        let paired = Observation {
            install: Some(install(Some(cli_argv()), "agent")),
            report: Some(known(HostStatus {
                schema_version: 1,
                installed: true,
                paired: true,
                dashboard_url: Some("https://m.example.com".into()),
                ..Default::default()
            })),
            mullion_running: true,
            legacy_install: false,
        };
        assert_eq!(
            existing_pairing(&paired),
            ExistingPairing::Paired {
                primary_origin: Some("https://m.example.com".into())
            }
        );
        let unpaired = Observation {
            report: Some(known(HostStatus {
                schema_version: 1,
                installed: true,
                ..Default::default()
            })),
            ..paired.clone()
        };
        assert_eq!(existing_pairing(&unpaired), ExistingPairing::None);
        assert_eq!(
            existing_pairing(&Observation::default()),
            ExistingPairing::None
        );
        assert_eq!(
            existing_pairing(&Observation {
                report: None,
                ..paired
            }),
            ExistingPairing::Unknown
        );
        let value = serde_json::to_value(ExistingPairing::Paired {
            primary_origin: Some("https://a.test".into()),
        })
        .unwrap();
        assert_eq!(value["state"], "paired");
        assert_eq!(value["primary_origin"], "https://a.test");
    }

    #[test]
    fn scrub_removes_the_code_and_caps_length() {
        let code = code();
        let text = format!("bad code {CODE} / {}", CODE.to_ascii_uppercase());
        let scrubbed = scrub(&text, &code);
        assert!(!scrubbed.to_ascii_lowercase().contains(CODE));
        assert_eq!(scrub(&"x".repeat(900), &code).chars().count(), 501);
    }

    #[test]
    fn installer_invocations_keep_the_code_out_of_argv_and_env() {
        let sh = installer_invocation(
            InstallerKind::Sh,
            Path::new("/tmp/d/mullion-install.sh"),
            Path::new("/Users/me/opt/mullion"),
            "https://m.example.com",
        );
        assert_eq!(sh.program, "sh");
        assert_eq!(
            sh.args,
            [
                "/tmp/d/mullion-install.sh",
                "--json",
                "--pairing-code-stdin",
                "--role",
                "agent",
                "/Users/me/opt/mullion"
            ]
        );
        assert_eq!(
            sh.env,
            [(
                "MULLION_AGENT_PRIMARY_URL".to_string(),
                "https://m.example.com".to_string()
            )]
        );
        let ps = installer_invocation(
            InstallerKind::PowerShell,
            Path::new(r"C:\Temp\d\mullion-install.ps1"),
            Path::new(r"C:\Users\me\AppData\Local\Mullion"),
            "https://m.example.com",
        );
        assert_eq!(ps.program, "powershell.exe");
        assert_eq!(
            ps.args,
            [
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
                r"C:\Temp\d\mullion-install.ps1",
                "-Json",
                "-InstallRoot",
                r"C:\Users\me\AppData\Local\Mullion",
                "-PrimaryUrl",
                "https://m.example.com",
                "-PairingCodeFromStdin"
            ]
        );
        assert!(ps.env.is_empty());
        for invocation in [sh, ps] {
            assert!(!format!("{invocation:?}").contains(CODE));
        }
        assert_eq!(
            HostCliTooling::pair_args("https://m.example.com", false),
            ["pair", "https://m.example.com", "--json"]
        );
        assert_eq!(
            HostCliTooling::pair_args("https://m.example.com", true),
            ["pair", "https://m.example.com", "--json", "--force"]
        );
    }

    fn run_with(code: Option<i32>, host_id: bool, last_failure: Option<&str>) -> PairRun {
        PairRun {
            code,
            last_failure: last_failure.map(str::to_owned),
            host_id,
            spent: host_id,
            ignored_as_paired: false,
            error: None,
        }
    }

    #[test]
    fn a_timeout_after_the_code_was_spent_is_not_a_retry() {
        let mut run = run_with(None, false, None);
        run.error = Some(RunError::TimedOut);
        assert!(matches!(
            interrupted(&run, "x"),
            Some(Err(ToolingError::Failed { .. }))
        ));
        run.spent = true;
        assert_eq!(
            interrupted(&run, "x"),
            Some(Ok(Paired {
                warning: Some(SPENT_BUT_UNFINISHED.into())
            }))
        );
        run.error = Some(RunError::Spawn("no such file".into()));
        assert!(matches!(
            interrupted(&run, "x"),
            Some(Err(ToolingError::Failed { message, .. })) if message.contains("no such file")
        ));
        run.error = None;
        assert_eq!(interrupted(&run, "x"), None);
    }

    #[test]
    fn an_installer_that_ignored_the_code_reports_already_paired() {
        assert!(says_already_paired("==> Already paired (/h/data/sessions/agent-identity.json exists), so the supplied pairing code is ignored — set MULLION_AGENT_PAIRING_FORCE=1 to re-pair on purpose."));
        assert!(!says_already_paired("==> Installing"));
        let mut run = run_with(Some(0), false, None);
        run.ignored_as_paired = true;
        assert_eq!(installer_outcome(run), Err(ToolingError::AlreadyPaired));
    }

    #[test]
    fn every_pair_exit_code_has_an_outcome() {
        let origin = "https://m.example.com";
        assert_eq!(
            pair_outcome(run_with(Some(0), true, None), origin),
            Ok(Paired::default())
        );
        assert_eq!(
            pair_outcome(run_with(Some(4), false, None), origin),
            Err(ToolingError::AlreadyPaired)
        );
        assert!(matches!(
            pair_outcome(run_with(Some(3), false, None), origin),
            Err(ToolingError::NotAvailable { .. })
        ));
        assert_eq!(
            pair_outcome(run_with(Some(10), false, None), origin),
            Err(ToolingError::NotAvailable {
                reason: PRIMARY.into()
            })
        );
        for code in [1, 2, 5, 6, 7, 8, 42] {
            let Err(ToolingError::Failed { exit_code, message }) =
                pair_outcome(run_with(Some(code), false, Some("why")), origin)
            else {
                panic!("{code}");
            };
            assert_eq!(exit_code, Some(code));
            assert!(!message.is_empty());
        }
        assert!(matches!(
            pair_outcome(run_with(Some(7), false, Some("ECONNREFUSED")), origin),
            Err(ToolingError::Failed { message, .. }) if message.contains(origin) && message.contains("ECONNREFUSED")
        ));
        // The code is spent: success with a warning, never a retry.
        for (code, host_id) in [(9, true), (1, true)] {
            let paired = pair_outcome(run_with(Some(code), host_id, Some("x")), origin).unwrap();
            assert!(paired.warning.unwrap().contains("don't use the code again"));
        }
    }

    #[test]
    fn every_installer_exit_code_has_a_message() {
        assert_eq!(
            installer_outcome(run_with(Some(0), false, None)),
            Ok(Paired::default())
        );
        let message = |code| match installer_outcome(run_with(code, false, Some("why"))) {
            Err(ToolingError::Failed { message, .. }) => message,
            other => panic!("{other:?}"),
        };
        assert!(message(Some(2)).contains("can't be installed"));
        assert!(message(Some(2)).contains("why"));
        assert!(message(Some(3)).contains("download"));
        assert!(message(Some(4)).contains(UNSIGNED_NOTE));
        assert!(message(Some(5)).contains("sessions"));
        assert!(message(Some(6)).contains("didn't accept the code"));
        assert!(message(Some(1)).contains("unexpectedly"));
        assert!(message(None).contains("unexpectedly"));
    }

    #[cfg(unix)]
    pub mod fixtures {
        use super::*;

        /// A fake `mullion-host`/installer: records its argv, environment and
        /// stdin into `dir`, prints `lines`, and exits `exit`.
        pub fn fake_script(dir: &Path, lines: &[&str], exit: i32) -> PathBuf {
            let script = dir.join("fake.sh");
            let mut body = format!(
                "printf '%s\\n' \"$@\" > '{0}/argv'\nenv > '{0}/env'\ncat > '{0}/stdin'\n",
                dir.display()
            );
            for line in lines {
                body.push_str(&format!("printf '%s\\n' '{line}'\n"));
            }
            body.push_str(&format!("exit {exit}\n"));
            std::fs::write(&script, body).unwrap();
            script
        }

        pub fn read(dir: &Path, name: &str) -> String {
            std::fs::read_to_string(dir.join(name)).unwrap_or_default()
        }

        /// The code reached the child on stdin and nowhere else it recorded.
        pub fn assert_code_only_on_stdin(dir: &Path) {
            assert_eq!(read(dir, "stdin"), format!("{CODE}\n"));
            assert!(!read(dir, "argv").contains(CODE), "argv");
            assert!(!read(dir, "env").contains(CODE), "env");
        }
    }

    #[cfg(unix)]
    mod with_fixtures {
        use super::fixtures::*;
        use super::*;
        use crate::mullion_install::tests::README_STATUS;

        #[test]
        fn host_cli_pairs_with_the_code_on_stdin_only() {
            let dir = temp_dir("hostcli");
            let script = fake_script(
                &dir,
                &[
                    r#"{"schemaVersion":1,"step":"pair","status":"start","detail":"redeeming the pairing code with https://m.example.com"}"#,
                    r#"{"schemaVersion":1,"step":"pair","status":"ok","detail":"paired host h1"}"#,
                    r#"{"schemaVersion":1,"step":"restart","status":"ok","detail":"restarted com.mullion.agent"}"#,
                    r#"{"schemaVersion":1,"step":"done","status":"ok","exitCode":0,"hostId":"h1"}"#,
                ],
                0,
            );
            let tooling = HostCliTooling::new(HostCli::new(vec![
                "sh".into(),
                script.display().to_string(),
            ]));
            let mut steps = Vec::new();
            let result = tooling.pair("https://m.example.com", &code(), false, &mut |step| {
                steps.push(step)
            });
            assert_eq!(result, Ok(Paired::default()));
            assert_code_only_on_stdin(&dir);
            assert_eq!(read(&dir, "argv"), "pair\nhttps://m.example.com\n--json\n");
            let names: Vec<_> = steps.iter().map(|step| step.step.as_str()).collect();
            assert_eq!(names, ["pair", "pair", "restart", "done"]);
            assert_eq!(steps[1].status, StepStatus::Ok);
            let _ = std::fs::remove_dir_all(dir);
        }

        #[test]
        fn host_cli_passes_force_only_when_replacing() {
            let dir = temp_dir("hostcli-force");
            let script = fake_script(
                &dir,
                &[r#"{"schemaVersion":1,"step":"done","status":"fail","exitCode":4}"#],
                4,
            );
            let tooling = HostCliTooling::new(HostCli::new(vec![
                "sh".into(),
                script.display().to_string(),
            ]));
            let mut ignore = |_| {};
            assert_eq!(
                tooling.pair("https://m.example.com", &code(), false, &mut ignore),
                Err(ToolingError::AlreadyPaired)
            );
            assert!(!read(&dir, "argv").contains("--force"));
            let _ = tooling.pair("https://m.example.com", &code(), true, &mut ignore);
            assert!(read(&dir, "argv").ends_with("--json\n--force\n"));
            assert_code_only_on_stdin(&dir);
            let _ = std::fs::remove_dir_all(dir);
        }

        #[test]
        fn a_child_echoing_the_code_is_scrubbed() {
            let dir = temp_dir("hostcli-echo");
            let echo = format!(
                r#"{{"schemaVersion":1,"step":"pair","status":"fail","detail":"bad code {CODE}"}}"#
            );
            let script = fake_script(&dir, &[&echo], 1);
            let tooling = HostCliTooling::new(HostCli::new(vec![
                "sh".into(),
                script.display().to_string(),
            ]));
            let mut steps = Vec::new();
            let error = tooling
                .pair("https://m.example.com", &code(), false, &mut |step| {
                    steps.push(step)
                })
                .unwrap_err();
            assert!(!format!("{error:?}").contains(CODE));
            assert!(!format!("{steps:?}").contains(CODE));
            let _ = std::fs::remove_dir_all(dir);
        }

        #[test]
        fn host_cli_maps_its_exit_codes() {
            for (exit, expect_ok) in [
                (0, true),
                (2, false),
                (3, false),
                (4, false),
                (5, false),
                (6, false),
                (7, false),
                (8, false),
                (9, true),
                (10, false),
            ] {
                let dir = temp_dir("hostcli-exit");
                let done = format!(
                    r#"{{"schemaVersion":1,"step":"done","status":"fail","exitCode":{exit}}}"#
                );
                let script = fake_script(&dir, &[&done], exit);
                let tooling = HostCliTooling::new(HostCli::new(vec![
                    "sh".into(),
                    script.display().to_string(),
                ]));
                let result = tooling.pair("https://m.example.com", &code(), false, &mut |_| {});
                assert_eq!(result.is_ok(), expect_ok, "{exit}: {result:?}");
                assert_code_only_on_stdin(&dir);
                let _ = std::fs::remove_dir_all(dir);
            }
        }

        #[test]
        fn a_hung_host_cli_is_killed_at_the_deadline() {
            let tooling = HostCliTooling::new(HostCli::new(vec![
                "sh".into(),
                "-c".into(),
                "sleep 600".into(),
            ]));
            let started = Instant::now();
            let result = tooling.pair_until(
                "https://m.example.com",
                &code(),
                false,
                Instant::now() + Duration::from_millis(300),
                &mut |_| {},
            );
            assert!(matches!(
                result,
                Err(ToolingError::Failed {
                    exit_code: None,
                    ..
                })
            ));
            assert!(started.elapsed() < Duration::from_secs(5));
        }

        /// Serves the installer from a local file instead of GitHub.
        struct CopyFetch {
            source: PathBuf,
            urls: std::sync::Mutex<Vec<String>>,
        }

        impl Fetch for CopyFetch {
            fn fetch(&self, url: &str, dest: &Path, _timeout: Duration) -> Result<(), String> {
                self.urls.lock().unwrap().push(url.into());
                std::fs::copy(&self.source, dest)
                    .map(|_| ())
                    .map_err(|error| error.to_string())
            }
        }

        fn installer(dir: &Path, lines: &[&str], exit: i32) -> InstallerTooling {
            InstallerTooling {
                kind: InstallerKind::Sh,
                base_url: "https://example.invalid/download/".into(),
                install_root: dir.join("root"),
                fetch: Box::new(CopyFetch {
                    source: fake_script(dir, lines, exit),
                    urls: Default::default(),
                }),
            }
        }

        #[test]
        fn the_installer_is_downloaded_run_in_json_mode_and_streamed() {
            let dir = temp_dir("installer");
            let tooling = installer(
                &dir,
                &[
                    r#"{"step":"platform","status":"ok","detail":"Darwin arm64"}"#,
                    r#"{"step":"install","status":"log","detail":"==> Installing"}"#,
                    "not json at all",
                    r#"{"step":"done","status":"ok","detail":"Mullion 1.2.3 is installed","role":"agent","version":"1.2.3","home":"/Users/me/opt/mullion"}"#,
                ],
                0,
            );
            let mut steps = Vec::new();
            let result = tooling.pair("https://m.example.com", &code(), false, &mut |step| {
                steps.push(step)
            });
            assert_eq!(result, Ok(Paired::default()));
            assert_code_only_on_stdin(&dir);
            let argv = read(&dir, "argv");
            assert_eq!(
                argv.lines().collect::<Vec<_>>(),
                [
                    "--json",
                    "--pairing-code-stdin",
                    "--role",
                    "agent",
                    &dir.join("root").display().to_string()
                ]
            );
            assert!(read(&dir, "env").contains("MULLION_AGENT_PRIMARY_URL=https://m.example.com"));
            let names: Vec<_> = steps
                .iter()
                .map(|step| format!("{}:{:?}", step.step, step.status))
                .collect();
            assert_eq!(
                names,
                [
                    "download:Start",
                    "download:Ok",
                    "platform:Ok",
                    "install:Log",
                    "done:Ok"
                ]
            );
            let _ = std::fs::remove_dir_all(dir);
        }

        #[test]
        fn installer_exit_codes_reach_the_user() {
            for exit in [1, 2, 3, 4, 5, 6] {
                let dir = temp_dir("installer-exit");
                let fail = format!(
                    r#"{{"step":"fetch","status":"fail","detail":"reason {exit}","exitCode":{exit}}}"#
                );
                let tooling = installer(&dir, &[&fail], exit);
                let Err(ToolingError::Failed { exit_code, message }) =
                    tooling.pair("https://m.example.com", &code(), false, &mut |_| {})
                else {
                    panic!("{exit}");
                };
                assert_eq!(exit_code, Some(exit));
                assert!(message.contains(&format!("reason {exit}")), "{message}");
                assert_code_only_on_stdin(&dir);
                let _ = std::fs::remove_dir_all(dir);
            }
        }

        #[test]
        fn local_tooling_selects_by_install_json() {
            let dir = temp_dir("local");
            let home = dir.join("home");
            std::fs::create_dir_all(&home).unwrap();
            let host = home.join("host.sh");
            std::fs::write(
                &host,
                format!(
                    "case \"$1\" in\n status) cat <<'EOF'\n{README_STATUS}\nEOF\n;;\n pair) cat >/dev/null; echo '{{\"schemaVersion\":1,\"step\":\"done\",\"status\":\"ok\",\"exitCode\":0,\"hostId\":\"h\"}}' ;;\nesac\n"
                ),
            )
            .unwrap();
            let observation = SharedObservation::default();
            let tooling = LocalTooling {
                locator: Locator::new(vec![home.clone()]),
                observation: observation.clone(),
                installer: installer(&dir, &[], 0),
                deadline: PAIR_DEADLINE,
            };
            // Nothing installed: the installer, into its root.
            let preflight = tooling.preflight();
            assert_eq!(
                preflight.installs_into,
                Some(dir.join("root").display().to_string())
            );
            assert_eq!(preflight.existing, ExistingPairing::None);

            // An old install.json without hostCli: blocked.
            std::fs::write(
                home.join("install.json"),
                r#"{"role":"agent","version":"0.3.0"}"#,
            )
            .unwrap();
            assert_eq!(tooling.preflight().blocked, Some(TOO_OLD.into()));
            assert_eq!(
                tooling.pair("https://m.example.com", &code(), false, &mut |_| {}),
                Err(ToolingError::NotAvailable {
                    reason: TOO_OLD.into()
                })
            );

            // A current one: mullion-host.
            std::fs::write(
                home.join("install.json"),
                format!(
                    r#"{{"role":"agent","version":"1.2.3","hostCli":["sh","{}"]}}"#,
                    host.display()
                ),
            )
            .unwrap();
            let preflight = tooling.preflight();
            assert_eq!(preflight.blocked, None);
            assert_eq!(preflight.installs_into, None);
            assert_eq!(
                tooling.pair("https://m.example.com", &code(), false, &mut |_| {}),
                Ok(Paired::default())
            );
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

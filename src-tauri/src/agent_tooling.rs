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
    HostCli, Install, Leftover, Locator, Observation, SharedObservation, StatusReport,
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
    "This version of Mullion can't add this computer from the tray. Update Mullion to pair from the tray.";
pub const PRIMARY: &str =
    "This computer runs a Mullion server, so it can't be added to another one as a host.";
pub const NOT_FOUND: &str = "Mullion is running on this computer, but the tray can't find its install. Name its folder as \"mullionHome\" in the tray's mullion.json (see the README), then try again.";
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
    /// The published installer predates JSON mode: it rejected `--json`
    /// (sh) or `-Json` (PowerShell).
    installer_too_old: bool,
}

/// The published installer is older than JSON mode: `deploy/install.sh`'s
/// "Unknown flag: --json", or PowerShell's unknown-parameter error.
fn says_installer_too_old(line: &str) -> bool {
    (line.contains("Unknown flag:")
        && (line.contains("--json") || line.contains("--pairing-code-stdin")))
        || (line.contains("parameter name")
            && (line.contains("'Json'") || line.contains("'PairingCodeFromStdin'")))
}

/// `mullion-host pair`'s human "==> paired host <id>" line, which
/// `install.sh` passes through as an `install` log step: the code is spent.
fn says_paired_host(detail: &str) -> bool {
    detail.trim_start().starts_with("==> paired host ")
}

pub const INSTALLER_TOO_OLD: &str = "The Mullion installer that is published right now is older than this tray app and can't be run by it yet. Install Mullion with the command shown in Mullion (Settings → Hosts → Add host), then open the link again.";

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
        installer_too_old: false,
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
            run.spent |= line.host_id
                || (line.step.step == "pair" && line.step.status == StepStatus::Ok)
                || (line.step.status != StepStatus::Fail
                    && line.step.detail.as_deref().is_some_and(says_paired_host));
            run.installer_too_old |= line
                .step
                .detail
                .as_deref()
                .is_some_and(says_installer_too_old);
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
    run.installer_too_old |= finished
        .stderr_tail
        .iter()
        .any(|line| says_installer_too_old(line));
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

/// `replace_existing`: re-pair a computer whose install already holds an
/// identity (`MULLION_AGENT_PAIRING_FORCE=1` / `-PairingForce`).
pub fn installer_invocation(
    kind: InstallerKind,
    script: &Path,
    install_root: &Path,
    origin: &str,
    replace_existing: bool,
) -> InstallerInvocation {
    let script = script.display().to_string();
    let root = install_root.display().to_string();
    let mut invocation = match kind {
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
    };
    if replace_existing {
        match kind {
            InstallerKind::Sh => invocation
                .env
                .push(("MULLION_AGENT_PAIRING_FORCE".into(), "1".into())),
            InstallerKind::PowerShell => invocation.args.push("-PairingForce".into()),
        }
    }
    invocation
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
        replace_existing: bool,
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
        let invocation = installer_invocation(
            self.kind,
            &script,
            &self.install_root,
            origin,
            replace_existing,
        );
        let run = run_pairing_child(invocation.command(), code, deadline, progress);
        let what = format!("Mullion's installer ({})", invocation.program);
        interrupted(&run, &what).unwrap_or_else(|| installer_outcome(run))
    }
}

/// The installers' exit codes (deploy/README.md) as an outcome.
fn installer_outcome(run: PairRun) -> Result<Paired, ToolingError> {
    let detail = run.last_failure.as_deref();
    if run.code != Some(0) && run.installer_too_old {
        return Err(ToolingError::NotAvailable {
            reason: INSTALLER_TOO_OLD.into(),
        });
    }
    let message = match run.code {
        // An identity was already there: the code went unused. The second
        // confirmation re-runs with --force (`mullion-host pair --force`
        // once install.json exists, or the installer's own force flag).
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

/// Which tooling a pairing goes through.
#[derive(Debug, PartialEq, Eq)]
pub enum Selection {
    HostCli(HostCli),
    Installer,
    Blocked(String),
}

/// `install.json` present and `mullion-host` understood → `mullion-host`;
/// nothing installed, or a partial install a failed installer run left
/// behind → the installer; installed but too old (a `current` without
/// `mullion-host`, no `hostCli`, or an unknown `schemaVersion`) → blocked.
/// `report` is `None` before the CLI has been asked.
pub fn select(
    install: Option<&Install>,
    leftover: Leftover,
    report: Option<&Result<StatusReport, String>>,
    mullion_running: bool,
) -> Selection {
    let Some(install) = install else {
        return match leftover {
            Leftover::Legacy => Selection::Blocked(TOO_OLD.into()),
            // The installer is idempotent into the same root.
            Leftover::Partial => Selection::Installer,
            Leftover::None if mullion_running => Selection::Blocked(NOT_FOUND.into()),
            Leftover::None => Selection::Installer,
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
            "The Mullion tray couldn't ask Mullion about this computer ({error}). Update or reinstall Mullion, then try again."
        )),
        Some(Ok(StatusReport::Known(_))) | None => Selection::HostCli(cli),
    }
}

const UNVERIFIED: &str = "Mullion was installed, but the tray couldn't check that this computer was added. Check the Hosts list in Mullion — don't use the code again.";
const INSTALLED_NOT_ADDED: &str = "Mullion was installed, but this computer wasn't added to the server yet. Confirm to try again; if Mullion says the code is used or expired, generate a new one.";

/// After the installer exited 0: what the fresh install's `status` says.
fn verify_installed(
    paired: Paired,
    status: Option<Result<StatusReport, String>>,
) -> Result<Paired, ToolingError> {
    match status {
        Some(Ok(StatusReport::Known(status))) if status.paired => Ok(paired),
        Some(Ok(StatusReport::Known(_))) => Err(ToolingError::Failed {
            exit_code: Some(0),
            message: INSTALLED_NOT_ADDED.into(),
        }),
        _ => Ok(Paired {
            warning: Some(paired.warning.unwrap_or_else(|| UNVERIFIED.into())),
        }),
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
        (None, _) if !observation.mullion_running && observation.leftover != Leftover::Legacy => {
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
        let leftover = if install.is_none() {
            self.locator.leftover()
        } else {
            Leftover::None
        };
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
            leftover,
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
        let left = || deadline.saturating_duration_since(Instant::now());
        let report = install
            .as_ref()
            .and_then(Install::host_cli)
            .map(|cli| cli.status_within(left()));
        let mullion_running = self.observation.get().mullion_running;
        let leftover = if install.is_none() {
            self.locator.leftover()
        } else {
            Leftover::None
        };
        match select(install.as_ref(), leftover, report.as_ref(), mullion_running) {
            Selection::Blocked(reason) => Err(ToolingError::NotAvailable { reason }),
            Selection::Installer => {
                let paired = self.installer.pair_until(
                    origin,
                    code,
                    replace_existing,
                    deadline,
                    progress,
                )?;
                // The installer's exit 0 alone doesn't prove the pairing:
                // ask the install it just wrote.
                let status = self
                    .locator
                    .find()
                    .and_then(|install| install.host_cli())
                    .map(|cli| cli.status_within(left()));
                verify_installed(paired, status)
            }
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
                reason: "Mullion is still starting. Try again in a moment.".into(),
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
pub(crate) mod tests;

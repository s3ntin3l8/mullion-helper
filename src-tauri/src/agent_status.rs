//! "Is Mullion running on this computer?" — shown in the tray menu, the tray
//! icon and the window.
//!
//! [`HostStatusProbe`] asks the install's own `mullion-host status --json`
//! (found through `install.json`) for its role, version, sessions, the
//! agent's channel, the dashboard URL and any available update. Where there
//! is no `mullion-host` to ask (nothing installed, an install from before it,
//! or it can't run), it falls back to a small probe of the local
//! `GET /ready`, which can't tell a Mullion agent from a primary, so those
//! labels stay neutral ("Mullion on this computer: …").

use crate::mullion_install::{
    HostStatus, Leftover, Locator, Observation, SharedObservation, StatusReport,
};
use crate::server_wrapper::{self, FullDiskAccess};
use crate::tray_status::AgentAttention;
use serde::Serialize;
use serde_json::Value;
use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpStream},
    sync::{
        atomic::{AtomicBool, AtomicU8, Ordering},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use tauri::{menu::MenuItem, AppHandle, Emitter, Runtime, Wry};

pub const EVENT: &str = "agent-status";
const DEFAULT_ADDR: ([u8; 4], u16) = ([127, 0, 0, 1], 3000);
const TIMEOUT: Duration = Duration::from_millis(750);
const MAX_RESPONSE: usize = 16 * 1024;
/// Each probe starts a Node process (`mullion-host status`), so idle
/// probing is slow; pairing and updates nudge an immediate one.
const PROBE_INTERVAL: Duration = Duration::from_secs(60);
/// While Mullion updates itself, so the window follows its phases.
const UPDATING_INTERVAL: Duration = Duration::from_secs(2);
/// After a pairing: how often, and how many times, to probe while the
/// agent's channel comes up (so the icon doesn't stay red for a minute).
const BURST_INTERVAL: Duration = Duration::from_secs(2);
const BURST_PROBES: u8 = 10;
const SLEEP_STEP: Duration = Duration::from_millis(200);

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum AgentStatus {
    /// `/ready` answered 200 with the expected shape.
    Running { sessions: u64 },
    /// `/ready` answered 503 `{status: "unavailable"}`.
    NotReady,
    /// Refused, timed out, or anything else.
    NotDetected,
    /// `mullion-host`: no install here.
    NotInstalled,
    /// Installed, but its service isn't running. `added_to_server`: it is
    /// added to a server, so being stopped means being disconnected.
    Stopped { added_to_server: bool },
    /// An agent that isn't added to a server yet.
    NotPaired {
        #[serde(skip_serializing_if = "Option::is_none")]
        sessions: Option<u64>,
    },
    /// An agent whose channel to its server is up.
    Connected {
        #[serde(skip_serializing_if = "Option::is_none")]
        primary: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        sessions: Option<u64>,
    },
    /// An agent added to a server whose channel isn't up.
    Disconnected {
        #[serde(skip_serializing_if = "Option::is_none")]
        primary: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        sessions: Option<u64>,
        /// `channel.state`, when the daemon reported one.
        #[serde(skip_serializing_if = "Option::is_none")]
        channel: Option<String>,
    },
    /// A Mullion server (primary) runs here.
    Primary {
        running: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        sessions: Option<u64>,
    },
    /// `mullion-host` answered with a `schemaVersion` this Helper doesn't know.
    UpdateMullion,
}

/// Shown when only `/ready` answered and the install has no `mullion-host`
/// to ask (an agent older than 0.3.75).
const FALLBACK_HINT: &str = "update Mullion to show its server and version here";
/// Shown when only `/ready` answered and no `install.json` was found.
const MISSING_RECORD_HINT: &str =
    "install record missing: update or re-run the Mullion installer to show its server and version here";

fn sessions_text(sessions: Option<u64>) -> String {
    match sessions {
        Some(1) => " (1 session)".into(),
        Some(count) => format!(" ({count} sessions)"),
        None => String::new(),
    }
}

impl AgentStatus {
    pub fn label(&self) -> String {
        let state = match self {
            Self::Running { sessions } => format!("running{}", sessions_text(Some(*sessions))),
            Self::NotReady => "starting".into(),
            Self::NotDetected => "not detected".into(),
            Self::NotInstalled => "not installed".into(),
            Self::Stopped { .. } => "not running".into(),
            // "Added to a server", never "paired": the SSH bridge owns that word.
            Self::NotPaired { sessions } => {
                format!("not added to a server yet{}", sessions_text(*sessions))
            }
            Self::Connected { primary, sessions } => format!(
                "connected to {}{}",
                primary.as_deref().unwrap_or("its server"),
                sessions_text(*sessions)
            ),
            Self::Disconnected {
                primary, sessions, ..
            } => format!(
                "disconnected from {}{}",
                primary.as_deref().unwrap_or("its server"),
                sessions_text(*sessions)
            ),
            Self::Primary { running, sessions } => format!(
                "Mullion server, {}{}",
                if *running { "running" } else { "not running" },
                sessions_text(*sessions)
            ),
            Self::UpdateMullion => "update Mullion to show its status here".into(),
        };
        format!("Mullion on this computer: {state}")
    }
}

/// One probe's answer: the status plus what `mullion-host` adds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentReport {
    pub status: AgentStatus,
    pub version: Option<String>,
    /// Opened by "Open dashboard", only through `open_dashboard`.
    pub dashboard_url: Option<String>,
    /// The version an available Mullion update goes to.
    pub update_target: Option<String>,
    /// The running update's phase (`None` when idle).
    pub update_phase: Option<String>,
    /// `mullion-host update` can run (there is a CLI to run it).
    pub can_update: bool,
    /// macOS: the "Full Disk Access: Mullion Server" line, from
    /// `macosAppWrapper`. `None`: no line (not macOS, opted out, or a
    /// Mullion too old to report it).
    pub full_disk_access: Option<FullDiskAccess>,
    /// An agent installed with `mullion-host`: its connection settings can
    /// be changed through `agent configure` (which an older Mullion lacks;
    /// the window says so when it asks).
    pub can_configure: bool,
    /// No `install.json` was found (only meaningful for the `/ready`
    /// fallback, where it picks the hint).
    pub install_record_missing: bool,
}

impl AgentReport {
    pub fn bare(status: AgentStatus) -> Self {
        Self {
            status,
            version: None,
            dashboard_url: None,
            update_target: None,
            update_phase: None,
            can_update: false,
            full_disk_access: None,
            can_configure: false,
            install_record_missing: false,
        }
    }

    pub fn label(&self) -> String {
        let label = self.status.label();
        let label = match &self.version {
            Some(version) => format!("{label} · v{version}"),
            None => label,
        };
        // An install.json written before `mullion-host` still carries a
        // version, so the hint can't hang on its absence.
        if self.is_ready_fallback() {
            let hint = if self.install_record_missing {
                MISSING_RECORD_HINT
            } else {
                FALLBACK_HINT
            };
            format!("{label} · {hint}")
        } else {
            label
        }
    }

    /// The status came from the `/ready` probe alone (no `mullion-host`
    /// report), so the server is unknown (the version may come from `install.json`).
    fn is_ready_fallback(&self) -> bool {
        matches!(
            self.status,
            AgentStatus::Running { .. } | AgentStatus::NotReady
        )
    }

    /// The tray menu's "Update Mullion" line, when there is one.
    pub fn update_menu_text(&self) -> Option<String> {
        if let Some(phase) = &self.update_phase {
            return Some(format!("Updating Mullion ({phase})…"));
        }
        let target = self.update_target.as_ref().filter(|_| self.can_update)?;
        Some(format!("Update Mullion to {target}"))
    }

    pub fn attention(&self) -> AgentAttention {
        match &self.status {
            AgentStatus::Disconnected { .. }
            | AgentStatus::Stopped {
                added_to_server: true,
            } => AgentAttention::Disconnected,
            _ if self.update_phase.is_some() || self.update_target.is_some() => {
                AgentAttention::UpdateAvailable
            }
            AgentStatus::Connected { .. } => AgentAttention::Connected,
            _ => AgentAttention::Quiet,
        }
    }

    pub fn view(&self) -> AgentStatusView {
        AgentStatusView {
            status: self.status.clone(),
            label: self.label(),
            version: self.version.clone(),
            has_dashboard: self.dashboard_url.is_some(),
            update_target: self.update_target.clone(),
            update_phase: self.update_phase.clone(),
            can_update: self.can_update,
            full_disk_access: self.full_disk_access.clone(),
            can_configure: self.can_configure,
        }
    }
}

/// What the webview sees. The dashboard URL itself stays in Rust: the window
/// asks Rust to open it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AgentStatusView {
    #[serde(flatten)]
    status: AgentStatus,
    label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<String>,
    has_dashboard: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    update_target: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    update_phase: Option<String>,
    can_update: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    full_disk_access: Option<FullDiskAccess>,
    can_configure: bool,
}

/// An http(s) URL, or nothing.
fn http_url(url: Option<&str>) -> Option<String> {
    let parsed = url::Url::parse(url?).ok()?;
    matches!(parsed.scheme(), "http" | "https").then(|| parsed.to_string())
}

/// Reads `mullion-host status --json` (schema 1) as a report, with the
/// user's `dashboardUrl` override from `mullion.json` (if any). A valid http(s) override replaces the reported
/// dashboard URL (the "Open dashboard" target) and nothing else: the status
/// line still names the origin the agent reports. An invalid one is ignored.
pub fn report_from_host_status_with(
    status: &HostStatus,
    dashboard_override: Option<&str>,
) -> AgentReport {
    let sessions = status.sessions.map(|sessions| sessions.alive);
    let primary = status
        .channel
        .as_ref()
        .and_then(|channel| channel.primary_origin.clone())
        .or_else(|| status.dashboard_url.clone());
    let state = if !status.installed {
        AgentStatus::NotInstalled
    } else if status.is_primary() {
        AgentStatus::Primary {
            running: status.running,
            sessions,
        }
    } else if !status.running {
        AgentStatus::Stopped {
            added_to_server: status.paired,
        }
    } else if !status.paired {
        AgentStatus::NotPaired { sessions }
    } else {
        match status
            .channel
            .as_ref()
            .map(|channel| channel.state.as_str())
        {
            Some("ready") => AgentStatus::Connected { primary, sessions },
            channel => AgentStatus::Disconnected {
                primary,
                sessions,
                channel: channel.map(str::to_owned),
            },
        }
    };
    AgentReport {
        status: state,
        version: status.version.clone(),
        dashboard_url: http_url(dashboard_override)
            .or_else(|| http_url(status.dashboard_url.as_deref())),
        update_target: status.update_target().map(str::to_owned),
        update_phase: status
            .updating()
            .then(|| status.update_phase.clone())
            .flatten(),
        can_update: status.installed,
        full_disk_access: status.macos_app_wrapper.as_ref().and_then(|wrapper| {
            server_wrapper::full_disk_access(wrapper, status.macos_full_disk_access.as_deref())
        }),
        can_configure: status.installed && status.role.as_deref() == Some("agent"),
        install_record_missing: false,
    }
}

pub trait AgentProbe: Send + Sync {
    fn probe(&self) -> AgentReport;
}

/// A hand-written HTTP/1.1 `GET /ready` over a plain `TcpStream` — no HTTP
/// client crate for one local request.
pub struct ReadyEndpointProbe {
    addr: SocketAddr,
    timeout: Duration,
}

impl Default for ReadyEndpointProbe {
    fn default() -> Self {
        Self::new(SocketAddr::from(DEFAULT_ADDR))
    }
}

impl ReadyEndpointProbe {
    pub fn new(addr: SocketAddr) -> Self {
        Self {
            addr,
            timeout: TIMEOUT,
        }
    }

    fn fetch(&self) -> Option<Vec<u8>> {
        // One overall deadline, so a server trickling bytes can't stretch
        // the probe past it.
        let deadline = Instant::now() + self.timeout;
        let mut stream = TcpStream::connect_timeout(&self.addr, self.timeout).ok()?;
        // `None` would mean "no timeout", so an exhausted budget bails here
        // rather than being passed on.
        let remaining = || {
            deadline
                .checked_duration_since(Instant::now())
                .filter(|left| !left.is_zero())
        };
        stream.set_write_timeout(Some(remaining()?)).ok()?;
        let request = format!(
            "GET /ready HTTP/1.1\r\nHost: {}\r\nAccept: application/json\r\nConnection: close\r\n\r\n",
            self.addr
        );
        stream.write_all(request.as_bytes()).ok()?;
        let mut response = Vec::new();
        let mut buffer = [0_u8; 4096];
        loop {
            let left = remaining()?;
            stream.set_read_timeout(Some(left)).ok()?;
            match stream.read(&mut buffer) {
                Ok(0) => return Some(response),
                Ok(read) => {
                    response.extend_from_slice(&buffer[..read]);
                    if response.len() > MAX_RESPONSE {
                        // Oversized: not the endpoint we're looking for.
                        return None;
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => return None,
            }
        }
    }
}

impl ReadyEndpointProbe {
    pub fn probe_ready(&self) -> AgentStatus {
        self.fetch()
            .map_or(AgentStatus::NotDetected, |response| classify(&response))
    }
}

impl AgentProbe for ReadyEndpointProbe {
    fn probe(&self) -> AgentReport {
        AgentReport::bare(self.probe_ready())
    }
}

/// `mullion-host status --json` where there is one, `/ready` otherwise.
/// Shares what it saw with the pairing tooling.
pub struct HostStatusProbe {
    locator: Locator,
    ready: ReadyEndpointProbe,
    observation: SharedObservation,
    /// The in-flight update phase last seen, and since when.
    phase_seen: Mutex<Option<(String, Instant)>>,
    /// Whether the "no install.json" line is already logged, so the 60 s
    /// probe doesn't repeat it.
    missing_record_logged: AtomicBool,
    /// App data directory holding `mullion.json` (for `dashboardUrl`).
    data_dir: Option<std::path::PathBuf>,
    /// Whether an invalid `dashboardUrl` was already warned about.
    override_warned: AtomicBool,
}

/// How long one in-flight update phase may stay unchanged before it counts
/// as an update that died (Mullion's own `STALE_STATUS_SECONDS`). Until
/// mullion-session-manager#3865 ships `updateStatus.stale`, `status --json`
/// copies `.update-status.json`'s phase however old it is, so a killed
/// self-update would otherwise read as "Updating…" (and fast polling)
/// forever. A real update still running answers `update` with exit 12.
pub const STALE_UPDATE_PHASE: Duration = Duration::from_secs(30 * 60);

/// Tracks `phase` across probes; true once the same in-flight phase has been
/// seen for [`STALE_UPDATE_PHASE`].
fn phase_is_stale(seen: &mut Option<(String, Instant)>, phase: Option<&str>, now: Instant) -> bool {
    let Some(phase) = phase else {
        *seen = None;
        return false;
    };
    match seen {
        Some((last, since)) if last == phase => {
            now.saturating_duration_since(*since) >= STALE_UPDATE_PHASE
        }
        _ => {
            *seen = Some((phase.to_owned(), now));
            false
        }
    }
}

impl HostStatusProbe {
    pub fn new(
        locator: Locator,
        ready: ReadyEndpointProbe,
        observation: SharedObservation,
    ) -> Self {
        Self {
            locator,
            ready,
            observation,
            phase_seen: Mutex::new(None),
            missing_record_logged: AtomicBool::new(false),
            data_dir: None,
            override_warned: AtomicBool::new(false),
        }
    }

    /// Reads the `dashboardUrl` override from `<data_dir>/mullion.json`.
    pub fn with_data_dir(mut self, data_dir: std::path::PathBuf) -> Self {
        self.data_dir = Some(data_dir);
        self
    }

    /// The override, re-read each probe so an edit applies without a
    /// restart. An invalid one is dropped, with one warning (the key and
    /// scheme only, never the value).
    fn dashboard_override(&self) -> Option<String> {
        let raw = crate::mullion_install::configured_dashboard_url(self.data_dir.as_deref()?)?;
        if http_url(Some(&raw)).is_some() {
            self.override_warned.store(false, Ordering::Relaxed);
            return Some(raw);
        }
        if !self.override_warned.swap(true, Ordering::Relaxed) {
            let scheme = url::Url::parse(&raw)
                .map(|parsed| parsed.scheme().to_owned())
                .unwrap_or_else(|_| "none".into());
            log::warn!(
                "ignoring `dashboardUrl` in mullion.json: not an http(s) URL (scheme: {scheme})"
            );
        }
        None
    }
}

impl AgentProbe for HostStatusProbe {
    fn probe(&self) -> AgentReport {
        let install = self.locator.find();
        if install.is_some() {
            // Found again: a later disappearance logs afresh.
            self.missing_record_logged.store(false, Ordering::Relaxed);
        }
        let report = install
            .as_ref()
            .and_then(|install| install.host_cli())
            .map(|cli| cli.status());
        let (agent, mullion_running) = match &report {
            Some(Ok(StatusReport::Known(status))) => {
                let mut agent =
                    report_from_host_status_with(status, self.dashboard_override().as_deref());
                let mut seen = self.phase_seen.lock().expect("phase mutex poisoned");
                if phase_is_stale(&mut seen, agent.update_phase.as_deref(), Instant::now()) {
                    // Back to normal polling, with "Update Mullion" offered again.
                    agent.update_phase = None;
                }
                (agent, status.running)
            }
            Some(Ok(StatusReport::UnsupportedSchema(_))) => {
                let running = self.ready.probe_ready() != AgentStatus::NotDetected;
                let mut agent = AgentReport::bare(AgentStatus::UpdateMullion);
                agent.version = install
                    .as_ref()
                    .and_then(|install| install.info.version.clone());
                (agent, running)
            }
            // No mullion-host to ask, or it couldn't answer: /ready.
            Some(Err(_)) | None => {
                let ready = self.ready.probe_ready();
                let running = ready != AgentStatus::NotDetected;
                let installed = install.is_some() || self.locator.leftover() != Leftover::None;
                let status = match (installed, ready) {
                    (false, AgentStatus::NotDetected) => AgentStatus::NotInstalled,
                    (true, AgentStatus::NotDetected) => AgentStatus::Stopped {
                        added_to_server: false,
                    },
                    (_, ready) => ready,
                };
                let mut agent = AgentReport::bare(status);
                agent.version = install
                    .as_ref()
                    .and_then(|install| install.info.version.clone());
                agent.install_record_missing = install.is_none();
                if install.is_none() && running {
                    if !self.missing_record_logged.swap(true, Ordering::Relaxed) {
                        log::info!(
                            "Mullion answers /ready but no install.json was found; checked: {}",
                            self.locator.candidates_text()
                        );
                    }
                } else if !running {
                    // Nothing answering: the next time it does is a new occurrence.
                    self.missing_record_logged.store(false, Ordering::Relaxed);
                }
                (agent, running)
            }
        };
        self.observation.set(Observation {
            leftover: if install.is_none() {
                self.locator.leftover()
            } else {
                Leftover::None
            },
            install,
            report,
            mullion_running,
        });
        agent
    }
}

/// Classifies a complete HTTP response. Strict: anything that isn't exactly
/// the shapes Mullion's `/ready` returns is `NotDetected`.
fn classify(response: &[u8]) -> AgentStatus {
    let Some(split) = response.windows(4).position(|window| window == b"\r\n\r\n") else {
        return AgentStatus::NotDetected;
    };
    let Ok(head) = std::str::from_utf8(&response[..split]) else {
        return AgentStatus::NotDetected;
    };
    let mut body = &response[split + 4..];
    let mut lines = head.split("\r\n");
    let status_code = lines.next().and_then(|line| {
        let mut parts = line.split(' ');
        let version = parts.next()?;
        if !version.starts_with("HTTP/1.") {
            return None;
        }
        parts.next()?.parse::<u16>().ok()
    });
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        if name.eq_ignore_ascii_case("transfer-encoding") {
            // Mullion sends a Content-Length; a chunked body isn't it.
            return AgentStatus::NotDetected;
        }
        if name.eq_ignore_ascii_case("content-length") {
            match value.parse::<usize>() {
                Ok(length) if length <= body.len() => body = &body[..length],
                _ => return AgentStatus::NotDetected,
            }
        }
    }
    let Ok(json) = serde_json::from_slice::<Value>(body) else {
        return AgentStatus::NotDetected;
    };
    match (status_code, json.get("status").and_then(Value::as_str)) {
        (Some(200), Some("ready")) => {
            let sessions = json.get("sessions");
            let count = |key| sessions.and_then(|sessions| sessions.get(key)?.as_u64());
            match (count("tracked"), count("alive")) {
                (Some(_), Some(alive)) => AgentStatus::Running { sessions: alive },
                _ => AgentStatus::NotDetected,
            }
        }
        (Some(503), Some("unavailable")) => AgentStatus::NotReady,
        _ => AgentStatus::NotDetected,
    }
}

/// Probes until `shutdown` is set, calling `on_change` with each report that
/// differs from the previous one (the first probe always counts as a change).
/// Waits `interval` between probes (less while Mullion updates itself, or
/// at once when `nudge` is set). Sleeps in short steps so shutdown is prompt.
fn run_probe_loop(
    probe: &dyn AgentProbe,
    shutdown: &AtomicBool,
    nudge: &AtomicBool,
    burst: &AtomicU8,
    interval: Duration,
    mut on_change: impl FnMut(&AgentReport),
) {
    let mut last: Option<AgentReport> = None;
    while !shutdown.load(Ordering::SeqCst) {
        nudge.store(false, Ordering::SeqCst);
        let report = probe.probe();
        // Not fetch_update/try_update: renamed between toolchains. A
        // concurrent refresh_burst() winning the race only restarts the burst.
        let left = burst.load(Ordering::SeqCst);
        let bursting = left > 0
            && burst
                .compare_exchange(left, left - 1, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok();
        let wait = if bursting {
            interval.min(BURST_INTERVAL)
        } else if report.update_phase.is_some() {
            interval.min(UPDATING_INTERVAL)
        } else {
            interval
        };
        if last.as_ref() != Some(&report) {
            on_change(&report);
            last = Some(report);
        }
        let mut slept = Duration::ZERO;
        while slept < wait && !shutdown.load(Ordering::SeqCst) && !nudge.load(Ordering::SeqCst) {
            let step = SLEEP_STEP.min(wait - slept);
            thread::sleep(step);
            slept += step;
        }
    }
}

type OnChange<R> = Box<dyn Fn(&AppHandle<R>, &AgentReport) + Send + Sync>;

struct Inner<R: Runtime> {
    app: AppHandle<R>,
    item: MenuItem<R>,
    probe: Box<dyn AgentProbe>,
    on_change: OnChange<R>,
    current: Mutex<AgentReport>,
    shutdown: AtomicBool,
    nudge: AtomicBool,
    burst: AtomicU8,
    worker: Mutex<Option<JoinHandle<()>>>,
    blocking_shutdown: Mutex<()>,
}

/// Owns the background probe thread, the tray menu item it updates, and the
/// latest report for the `agent_status` command. `on_change` updates the
/// rest of the tray (icon, "Open dashboard", "Update Mullion"). Shuts down
/// like `TrayStatus`.
pub struct AgentStatusSource<R: Runtime = Wry>(Arc<Inner<R>>);

impl<R: Runtime> Clone for AgentStatusSource<R> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<R: Runtime> AgentStatusSource<R> {
    pub fn new(
        app: AppHandle<R>,
        item: MenuItem<R>,
        probe: Box<dyn AgentProbe>,
        on_change: OnChange<R>,
    ) -> Self {
        let initial = AgentReport::bare(AgentStatus::NotDetected);
        let _ = item.set_text(initial.label());
        Self(Arc::new(Inner {
            app,
            item,
            probe,
            on_change,
            current: Mutex::new(initial),
            shutdown: AtomicBool::new(false),
            nudge: AtomicBool::new(false),
            burst: AtomicU8::new(0),
            worker: Mutex::new(None),
            blocking_shutdown: Mutex::new(()),
        }))
    }

    pub fn launch(&self) {
        let _shutdown = self
            .0
            .blocking_shutdown
            .lock()
            .expect("shutdown mutex poisoned");
        let mut worker = self.0.worker.lock().expect("worker mutex poisoned");
        if self.0.shutdown.load(Ordering::SeqCst) {
            return;
        }
        let source = self.clone();
        *worker = Some(thread::spawn(move || {
            run_probe_loop(
                source.0.probe.as_ref(),
                &source.0.shutdown,
                &source.0.nudge,
                &source.0.burst,
                PROBE_INTERVAL,
                |report| source.set(report.clone()),
            )
        }));
    }

    /// Probes again now (after starting an update).
    pub fn refresh(&self) {
        self.0.nudge.store(true, Ordering::SeqCst);
    }

    /// Probes now, then every couple of seconds for a little while (after a
    /// pairing, while the agent's channel comes up).
    pub fn refresh_burst(&self) {
        self.0.burst.store(BURST_PROBES, Ordering::SeqCst);
        self.refresh();
    }

    pub fn report(&self) -> AgentReport {
        self.0
            .current
            .lock()
            .expect("agent status mutex poisoned")
            .clone()
    }

    pub fn current(&self) -> AgentStatusView {
        self.report().view()
    }

    fn set(&self, report: AgentReport) {
        *self.0.current.lock().expect("agent status mutex poisoned") = report.clone();
        let _ = self.0.item.set_text(report.label());
        (self.0.on_change)(&self.0.app, &report);
        let _ = self.0.app.emit(EVENT, report.view());
    }

    pub fn shutdown(&self) {
        self.0.shutdown.store(true, Ordering::SeqCst);
    }

    /// Waits for the probe thread to stop before Tauri tears down its event
    /// loop. Only call this from the updater's background callback.
    #[cfg(windows)]
    pub fn shutdown_for_update(&self) {
        let _shutdown = self
            .0
            .blocking_shutdown
            .lock()
            .expect("shutdown mutex poisoned");
        self.shutdown();
        let worker = self.0.worker.lock().expect("worker mutex poisoned").take();
        if let Some(worker) = worker {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn report_from_host_status(status: &HostStatus) -> AgentReport {
        report_from_host_status_with(status, None)
    }
    use std::sync::atomic::AtomicUsize;

    fn serve_once(response: Vec<u8>) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 1024];
            let read = stream.read(&mut request).unwrap();
            let request = String::from_utf8_lossy(&request[..read]).to_string();
            assert!(request.starts_with("GET /ready HTTP/1.1\r\n"), "{request}");
            assert!(request.contains("Connection: close\r\n"), "{request}");
            let _ = stream.write_all(&response);
        });
        addr
    }

    fn http(status: &str, body: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 {status}\r\ncontent-type: application/json; charset=utf-8\r\ncontent-length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    }

    fn probe(response: Vec<u8>) -> AgentStatus {
        ReadyEndpointProbe::new(serve_once(response)).probe_ready()
    }

    #[test]
    fn a_ready_response_is_running_with_the_alive_count() {
        assert_eq!(
            probe(http(
                "200 OK",
                r#"{"status":"ready","sessions":{"tracked":4,"alive":3}}"#
            )),
            AgentStatus::Running { sessions: 3 }
        );
    }

    #[test]
    fn the_wrong_shape_is_not_detected() {
        for body in [
            r#"{"status":"ready"}"#,
            r#"{"status":"ready","sessions":{"alive":3}}"#,
            r#"{"status":"ready","sessions":{"tracked":4,"alive":-1}}"#,
            r#"{"status":"healthy"}"#,
            "<html>ok</html>",
        ] {
            assert_eq!(
                probe(http("200 OK", body)),
                AgentStatus::NotDetected,
                "{body}"
            );
        }
        assert_eq!(
            probe(http(
                "404 Not Found",
                r#"{"status":"ready","sessions":{"tracked":0,"alive":0}}"#
            )),
            AgentStatus::NotDetected
        );
    }

    #[test]
    fn unavailable_503_is_not_ready() {
        assert_eq!(
            probe(http(
                "503 Service Unavailable",
                r#"{"status":"unavailable"}"#
            )),
            AgentStatus::NotReady
        );
        assert_eq!(
            probe(http("503 Service Unavailable", r#"{"status":"down"}"#)),
            AgentStatus::NotDetected
        );
    }

    #[test]
    fn a_refused_connection_is_not_detected() {
        let addr = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        // The listener is dropped, so the port refuses.
        assert_eq!(
            ReadyEndpointProbe::new(addr).probe_ready(),
            AgentStatus::NotDetected
        );
    }

    #[test]
    fn a_hanging_server_returns_within_the_timeout() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hold = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            // Trickle a byte at a time, never finishing.
            for _ in 0..40 {
                if stream.write_all(b"H").is_err() {
                    break;
                }
                thread::sleep(Duration::from_millis(100));
            }
        });
        let started = Instant::now();
        assert_eq!(
            ReadyEndpointProbe::new(addr).probe_ready(),
            AgentStatus::NotDetected
        );
        assert!(started.elapsed() < Duration::from_millis(1500));
        drop(hold);
    }

    #[test]
    fn an_oversized_body_is_capped_and_not_detected() {
        let body = format!(
            r#"{{"status":"ready","sessions":{{"tracked":1,"alive":1}},"pad":"{}"}}"#,
            "x".repeat(32 * 1024)
        );
        assert_eq!(probe(http("200 OK", &body)), AgentStatus::NotDetected);
    }

    #[test]
    fn chunked_or_truncated_bodies_are_not_detected() {
        let chunked =
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\n{}\r\n0\r\n\r\n".to_vec();
        assert_eq!(classify(&chunked), AgentStatus::NotDetected);
        let truncated =
            b"HTTP/1.1 200 OK\r\ncontent-length: 500\r\n\r\n{\"status\":\"ready\"}".to_vec();
        assert_eq!(classify(&truncated), AgentStatus::NotDetected);
        assert_eq!(classify(b"garbage"), AgentStatus::NotDetected);
    }

    const HINT: &str = "update Mullion to show its server and version here";
    const MISSING: &str = "install record missing: update or re-run the Mullion installer to show its server and version here";

    fn label(status: AgentStatus) -> String {
        AgentReport::bare(status).label()
    }

    #[test]
    fn running_fallback_label_says_why_detail_is_missing() {
        assert_eq!(
            label(AgentStatus::Running { sessions: 1 }),
            format!("Mullion on this computer: running (1 session) · {HINT}")
        );
    }

    #[test]
    fn not_ready_fallback_label_says_why_detail_is_missing() {
        assert_eq!(
            label(AgentStatus::NotReady),
            format!("Mullion on this computer: starting · {HINT}")
        );
    }

    #[test]
    fn missing_install_record_has_its_own_hint() {
        let mut report = AgentReport::bare(AgentStatus::Running { sessions: 2 });
        report.install_record_missing = true;
        assert_eq!(
            report.label(),
            format!("Mullion on this computer: running (2 sessions) · {MISSING}")
        );
    }

    #[test]
    fn fallback_keeps_the_hint_when_install_json_gave_a_version() {
        let mut report = AgentReport::bare(AgentStatus::Running { sessions: 1 });
        report.version = Some("0.3.73".into());
        assert_eq!(
            report.label(),
            format!("Mullion on this computer: running (1 session) · v0.3.73 · {HINT}")
        );
    }

    #[test]
    fn not_paired_label() {
        assert_eq!(
            label(AgentStatus::NotPaired { sessions: None }),
            "Mullion on this computer: not added to a server yet"
        );
    }

    #[test]
    fn connected_label_has_no_hint() {
        let mut report = AgentReport::bare(AgentStatus::Connected {
            primary: Some("https://m.example".into()),
            sessions: None,
        });
        report.version = Some("0.3.80".into());
        assert_eq!(
            report.label(),
            "Mullion on this computer: connected to https://m.example · v0.3.80"
        );
    }

    #[test]
    fn disconnected_label() {
        assert_eq!(
            label(AgentStatus::Disconnected {
                primary: None,
                sessions: None,
                channel: None,
            }),
            "Mullion on this computer: disconnected from its server"
        );
    }

    #[test]
    fn dashboard_override_changes_only_the_open_target() {
        use crate::mullion_install::tests::README_STATUS;
        let status = host_status(README_STATUS);
        let plain = report_from_host_status(&status);
        let over = report_from_host_status_with(&status, Some("https://mullion.example.com/app"));
        assert_eq!(
            over.dashboard_url.as_deref(),
            Some("https://mullion.example.com/app")
        );
        assert_ne!(over.dashboard_url, plain.dashboard_url);
        assert_eq!(over.status, plain.status);
        assert_eq!(over.label(), plain.label());
    }

    #[test]
    fn invalid_dashboard_overrides_are_ignored() {
        use crate::mullion_install::tests::README_STATUS;
        let status = host_status(README_STATUS);
        let plain = report_from_host_status(&status);
        for bad in [
            "file:///etc/passwd",
            "",
            "   ",
            "javascript:alert(1)",
            "nope",
        ] {
            let report = report_from_host_status_with(&status, Some(bad));
            assert_eq!(report.dashboard_url, plain.dashboard_url, "{bad:?}");
        }
        assert_eq!(report_from_host_status_with(&status, None), plain);
    }

    #[test]
    fn the_probe_reads_the_override_from_mullion_json() {
        let dir = std::env::temp_dir().join(format!("mullion-dash-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let probe = HostStatusProbe::new(
            Locator::new(vec![]),
            ReadyEndpointProbe::default(),
            SharedObservation::default(),
        )
        .with_data_dir(dir.clone());
        assert_eq!(probe.dashboard_override(), None);
        std::fs::write(
            dir.join(crate::mullion_install::CONFIG_FILE),
            r#"{"dashboardUrl": "https://m.example.com"}"#,
        )
        .unwrap();
        assert_eq!(
            probe.dashboard_override().as_deref(),
            Some("https://m.example.com")
        );
        std::fs::write(
            dir.join(crate::mullion_install::CONFIG_FILE),
            r#"{"dashboardUrl": "file:///etc/passwd"}"#,
        )
        .unwrap();
        assert_eq!(probe.dashboard_override(), None);
        assert!(probe.override_warned.load(Ordering::Relaxed));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn update_mullion_label() {
        assert_eq!(
            label(AgentStatus::UpdateMullion),
            "Mullion on this computer: update Mullion to show its status here"
        );
    }

    #[test]
    fn labels_are_neutral() {
        assert_eq!(
            AgentStatus::Running { sessions: 2 }.label(),
            "Mullion on this computer: running (2 sessions)"
        );
        assert_eq!(
            AgentStatus::Running { sessions: 1 }.label(),
            "Mullion on this computer: running (1 session)"
        );
        assert_eq!(
            AgentStatus::NotReady.label(),
            "Mullion on this computer: starting"
        );
        assert_eq!(
            AgentStatus::NotDetected.label(),
            "Mullion on this computer: not detected"
        );
        let view =
            serde_json::to_value(AgentReport::bare(AgentStatus::Running { sessions: 2 }).view())
                .unwrap();
        assert_eq!(view["state"], "running");
        assert_eq!(view["sessions"], 2);
        assert_eq!(
            view["label"],
            format!("Mullion on this computer: running (2 sessions) · {HINT}")
        );
        assert_eq!(view["has_dashboard"], false);
        assert_eq!(view["can_update"], false);
    }

    fn host_status(json: &str) -> HostStatus {
        match crate::mullion_install::parse_status(json) {
            Some(StatusReport::Known(status)) => *status,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_documented_status_reads_as_connected_with_an_update() {
        let report =
            report_from_host_status(&host_status(crate::mullion_install::tests::README_STATUS));
        assert_eq!(
            report.status,
            AgentStatus::Connected {
                primary: Some("https://mullion.example.com".into()),
                sessions: Some(2)
            }
        );
        assert_eq!(
            report.label(),
            "Mullion on this computer: connected to https://mullion.example.com (2 sessions) · v1.2.3"
        );
        assert_eq!(
            report.dashboard_url.as_deref(),
            Some("https://mullion.example.com/")
        );
        assert_eq!(report.update_target.as_deref(), Some("1.3.0"));
        assert_eq!(report.update_phase, None);
        assert!(report.can_update);
        assert_eq!(
            report.update_menu_text().as_deref(),
            Some("Update Mullion to 1.3.0")
        );
        // An update is pending, so the icon says so even though it's connected.
        assert_eq!(report.attention(), AgentAttention::UpdateAvailable);
        let view = serde_json::to_value(report.view()).unwrap();
        assert_eq!(view["state"], "connected");
        assert_eq!(view["primary"], "https://mullion.example.com");
        assert_eq!(view["version"], "1.2.3");
        assert_eq!(view["has_dashboard"], true);
        assert_eq!(view["update_target"], "1.3.0");
        // The URL itself never reaches the webview.
        assert!(view.get("dashboard_url").is_none());
    }

    #[test]
    fn every_status_shape_has_a_state() {
        use crate::mullion_install::tests::{NOT_INSTALLED_STATUS, README_STATUS};
        let edit = |from: &str, to: &str| host_status(&README_STATUS.replace(from, to));
        let no_update = |status: HostStatus| HostStatus {
            update: None,
            ..status
        };
        assert_eq!(
            report_from_host_status(&host_status(NOT_INSTALLED_STATUS)).status,
            AgentStatus::NotInstalled
        );
        let stopped = report_from_host_status(&edit("\"running\": true", "\"running\": false"));
        assert_eq!(
            stopped.status,
            AgentStatus::Stopped {
                added_to_server: true
            }
        );
        assert_eq!(stopped.attention(), AgentAttention::Disconnected);
        let unpaired =
            report_from_host_status(&no_update(edit("\"paired\": true", "\"paired\": false")));
        assert_eq!(
            unpaired.status,
            AgentStatus::NotPaired { sessions: Some(2) }
        );
        assert_eq!(unpaired.attention(), AgentAttention::Quiet);
        assert!(!unpaired.label().contains("paired"));
        let backoff = report_from_host_status(&no_update(edit(
            "\"state\": \"ready\"",
            "\"state\": \"backoff\"",
        )));
        assert_eq!(
            backoff.status,
            AgentStatus::Disconnected {
                primary: Some("https://mullion.example.com".into()),
                sessions: Some(2),
                channel: Some("backoff".into())
            }
        );
        assert_eq!(backoff.attention(), AgentAttention::Disconnected);
        let primary = report_from_host_status(&no_update(edit(
            "\"role\": \"agent\"",
            "\"role\": \"primary\"",
        )));
        assert_eq!(
            primary.status,
            AgentStatus::Primary {
                running: true,
                sessions: Some(2)
            }
        );
        assert_eq!(primary.attention(), AgentAttention::Quiet);
        let connected = report_from_host_status(&no_update(host_status(README_STATUS)));
        assert_eq!(connected.attention(), AgentAttention::Connected);
        let updating = report_from_host_status(&edit(
            "\"updatePhase\": \"idle\"",
            "\"updatePhase\": \"downloading\"",
        ));
        assert_eq!(updating.update_phase.as_deref(), Some("downloading"));
        assert_eq!(
            updating.update_menu_text().as_deref(),
            Some("Updating Mullion (downloading)…")
        );
        // A non-http dashboard URL is never offered.
        let odd = report_from_host_status(&edit(
            "\"dashboardUrl\": \"https://mullion.example.com\"",
            "\"dashboardUrl\": \"file:///etc/passwd\"",
        ));
        assert_eq!(odd.dashboard_url, None);
    }

    #[test]
    fn the_wrapper_check_becomes_the_full_disk_access_line() {
        use crate::mullion_install::tests::README_STATUS;
        let with = |wrapper: &str| {
            report_from_host_status(&host_status(&README_STATUS.replacen(
                '{',
                &format!(r#"{{"macosAppWrapper": {wrapper},"#),
                1,
            )))
        };
        let stale = with(
            r#"{"path":"/Users/me/opt/mullion/Mullion Server.app","exists":true,"signatureValid":true,"plistPointsAtWrapper":true,"state":"active","nodeSource":"/a","currentNode":"/b","stale":true}"#,
        );
        let line = stale.full_disk_access.clone().unwrap();
        assert_eq!(
            line.label,
            "Full Disk Access: Mullion Server — re-grant needed (node changed)"
        );
        let view = serde_json::to_value(stale.view()).unwrap();
        assert_eq!(
            view["full_disk_access"]["path"],
            "/Users/me/opt/mullion/Mullion Server.app"
        );
        assert_eq!(view["full_disk_access"]["can_refresh"], true);
        assert_eq!(view["can_configure"], true);
        // Not macOS, opted out, or an older Mullion: no line, nothing sent.
        for absent in [
            with("null"),
            report_from_host_status(&host_status(README_STATUS)),
        ] {
            assert_eq!(absent.full_disk_access, None);
            assert!(serde_json::to_value(absent.view())
                .unwrap()
                .get("full_disk_access")
                .is_none());
        }
        // A primary's connection settings aren't an agent's.
        let primary = report_from_host_status(&host_status(
            &README_STATUS.replace("\"role\": \"agent\"", "\"role\": \"primary\""),
        ));
        assert!(!primary.can_configure);
        assert!(!AgentReport::bare(AgentStatus::NotDetected).can_configure);
    }

    #[test]
    fn the_reported_grant_reaches_the_window() {
        use crate::mullion_install::tests::README_STATUS;
        const WRAPPER: &str = r#""macosAppWrapper": {"exists":true,"signatureValid":true,"plistPointsAtWrapper":true,"state":"active"},"#;
        let with = |grant: &str| {
            report_from_host_status(&host_status(&README_STATUS.replacen(
                '{',
                &format!("{{{WRAPPER}{grant}"),
                1,
            )))
        };
        for (grant, label, granted) in [
            (
                r#""macosFullDiskAccess":"granted","#,
                "Full Disk Access: Mullion Server — granted",
                Some(true),
            ),
            (
                r#""macosFullDiskAccess":"denied","#,
                "Full Disk Access: Mullion Server — not granted yet",
                Some(false),
            ),
            (
                r#""macosFullDiskAccess":"maybe","#,
                "Full Disk Access: Mullion Server",
                None,
            ),
            ("", "Full Disk Access: Mullion Server", None),
        ] {
            let report = with(grant);
            assert_eq!(report.full_disk_access.as_ref().unwrap().label, label);
            let view = serde_json::to_value(report.view()).unwrap();
            assert_eq!(
                view["full_disk_access"]
                    .get("granted")
                    .and_then(serde_json::Value::as_bool),
                granted,
                "{grant}"
            );
        }
    }

    #[test]
    fn an_update_phase_unchanged_for_30_minutes_is_stale() {
        let start = Instant::now();
        let mut seen = None;
        assert!(!phase_is_stale(&mut seen, Some("downloading"), start));
        assert!(!phase_is_stale(
            &mut seen,
            Some("downloading"),
            start + STALE_UPDATE_PHASE - Duration::from_secs(1)
        ));
        assert!(phase_is_stale(
            &mut seen,
            Some("downloading"),
            start + STALE_UPDATE_PHASE
        ));
        // A new phase is progress: its clock starts over.
        let later = start + STALE_UPDATE_PHASE;
        assert!(!phase_is_stale(&mut seen, Some("installing"), later));
        assert!(!phase_is_stale(
            &mut seen,
            Some("installing"),
            later + Duration::from_secs(60)
        ));
        // Idle resets it.
        assert!(!phase_is_stale(&mut seen, None, later));
        assert_eq!(seen, None);
    }

    #[test]
    fn new_labels() {
        assert_eq!(
            AgentStatus::NotInstalled.label(),
            "Mullion on this computer: not installed"
        );
        assert_eq!(
            AgentStatus::UpdateMullion.label(),
            "Mullion on this computer: update Mullion to show its status here"
        );
        assert_eq!(
            AgentStatus::Disconnected {
                primary: None,
                sessions: None,
                channel: None
            }
            .label(),
            "Mullion on this computer: disconnected from its server"
        );
    }

    #[cfg(unix)]
    mod host_probe {
        use super::*;
        use crate::mullion_install::tests::{temp_dir, README_STATUS};

        fn refused() -> ReadyEndpointProbe {
            let addr = std::net::TcpListener::bind("127.0.0.1:0")
                .unwrap()
                .local_addr()
                .unwrap();
            ReadyEndpointProbe::new(addr)
        }

        #[test]
        fn ready_without_install_json_reports_a_missing_install_record() {
            let home = temp_dir("probe-missing");
            let ready = ReadyEndpointProbe::new(serve_once(http(
                "200 OK",
                r#"{"status":"ready","sessions":{"tracked":1,"alive":1}}"#,
            )));
            let probe = HostStatusProbe::new(
                Locator::new(vec![home.clone()]),
                ready,
                SharedObservation::default(),
            );
            let report = probe.probe();
            assert_eq!(report.status, AgentStatus::Running { sessions: 1 });
            assert!(report.install_record_missing);
            assert!(report.label().contains("install record missing"));
            let _ = std::fs::remove_dir_all(home);
        }

        #[test]
        fn uses_mullion_host_and_shares_what_it_saw() {
            let home = temp_dir("probe");
            let host = home.join("host.sh");
            std::fs::write(&host, format!("cat <<'EOF'\n{README_STATUS}\nEOF\n")).unwrap();
            std::fs::write(
                home.join("install.json"),
                format!(
                    r#"{{"role":"agent","version":"1.2.3","hostCli":["sh","{}"]}}"#,
                    host.display()
                ),
            )
            .unwrap();
            let observation = SharedObservation::default();
            let probe = HostStatusProbe::new(
                Locator::new(vec![home.clone()]),
                refused(),
                observation.clone(),
            );
            let report = probe.probe();
            assert!(matches!(report.status, AgentStatus::Connected { .. }));
            let seen = observation.get();
            assert!(seen.mullion_running);
            assert!(matches!(seen.report, Some(Ok(StatusReport::Known(_)))));

            // An unknown schema: "update Mullion".
            std::fs::write(
                &host,
                format!(
                    "cat <<'EOF'\n{}\nEOF\n",
                    README_STATUS.replace("\"schemaVersion\": 1", "\"schemaVersion\": 9")
                ),
            )
            .unwrap();
            let report = probe.probe();
            assert_eq!(report.status, AgentStatus::UpdateMullion);
            assert_eq!(report.version.as_deref(), Some("1.2.3"));

            // An install from before mullion-host: falls back to /ready.
            std::fs::write(
                home.join("install.json"),
                r#"{"role":"agent","version":"0.3.0"}"#,
            )
            .unwrap();
            assert_eq!(
                probe.probe().status,
                AgentStatus::Stopped {
                    added_to_server: false
                }
            );
            std::fs::remove_file(home.join("install.json")).unwrap();
            assert_eq!(probe.probe().status, AgentStatus::NotInstalled);
            assert_eq!(observation.get(), Observation::default());
            let _ = std::fs::remove_dir_all(home);
        }
    }

    struct Sequence {
        calls: AtomicUsize,
    }

    impl AgentProbe for Sequence {
        fn probe(&self) -> AgentReport {
            AgentReport::bare(match self.calls.fetch_add(1, Ordering::SeqCst) {
                0 | 1 => AgentStatus::NotDetected,
                _ => AgentStatus::Running { sessions: 1 },
            })
        }
    }

    #[test]
    fn the_loop_reports_only_changes_and_stops_on_shutdown() {
        let probe = Arc::new(Sequence {
            calls: AtomicUsize::new(0),
        });
        let shutdown = Arc::new(AtomicBool::new(false));
        let changes = Arc::new(Mutex::new(Vec::new()));
        let worker = {
            let (probe, shutdown, changes) = (probe.clone(), shutdown.clone(), changes.clone());
            thread::spawn(move || {
                run_probe_loop(
                    probe.as_ref(),
                    &shutdown,
                    &AtomicBool::new(false),
                    &AtomicU8::new(0),
                    Duration::from_millis(10),
                    |report| changes.lock().unwrap().push(report.status.clone()),
                )
            })
        };
        let started = Instant::now();
        while probe.calls.load(Ordering::SeqCst) < 4 {
            assert!(started.elapsed() < Duration::from_secs(5));
            thread::sleep(Duration::from_millis(5));
        }
        shutdown.store(true, Ordering::SeqCst);
        worker.join().unwrap();
        assert_eq!(
            *changes.lock().unwrap(),
            [
                AgentStatus::NotDetected,
                AgentStatus::Running { sessions: 1 }
            ]
        );
        let calls = probe.calls.load(Ordering::SeqCst);
        thread::sleep(Duration::from_millis(50));
        assert_eq!(probe.calls.load(Ordering::SeqCst), calls);
    }

    #[test]
    fn shutdown_interrupts_a_long_interval_promptly() {
        let probe = Sequence {
            calls: AtomicUsize::new(0),
        };
        let shutdown = Arc::new(AtomicBool::new(false));
        let flag = shutdown.clone();
        let stopper = thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            flag.store(true, Ordering::SeqCst);
        });
        let started = Instant::now();
        run_probe_loop(
            &probe,
            &shutdown,
            &AtomicBool::new(false),
            &AtomicU8::new(0),
            Duration::from_secs(60),
            |_| {},
        );
        assert!(started.elapsed() < Duration::from_secs(1));
        stopper.join().unwrap();
    }

    #[test]
    fn a_burst_probes_quickly_then_returns_to_the_interval() {
        let probe = Arc::new(Sequence {
            calls: AtomicUsize::new(0),
        });
        let shutdown = Arc::new(AtomicBool::new(false));
        let burst = Arc::new(AtomicU8::new(3));
        let worker = {
            let (probe, shutdown, burst) = (probe.clone(), shutdown.clone(), burst.clone());
            thread::spawn(move || {
                // BURST_INTERVAL is 2 s; an hour-long interval shows the
                // burst is what paces these probes.
                run_probe_loop(
                    probe.as_ref(),
                    &shutdown,
                    &AtomicBool::new(false),
                    &burst,
                    Duration::from_secs(3600),
                    |_| {},
                )
            })
        };
        let started = Instant::now();
        while probe.calls.load(Ordering::SeqCst) < 3 {
            assert!(started.elapsed() < Duration::from_secs(10));
            thread::sleep(Duration::from_millis(20));
        }
        // Three probes in three bursts' time, then the long interval.
        while burst.load(Ordering::SeqCst) > 0 {
            assert!(started.elapsed() < Duration::from_secs(10));
            thread::sleep(Duration::from_millis(20));
        }
        thread::sleep(Duration::from_millis(2500));
        assert_eq!(probe.calls.load(Ordering::SeqCst), 4);
        shutdown.store(true, Ordering::SeqCst);
        worker.join().unwrap();
    }

    #[test]
    fn a_nudge_probes_again_at_once() {
        let probe = Arc::new(Sequence {
            calls: AtomicUsize::new(0),
        });
        let shutdown = Arc::new(AtomicBool::new(false));
        let nudge = Arc::new(AtomicBool::new(false));
        let worker = {
            let (probe, shutdown, nudge) = (probe.clone(), shutdown.clone(), nudge.clone());
            thread::spawn(move || {
                run_probe_loop(
                    probe.as_ref(),
                    &shutdown,
                    &nudge,
                    &AtomicU8::new(0),
                    Duration::from_secs(60),
                    |_| {},
                )
            })
        };
        let started = Instant::now();
        while probe.calls.load(Ordering::SeqCst) < 1 {
            assert!(started.elapsed() < Duration::from_secs(5));
            thread::sleep(Duration::from_millis(5));
        }
        nudge.store(true, Ordering::SeqCst);
        while probe.calls.load(Ordering::SeqCst) < 2 {
            assert!(started.elapsed() < Duration::from_secs(5));
            thread::sleep(Duration::from_millis(5));
        }
        shutdown.store(true, Ordering::SeqCst);
        worker.join().unwrap();
    }
}

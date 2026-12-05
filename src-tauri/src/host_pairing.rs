//! The pending "add this computer to Mullion" request a `mullion://pair` link
//! (or the paste fallback) creates.
//!
//! Nothing happens on link open: any web page can fire
//! `mullion://pair?url=https://evil…`, so the only defence is the confirm
//! screen naming the exact server origin. The code stays in Rust memory only —
//! never in a log line, the serialized view, an event or an error — until it is
//! confirmed (handed to [`AgentTooling`]), cancelled, replaced or expires.
//!
//! Every delivery path (macOS `RunEvent::Opened`, cold-start argv, the
//! single-instance callback, the window's paste form) funnels into
//! [`HostPairing::ingest`]; all transitions happen under one mutex, and each
//! is emitted (as `host-pairing`) while that mutex is still held so the
//! webview sees them in order.

use crate::agent_tooling::{
    AgentTooling, ExistingPairing, Paired, Preflight, ToolingError, ToolingStep,
};
use crate::pairing_link::{self, PairingLink};
use chrono::{DateTime, Utc};
use serde::Serialize;
use std::{
    net::IpAddr,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use url::{Host, Url};

/// A received code is dropped this long after it arrived.
pub const PAIRING_TTL: Duration = Duration::from_secs(10 * 60);
/// How often the expiry timer re-checks a pending request.
const TIMER_TICK: Duration = Duration::from_secs(1);

pub const VIEW_EVENT: &str = "host-pairing";
pub const PROGRESS_EVENT: &str = "host-pairing-progress";

const MALFORMED_LINK: &str = "That isn't a valid Mullion pairing link. Copy the link again from Mullion (Settings → Hosts → Add host).";
const MALFORMED_PARTS: &str = "Check the server URL and the code, then try again. The code is the 64-character value shown in Mullion.";
const BUSY: &str =
    "Mullion Helper is already adding this computer to Mullion. Finish or cancel the current pairing first.";
const REDEEMING: &str = "Wait for the current step to finish first.";
const NOTHING_TO_CONFIRM: &str = "There's nothing waiting to be confirmed.";
const CHANGED: &str = "The request changed. Review it again.";
const CONFIRM_REPLACE: &str =
    "This computer is already added to a Mullion server. Confirm replacing it to continue.";
const ALREADY_PAIRED: &str = "Mullion says this computer is already added to a Mullion server. Confirm replacing it to continue.";

/// Both clocks, read together. `Instant` alone isn't enough: on macOS it
/// stops while the machine sleeps, so a link left pending overnight would
/// otherwise outlive its TTL. Pure helpers take this so tests can inject it.
#[derive(Clone, Copy, Debug)]
pub struct Now {
    pub instant: Instant,
    pub wall: DateTime<Utc>,
}

impl Now {
    pub fn current() -> Self {
        Self {
            instant: Instant::now(),
            wall: Utc::now(),
        }
    }
}

/// What the webview sees. Never carries the code or the raw link.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum HostPairingView {
    Idle,
    Pending {
        /// Identifies this request. Confirm must echo it, so a link that
        /// arrives between rendering and the click can't be confirmed blind.
        generation: u64,
        server_origin: String,
        expires_at: DateTime<Utc>,
        /// Plain `http://` to anything but this computer.
        insecure_transport: bool,
        /// Replacing a `paired` one needs a second, explicit confirmation.
        existing_pairing: ExistingPairing,
        /// Set when the local tooling can't add this computer.
        #[serde(skip_serializing_if = "Option::is_none")]
        blocked: Option<String>,
        /// Set when confirming downloads and installs Mullion here first.
        #[serde(skip_serializing_if = "Option::is_none")]
        installs_into: Option<String>,
        /// Set when the last confirm failed.
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    Redeeming {
        server_origin: String,
        expires_at: DateTime<Utc>,
    },
    Expired {
        server_origin: String,
    },
    /// It worked. Dismissing (cancel) returns to `Idle`; a new link replaces
    /// it.
    Done {
        server_origin: String,
        /// It worked, but something after it didn't.
        #[serde(skip_serializing_if = "Option::is_none")]
        warning: Option<String>,
    },
}

pub enum PairingEvent {
    View(HostPairingView),
    Progress(ToolingStep),
}

struct Pending {
    link: PairingLink,
    received: Instant,
    expires_at: DateTime<Utc>,
    preflight: Preflight,
    error: Option<String>,
}

enum Phase {
    Idle,
    Pending(Pending),
    /// The link itself is owned by the in-flight `confirm` call.
    Redeeming {
        origin: String,
        received: Instant,
        expires_at: DateTime<Utc>,
        preflight: Preflight,
    },
    Expired {
        origin: String,
    },
    Done {
        origin: String,
        warning: Option<String>,
    },
}

fn is_expired(received: Instant, expires_at: DateTime<Utc>, now: Now) -> bool {
    now.instant.saturating_duration_since(received) >= PAIRING_TTL || now.wall >= expires_at
}

/// Why an ingest was refused. The message is safe to show: it never contains
/// the input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IngestError {
    Malformed,
    Busy,
}

enum Confirm {
    /// `replace`: pass `--force`. Only ever set for a request Rust itself
    /// showed as already paired, after the user's second confirmation.
    Redeem {
        link: PairingLink,
        replace: bool,
    },
    AlreadyExpired,
}

/// The pure state machine. Every method takes `now` and re-checks expiry
/// first.
pub(crate) struct Core {
    phase: Phase,
    /// Bumped once per accepted link, so a timer armed for an older link
    /// is a no-op.
    generation: u64,
}

impl Default for Core {
    fn default() -> Self {
        Self {
            phase: Phase::Idle,
            generation: 0,
        }
    }
}

impl Core {
    /// Lazily applies expiry. Returns whether the phase changed.
    fn refresh(&mut self, now: Now) -> bool {
        if let Phase::Pending(pending) = &self.phase {
            if is_expired(pending.received, pending.expires_at, now) {
                self.phase = Phase::Expired {
                    origin: pending.link.origin.clone(),
                };
                return true;
            }
        }
        false
    }

    fn view(&self) -> HostPairingView {
        match &self.phase {
            Phase::Idle => HostPairingView::Idle,
            Phase::Pending(pending) => HostPairingView::Pending {
                generation: self.generation,
                server_origin: pending.link.origin.clone(),
                expires_at: pending.expires_at,
                insecure_transport: insecure_transport(&pending.link.origin),
                existing_pairing: pending.preflight.existing.clone(),
                blocked: pending.preflight.blocked.clone(),
                installs_into: pending.preflight.installs_into.clone(),
                error: pending.error.clone(),
            },
            Phase::Redeeming {
                origin, expires_at, ..
            } => HostPairingView::Redeeming {
                server_origin: origin.clone(),
                expires_at: *expires_at,
            },
            Phase::Expired { origin } => HostPairingView::Expired {
                server_origin: origin.clone(),
            },
            Phase::Done { origin, warning } => HostPairingView::Done {
                server_origin: origin.clone(),
                warning: warning.clone(),
            },
        }
    }

    fn ingest(
        &mut self,
        link: Option<PairingLink>,
        preflight: Preflight,
        now: Now,
    ) -> Result<u64, IngestError> {
        self.refresh(now);
        if matches!(self.phase, Phase::Redeeming { .. }) {
            return Err(IngestError::Busy);
        }
        let link = link.ok_or(IngestError::Malformed)?;
        self.generation = self.generation.wrapping_add(1);
        self.phase = Phase::Pending(Pending {
            link,
            received: now.instant,
            expires_at: now.wall
                + chrono::Duration::from_std(PAIRING_TTL).expect("TTL fits in chrono"),
            preflight,
            error: None,
        });
        Ok(self.generation)
    }

    fn cancel(&mut self, now: Now) -> Result<(), &'static str> {
        self.refresh(now);
        match self.phase {
            Phase::Redeeming { .. } => Err(REDEEMING),
            _ => {
                self.phase = Phase::Idle;
                Ok(())
            }
        }
    }

    /// `seen` is the generation of the request the user confirmed;
    /// `replace_existing` is their explicit second confirmation for a
    /// computer that is already paired.
    fn begin_confirm(
        &mut self,
        seen: u64,
        replace_existing: bool,
        now: Now,
    ) -> Result<Confirm, &'static str> {
        self.refresh(now);
        if let Phase::Pending(pending) = &self.phase {
            if seen != self.generation {
                return Err(CHANGED);
            }
            if !replace_existing
                && matches!(pending.preflight.existing, ExistingPairing::Paired { .. })
            {
                return Err(CONFIRM_REPLACE);
            }
        }
        match std::mem::replace(&mut self.phase, Phase::Idle) {
            Phase::Pending(pending) => {
                let replace = replace_existing
                    && matches!(pending.preflight.existing, ExistingPairing::Paired { .. });
                self.phase = Phase::Redeeming {
                    origin: pending.link.origin.clone(),
                    received: pending.received,
                    expires_at: pending.expires_at,
                    preflight: pending.preflight,
                };
                Ok(Confirm::Redeem {
                    link: pending.link,
                    replace,
                })
            }
            expired @ Phase::Expired { .. } => {
                self.phase = expired;
                Ok(Confirm::AlreadyExpired)
            }
            other => {
                let error = if matches!(other, Phase::Redeeming { .. }) {
                    REDEEMING
                } else {
                    NOTHING_TO_CONFIRM
                };
                self.phase = other;
                Err(error)
            }
        }
    }

    /// `fresh` is the tooling's preflight read after it ran: an install may
    /// have appeared, so "will install" and "blocked" are re-read rather than
    /// kept from before.
    fn finish_confirm(
        &mut self,
        link: PairingLink,
        result: Result<Paired, ToolingError>,
        fresh: Preflight,
        now: Now,
    ) {
        let Phase::Redeeming {
            received,
            expires_at,
            preflight: before,
            ..
        } = std::mem::replace(&mut self.phase, Phase::Idle)
        else {
            // Unreachable: nothing else leaves Redeeming. Drop the code.
            return;
        };
        let mut preflight = fresh;
        // A pairing known from before (or from an exit 4) isn't forgotten
        // just because the probe hasn't caught up.
        if matches!(before.existing, ExistingPairing::Paired { .. })
            && !matches!(preflight.existing, ExistingPairing::Paired { .. })
        {
            preflight.existing = before.existing;
        }
        let error = match result {
            Ok(Paired { warning }) => {
                // The code is spent: drop it with the link.
                self.phase = Phase::Done {
                    origin: link.origin,
                    warning,
                };
                return;
            }
            Err(ToolingError::NotAvailable { reason }) => {
                preflight.blocked = Some(reason);
                None
            }
            Err(ToolingError::AlreadyPaired) => {
                if !matches!(preflight.existing, ExistingPairing::Paired { .. }) {
                    preflight.existing = ExistingPairing::Paired {
                        primary_origin: None,
                    };
                }
                Some(ALREADY_PAIRED.to_owned())
            }
            Err(ToolingError::Failed { message, .. }) => Some(message),
        };
        self.phase = Phase::Pending(Pending {
            link,
            received,
            expires_at,
            preflight,
            error,
        });
        self.refresh(now);
    }

    /// The expiry timer's tick: `None` stops the timer (stale generation, or
    /// nothing left to expire), `Some(false)` keeps it running, `Some(true)`
    /// means it just expired the request.
    fn on_timer(&mut self, generation: u64, now: Now) -> Option<bool> {
        if self.generation != generation {
            return None;
        }
        match self.phase {
            // `Some(true)`: it just expired; the caller emits and stops.
            Phase::Pending(_) => Some(self.refresh(now)),
            // Confirm owns the link; keep watching in case it comes back.
            Phase::Redeeming { .. } => Some(false),
            Phase::Idle | Phase::Expired { .. } | Phase::Done { .. } => None,
        }
    }
}

/// Plain http to anything but this computer.
fn insecure_transport(origin: &str) -> bool {
    let Ok(url) = Url::parse(origin) else {
        return true;
    };
    if url.scheme() != "http" {
        return false;
    }
    let loopback = match url.host() {
        Some(Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        Some(Host::Ipv4(ip)) => IpAddr::V4(ip).is_loopback(),
        Some(Host::Ipv6(ip)) => IpAddr::V6(ip).is_loopback(),
        None => false,
    };
    !loopback
}

type Emit = Arc<dyn Fn(PairingEvent) + Send + Sync>;

struct Shared {
    core: Mutex<Core>,
    tooling: Arc<dyn AgentTooling>,
    emit: Emit,
    arm_timers: bool,
}

#[derive(Clone)]
pub struct HostPairing(Arc<Shared>);

impl HostPairing {
    pub fn new(tooling: Arc<dyn AgentTooling>, emit: Emit) -> Self {
        Self::with_timers(tooling, emit, true)
    }

    fn with_timers(tooling: Arc<dyn AgentTooling>, emit: Emit, arm_timers: bool) -> Self {
        Self(Arc::new(Shared {
            core: Mutex::new(Core::default()),
            tooling,
            emit,
            arm_timers,
        }))
    }

    /// Logs what the wired tooling reports. Called from setup, once the log
    /// plugin exists.
    pub fn log_tooling_availability(&self) {
        let preflight = self.0.tooling.preflight();
        log::info!(
            "agent tooling: blocked={}, installs={}",
            preflight.blocked.is_some(),
            preflight.installs_into.is_some()
        );
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Core> {
        self.0.core.lock().expect("host pairing mutex poisoned")
    }

    fn publish(&self, core: &Core) -> HostPairingView {
        let view = core.view();
        (self.0.emit)(PairingEvent::View(view.clone()));
        view
    }

    /// The current view, applying any due expiry first.
    pub fn view(&self) -> HostPairingView {
        self.view_at(Now::current())
    }

    fn view_at(&self, now: Now) -> HostPairingView {
        let mut core = self.lock();
        if core.refresh(now) {
            self.publish(&core)
        } else {
            core.view()
        }
    }

    /// Takes a raw `mullion://pair?...` link from any delivery path.
    pub fn ingest(&self, link: &str) -> Result<HostPairingView, String> {
        self.accept(pairing_link::parse_pairing_link(link), MALFORMED_LINK)
    }

    /// The paste fallback's two fields.
    pub fn ingest_parts(&self, server_url: &str, code: &str) -> Result<HostPairingView, String> {
        self.accept(
            pairing_link::parse_pairing_parts(server_url, code),
            MALFORMED_PARTS,
        )
    }

    fn accept(
        &self,
        link: Option<PairingLink>,
        malformed: &str,
    ) -> Result<HostPairingView, String> {
        self.accept_at(link, malformed, Now::current())
    }

    fn accept_at(
        &self,
        link: Option<PairingLink>,
        malformed: &str,
        now: Now,
    ) -> Result<HostPairingView, String> {
        let origin = link.as_ref().map(|link| link.origin.clone());
        // Before the lock: it reads a file (never runs a program).
        let preflight = self.0.tooling.preflight();
        let mut core = self.lock();
        let changed = core.refresh(now);
        match core.ingest(link, preflight, now) {
            Ok(generation) => {
                log::info!(
                    "host pairing link received for {}",
                    origin.unwrap_or_default()
                );
                let view = self.publish(&core);
                drop(core);
                self.arm_timer(generation);
                Ok(view)
            }
            Err(error) => {
                if changed {
                    self.publish(&core);
                }
                Err(match error {
                    IngestError::Malformed => {
                        log::info!("host pairing link rejected (malformed)");
                        malformed.to_owned()
                    }
                    IngestError::Busy => {
                        log::info!("host pairing link refused: a confirm is in progress");
                        BUSY.to_owned()
                    }
                })
            }
        }
    }

    pub fn cancel(&self) -> Result<HostPairingView, String> {
        let mut core = self.lock();
        core.cancel(Now::current()).map_err(str::to_owned)?;
        Ok(self.publish(&core))
    }

    /// Hands the pending code to the tooling. Blocking: call it off the main
    /// thread. The lock is not held while the tooling runs.
    /// `replace_existing` is the user's explicit second confirmation for a
    /// computer that is already added to a server.
    pub fn confirm(
        &self,
        generation: u64,
        replace_existing: bool,
    ) -> Result<HostPairingView, String> {
        let (link, replace) = {
            let mut core = self.lock();
            match core.begin_confirm(generation, replace_existing, Now::current()) {
                Ok(Confirm::Redeem { link, replace }) => {
                    self.publish(&core);
                    (link, replace)
                }
                Ok(Confirm::AlreadyExpired) => return Ok(self.publish(&core)),
                Err(error) => {
                    // begin_confirm may have just expired a Pending phase.
                    self.publish(&core);
                    return Err(error.to_owned());
                }
            }
        };
        log::info!("adding this computer to Mullion at {}", link.origin);
        let emit = Arc::clone(&self.0.emit);
        let result = self
            .0
            .tooling
            .pair(&link.origin, &link.code, replace, &mut |step| {
                emit(PairingEvent::Progress(step))
            });
        match &result {
            Ok(Paired { warning: None }) => {
                log::info!("added this computer to Mullion at {}", link.origin)
            }
            Ok(Paired { warning: Some(_) }) => log::warn!(
                "added this computer to Mullion at {}, but a later step failed",
                link.origin
            ),
            Err(ToolingError::AlreadyPaired) => {
                log::info!("this computer is already added to a Mullion server")
            }
            Err(ToolingError::NotAvailable { .. }) => {
                log::info!("adding this computer to Mullion is not available here")
            }
            Err(ToolingError::Failed { exit_code, .. }) => {
                log::warn!("adding this computer to Mullion failed (exit code {exit_code:?})")
            }
        }
        let fresh = self.0.tooling.preflight();
        let mut core = self.lock();
        core.finish_confirm(link, result, fresh, Now::current());
        Ok(self.publish(&core))
    }

    fn arm_timer(&self, generation: u64) {
        if !self.0.arm_timers {
            return;
        }
        let pairing = self.clone();
        std::thread::spawn(move || loop {
            std::thread::sleep(TIMER_TICK);
            let mut core = pairing.lock();
            match core.on_timer(generation, Now::current()) {
                None => return,
                Some(true) => {
                    log::info!("host pairing link expired");
                    pairing.publish(&core);
                    return;
                }
                Some(false) => {}
            }
        });
    }
}

/// Keeps only the `mullion:` links from a process's argv (case-insensitive
/// scheme), skipping the executable path and flags like `--background`.
/// Never log what this is given.
pub fn pairing_urls_from_args<I>(args: I) -> Vec<String>
where
    I: IntoIterator<Item = String>,
{
    args.into_iter()
        .skip(1)
        .filter(|argument| crate::link_delivery::is_pairing_link(argument))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_tooling::StepStatus;
    use crate::pairing_link::tests::{link_for, CODE};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct FakeTooling {
        calls: AtomicUsize,
        result: Mutex<Result<Paired, ToolingError>>,
        preflight: Mutex<Preflight>,
        replace: Mutex<Vec<bool>>,
    }

    impl FakeTooling {
        fn returning(result: Result<Paired, ToolingError>) -> Arc<Self> {
            Arc::new(Self {
                calls: AtomicUsize::new(0),
                result: Mutex::new(result),
                preflight: Mutex::new(unknown()),
                replace: Mutex::new(Vec::new()),
            })
        }
    }

    impl AgentTooling for FakeTooling {
        fn preflight(&self) -> Preflight {
            self.preflight.lock().unwrap().clone()
        }

        fn pair(
            &self,
            origin: &str,
            code: &pairing_link::PairingCode,
            replace_existing: bool,
            progress: &mut dyn FnMut(ToolingStep),
        ) -> Result<Paired, ToolingError> {
            assert_eq!(code.expose(), CODE);
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.replace.lock().unwrap().push(replace_existing);
            progress(ToolingStep {
                step: "pair".into(),
                status: StepStatus::Start,
                detail: Some(origin.into()),
            });
            self.result.lock().unwrap().clone()
        }
    }

    struct Harness {
        pairing: HostPairing,
        tooling: Arc<FakeTooling>,
        events: Arc<Mutex<Vec<String>>>,
    }

    fn harness(result: Result<Paired, ToolingError>) -> Harness {
        let tooling = FakeTooling::returning(result);
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&events);
        let pairing = HostPairing::with_timers(
            tooling.clone(),
            Arc::new(move |event| {
                let json = match event {
                    PairingEvent::View(view) => serde_json::to_string(&view).unwrap(),
                    PairingEvent::Progress(step) => serde_json::to_string(&step).unwrap(),
                };
                sink.lock().unwrap().push(json);
            }),
            false,
        );
        Harness {
            pairing,
            tooling,
            events,
        }
    }

    impl Harness {
        fn assert_code_never_leaked(&self) {
            for event in self.events.lock().unwrap().iter() {
                assert!(!event.contains(CODE), "{event}");
                assert!(!event.contains("\"code\""), "{event}");
            }
        }
    }

    fn json(view: &HostPairingView) -> serde_json::Value {
        let value = serde_json::to_value(view).unwrap();
        let text = value.to_string();
        assert!(!text.contains(CODE), "{text}");
        assert!(!text.contains("\"code\""), "{text}");
        value
    }

    fn now() -> Now {
        Now::current()
    }

    fn unknown() -> Preflight {
        Preflight {
            blocked: None,
            installs_into: None,
            existing: ExistingPairing::Unknown,
        }
    }

    fn done(origin: &str) -> HostPairingView {
        HostPairingView::Done {
            server_origin: origin.into(),
            warning: None,
        }
    }

    #[test]
    fn malformed_links_stay_idle_and_the_error_never_echoes_the_input() {
        let h = harness(Ok(Paired::default()));
        let input = format!("{}&extra=1", link_for("https://x.test"));
        let error = h.pairing.ingest(&input).unwrap_err();
        assert!(!error.contains(CODE));
        assert!(!error.contains("x.test"));
        assert_eq!(h.pairing.view(), HostPairingView::Idle);
        let error = h.pairing.ingest_parts("ftp://x.test", CODE).unwrap_err();
        assert!(!error.contains(CODE));
        assert_eq!(h.pairing.view(), HostPairingView::Idle);
        assert!(h.events.lock().unwrap().is_empty());
    }

    #[test]
    fn a_valid_link_is_pending_and_its_view_never_contains_the_code() {
        let h = harness(Ok(Paired::default()));
        let view = h
            .pairing
            .ingest(&link_for("https://m.example.com/x"))
            .unwrap();
        let value = json(&view);
        assert_eq!(value["state"], "pending");
        assert_eq!(value["server_origin"], "https://m.example.com");
        assert_eq!(value["insecure_transport"], false);
        assert_eq!(value["existing_pairing"]["state"], "unknown");
        assert!(value.get("blocked").is_none());
        h.assert_code_never_leaked();
        assert_eq!(h.events.lock().unwrap().len(), 1);
        let debug = format!("{:?}", h.pairing.view());
        assert!(!debug.contains(CODE));
    }

    #[test]
    fn insecure_transport_flags_plain_http_except_loopback() {
        assert!(insecure_transport("http://10.0.0.5:3000"));
        assert!(insecure_transport("http://mullion.lan"));
        assert!(!insecure_transport("https://mullion.lan"));
        assert!(!insecure_transport("http://localhost:3000"));
        assert!(!insecure_transport("http://127.0.0.1:3000"));
        assert!(!insecure_transport("http://[::1]:3000"));
    }

    #[test]
    fn a_second_link_replaces_the_first() {
        let h = harness(Ok(Paired::default()));
        h.pairing.ingest(&link_for("https://a.test")).unwrap();
        let view = h.pairing.ingest_parts("https://b.test", CODE).unwrap();
        assert_eq!(json(&view)["server_origin"], "https://b.test");
    }

    #[test]
    fn confirm_applies_only_to_the_request_the_user_saw() {
        let h = harness(Ok(Paired::default()));
        let seen = h.pairing.ingest(&link_for("https://a.test")).unwrap();
        let HostPairingView::Pending { generation, .. } = seen else {
            panic!("{seen:?}");
        };
        // Another link lands between rendering and the click.
        let replaced = h.pairing.ingest(&link_for("https://b.test")).unwrap();
        assert_eq!(h.pairing.confirm(generation, false).unwrap_err(), CHANGED);
        assert_eq!(h.tooling.calls.load(Ordering::SeqCst), 0);
        assert_eq!(h.pairing.view(), replaced);
        let HostPairingView::Pending { generation, .. } = replaced else {
            panic!("{replaced:?}");
        };
        assert_eq!(
            h.pairing.confirm(generation, false).unwrap(),
            done("https://b.test")
        );
        assert_eq!(h.tooling.calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn cancel_returns_to_idle() {
        let h = harness(Ok(Paired::default()));
        h.pairing.ingest(&link_for("https://a.test")).unwrap();
        assert_eq!(h.pairing.cancel().unwrap(), HostPairingView::Idle);
        assert!(h.pairing.confirm(1, false).is_err());
        assert_eq!(h.tooling.calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_link_during_redeeming_is_refused_and_so_are_cancel_and_confirm() {
        let mut core = Core::default();
        let start = now();
        core.ingest(
            pairing_link::parse_pairing_link(&link_for("https://a.test")),
            unknown(),
            start,
        )
        .unwrap();
        let Ok(Confirm::Redeem { link, .. }) = core.begin_confirm(1, false, start) else {
            panic!("expected to redeem");
        };
        assert_eq!(
            core.ingest(
                pairing_link::parse_pairing_link(&link_for("https://b.test")),
                unknown(),
                start,
            ),
            Err(IngestError::Busy)
        );
        assert_eq!(core.cancel(start), Err(REDEEMING));
        assert!(matches!(
            core.begin_confirm(1, false, start),
            Err(REDEEMING)
        ));
        assert!(matches!(core.view(), HostPairingView::Redeeming { .. }));
        core.finish_confirm(link, Ok(Paired::default()), unknown(), start);
        assert_eq!(core.view(), done("https://a.test"));
    }

    #[test]
    fn expires_by_monotonic_time() {
        let mut core = Core::default();
        let start = now();
        core.ingest(
            pairing_link::parse_pairing_link(&link_for("https://a.test")),
            unknown(),
            start,
        )
        .unwrap();
        let later = Now {
            instant: start.instant + PAIRING_TTL,
            wall: start.wall,
        };
        assert!(core.refresh(later));
        assert_eq!(
            core.view(),
            HostPairingView::Expired {
                server_origin: "https://a.test".into()
            }
        );
    }

    #[test]
    fn expires_by_wall_clock_even_if_the_monotonic_clock_stood_still() {
        let mut core = Core::default();
        let start = now();
        core.ingest(
            pairing_link::parse_pairing_link(&link_for("https://a.test")),
            unknown(),
            start,
        )
        .unwrap();
        let almost = Now {
            instant: start.instant,
            wall: start.wall + chrono::Duration::seconds(599),
        };
        assert!(!core.refresh(almost));
        let slept = Now {
            instant: start.instant,
            wall: start.wall + chrono::Duration::seconds(600),
        };
        assert!(core.refresh(slept));
        assert!(matches!(core.view(), HostPairingView::Expired { .. }));
    }

    #[test]
    fn confirm_after_expiry_reports_expired_without_calling_tooling() {
        let mut core = Core::default();
        let start = now();
        core.ingest(
            pairing_link::parse_pairing_link(&link_for("https://a.test")),
            unknown(),
            start,
        )
        .unwrap();
        let later = Now {
            instant: start.instant + PAIRING_TTL,
            wall: start.wall,
        };
        assert!(matches!(
            core.begin_confirm(1, false, later),
            Ok(Confirm::AlreadyExpired)
        ));
        assert!(matches!(core.view(), HostPairingView::Expired { .. }));

        // And through the wrapper, which must not reach the tooling.
        let h = harness(Ok(Paired::default()));
        h.pairing
            .accept_at(
                pairing_link::parse_pairing_link(&link_for("https://a.test")),
                MALFORMED_LINK,
                Now {
                    instant: start.instant,
                    wall: start.wall - chrono::Duration::seconds(601),
                },
            )
            .unwrap();
        let view = h.pairing.confirm(1, false).unwrap();
        assert!(matches!(view, HostPairingView::Expired { .. }));
        assert_eq!(h.tooling.calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn not_available_returns_to_pending_with_blocked_set() {
        let h = harness(Err(ToolingError::NotAvailable {
            reason: "not installed".into(),
        }));
        h.pairing.ingest(&link_for("http://10.0.0.5:3000")).unwrap();
        let view = h.pairing.confirm(1, false).unwrap();
        let value = json(&view);
        assert_eq!(value["state"], "pending");
        assert_eq!(value["blocked"], "not installed");
        assert_eq!(value["insecure_transport"], true);
        assert_eq!(h.tooling.calls.load(Ordering::SeqCst), 1);
        let events = h.events.lock().unwrap().clone();
        let states: Vec<_> = events
            .iter()
            .map(|event| serde_json::from_str::<serde_json::Value>(event).unwrap())
            .map(|value| {
                value["state"]
                    .as_str()
                    .or(value["step"].as_str())
                    .unwrap()
                    .to_owned()
            })
            .collect();
        assert_eq!(states, ["pending", "redeeming", "pair", "pending"]);
        h.assert_code_never_leaked();
        // Still confirmable once the tooling becomes available.
        *h.tooling.result.lock().unwrap() = Ok(Paired::default());
        assert_eq!(
            h.pairing.confirm(1, false).unwrap(),
            done("http://10.0.0.5:3000")
        );
    }

    #[test]
    fn a_tooling_failure_returns_to_pending_with_the_message() {
        let h = harness(Err(ToolingError::Failed {
            exit_code: Some(3),
            message: "server refused the code".into(),
        }));
        h.pairing.ingest(&link_for("https://a.test")).unwrap();
        let value = json(&h.pairing.confirm(1, false).unwrap());
        assert_eq!(value["state"], "pending");
        assert_eq!(value["error"], "server refused the code");
        h.assert_code_never_leaked();
    }

    #[test]
    fn ok_shows_done_and_dismiss_returns_to_idle() {
        let h = harness(Ok(Paired::default()));
        h.pairing.ingest(&link_for("https://a.test")).unwrap();
        let view = h.pairing.confirm(1, false).unwrap();
        assert_eq!(view, done("https://a.test"));
        let value = json(&view);
        assert_eq!(value["state"], "done");
        assert_eq!(value["server_origin"], "https://a.test");
        assert!(value.get("warning").is_none());
        assert_eq!(h.tooling.calls.load(Ordering::SeqCst), 1);
        // The code is spent: confirming again does nothing.
        assert_eq!(h.pairing.confirm(1, false).unwrap_err(), NOTHING_TO_CONFIRM);
        assert_eq!(h.pairing.cancel().unwrap(), HostPairingView::Idle);
        h.assert_code_never_leaked();
    }

    #[test]
    fn a_new_link_replaces_done() {
        let h = harness(Ok(Paired {
            warning: Some("restart Mullion".into()),
        }));
        h.pairing.ingest(&link_for("https://a.test")).unwrap();
        let value = json(&h.pairing.confirm(1, false).unwrap());
        assert_eq!(value["state"], "done");
        assert_eq!(value["warning"], "restart Mullion");
        let view = h.pairing.ingest(&link_for("https://b.test")).unwrap();
        assert!(matches!(
            view,
            HostPairingView::Pending { ref server_origin, .. } if server_origin == "https://b.test"
        ));
    }

    #[test]
    fn replacing_an_existing_pairing_needs_a_second_confirmation() {
        let h = harness(Ok(Paired::default()));
        *h.tooling.preflight.lock().unwrap() = Preflight {
            blocked: None,
            installs_into: None,
            existing: ExistingPairing::Paired {
                primary_origin: Some("https://old.test".into()),
            },
        };
        let view = h.pairing.ingest(&link_for("https://a.test")).unwrap();
        let value = json(&view);
        assert_eq!(value["existing_pairing"]["state"], "paired");
        assert_eq!(
            value["existing_pairing"]["primary_origin"],
            "https://old.test"
        );
        assert_eq!(h.pairing.confirm(1, false).unwrap_err(), CONFIRM_REPLACE);
        assert_eq!(h.tooling.calls.load(Ordering::SeqCst), 0);
        assert!(matches!(h.pairing.view(), HostPairingView::Pending { .. }));
        assert_eq!(h.pairing.confirm(1, true).unwrap(), done("https://a.test"));
        assert_eq!(*h.tooling.replace.lock().unwrap(), [true]);
    }

    #[test]
    fn replace_is_ignored_for_a_request_not_shown_as_paired() {
        let h = harness(Ok(Paired::default()));
        h.pairing.ingest(&link_for("https://a.test")).unwrap();
        // A webview asking to replace on its own doesn't get --force.
        assert_eq!(h.pairing.confirm(1, true).unwrap(), done("https://a.test"));
        assert_eq!(*h.tooling.replace.lock().unwrap(), [false]);
    }

    #[test]
    fn the_preflight_is_read_again_after_an_attempt() {
        let h = harness(Err(ToolingError::Failed {
            exit_code: Some(6),
            message: "installed, but the code was refused".into(),
        }));
        *h.tooling.preflight.lock().unwrap() = Preflight {
            blocked: None,
            installs_into: Some("/Users/me/opt/mullion".into()),
            existing: ExistingPairing::None,
        };
        let value = json(&h.pairing.ingest(&link_for("https://a.test")).unwrap());
        assert_eq!(value["installs_into"], "/Users/me/opt/mullion");
        // The installer ran: Mullion is installed now.
        *h.tooling.preflight.lock().unwrap() = unknown();
        let value = json(&h.pairing.confirm(1, false).unwrap());
        assert_eq!(value["state"], "pending");
        assert!(value.get("installs_into").is_none());
        assert_eq!(value["error"], "installed, but the code was refused");
    }

    #[test]
    fn already_paired_from_the_tooling_asks_for_the_second_confirmation() {
        let h = harness(Err(ToolingError::AlreadyPaired));
        h.pairing.ingest(&link_for("https://a.test")).unwrap();
        let value = json(&h.pairing.confirm(1, false).unwrap());
        assert_eq!(value["state"], "pending");
        assert_eq!(value["existing_pairing"]["state"], "paired");
        assert_eq!(value["error"], ALREADY_PAIRED);
        // Now a plain confirm is refused before reaching the tooling.
        assert_eq!(h.pairing.confirm(1, false).unwrap_err(), CONFIRM_REPLACE);
        assert_eq!(h.tooling.calls.load(Ordering::SeqCst), 1);
        *h.tooling.result.lock().unwrap() = Ok(Paired::default());
        assert_eq!(h.pairing.confirm(1, true).unwrap(), done("https://a.test"));
        assert_eq!(*h.tooling.replace.lock().unwrap(), [false, true]);
    }

    /// A real `mullion-host` whose child never exits: confirm must come back
    /// within the (shortened) deadline and leave `Redeeming`.
    #[cfg(unix)]
    #[test]
    fn a_hung_tooling_child_is_killed_and_confirm_leaves_redeeming() {
        use crate::agent_tooling::HostCliTooling;
        use crate::mullion_install::HostCli;
        struct Shortened(HostCliTooling);
        impl AgentTooling for Shortened {
            fn preflight(&self) -> Preflight {
                unknown()
            }
            fn pair(
                &self,
                origin: &str,
                code: &pairing_link::PairingCode,
                replace_existing: bool,
                progress: &mut dyn FnMut(ToolingStep),
            ) -> Result<Paired, ToolingError> {
                self.0.pair_within(
                    origin,
                    code,
                    replace_existing,
                    Duration::from_millis(400),
                    progress,
                )
            }
        }
        let pairing = HostPairing::with_timers(
            Arc::new(Shortened(HostCliTooling::new(HostCli::new(vec![
                "sh".into(),
                "-c".into(),
                "cat >/dev/null; sleep 600".into(),
            ])))),
            Arc::new(|_| {}),
            false,
        );
        pairing.ingest(&link_for("https://a.test")).unwrap();
        let started = Instant::now();
        let view = pairing.confirm(1, false).unwrap();
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(matches!(
            view,
            HostPairingView::Pending { error: Some(ref error), .. } if error.contains("didn't finish")
        ));
        assert!(!matches!(pairing.view(), HostPairingView::Redeeming { .. }));
    }

    #[test]
    fn the_timer_expires_its_own_generation_and_ignores_stale_ones() {
        let mut core = Core::default();
        let start = now();
        let first = core
            .ingest(
                pairing_link::parse_pairing_link(&link_for("https://a.test")),
                unknown(),
                start,
            )
            .unwrap();
        let second = core
            .ingest(
                pairing_link::parse_pairing_link(&link_for("https://b.test")),
                unknown(),
                start,
            )
            .unwrap();
        let later = Now {
            instant: start.instant + PAIRING_TTL,
            wall: start.wall,
        };
        assert_eq!(core.on_timer(first, later), None);
        assert!(matches!(core.view(), HostPairingView::Pending { .. }));
        assert_eq!(core.on_timer(second, start), Some(false));
        assert_eq!(core.on_timer(second, later), Some(true));
        assert!(matches!(core.view(), HostPairingView::Expired { .. }));
        assert_eq!(core.on_timer(second, later), None);
    }

    #[test]
    fn the_timer_keeps_watching_through_redeeming() {
        let mut core = Core::default();
        let start = now();
        let generation = core
            .ingest(
                pairing_link::parse_pairing_link(&link_for("https://a.test")),
                unknown(),
                start,
            )
            .unwrap();
        let Ok(Confirm::Redeem { link, .. }) = core.begin_confirm(1, false, start) else {
            panic!("expected to redeem");
        };
        let later = Now {
            instant: start.instant + PAIRING_TTL,
            wall: start.wall,
        };
        assert_eq!(core.on_timer(generation, later), Some(false));
        // Coming back after the TTL lands straight in Expired.
        core.finish_confirm(
            link,
            Err(ToolingError::NotAvailable {
                reason: "no".into(),
            }),
            unknown(),
            later,
        );
        assert!(matches!(core.view(), HostPairingView::Expired { .. }));
    }

    #[test]
    fn cancel_stops_the_timer() {
        let mut core = Core::default();
        let start = now();
        let generation = core
            .ingest(
                pairing_link::parse_pairing_link(&link_for("https://a.test")),
                unknown(),
                start,
            )
            .unwrap();
        core.cancel(start).unwrap();
        assert_eq!(core.on_timer(generation, start), None);
    }

    /// Blocks inside `pair` until released, so a test can act while a
    /// confirm is in flight.
    struct BlockingTooling {
        entered: Mutex<std::sync::mpsc::Sender<()>>,
        release: Mutex<std::sync::mpsc::Receiver<()>>,
    }

    impl AgentTooling for BlockingTooling {
        fn preflight(&self) -> Preflight {
            unknown()
        }

        fn pair(
            &self,
            _origin: &str,
            _code: &pairing_link::PairingCode,
            _replace_existing: bool,
            _progress: &mut dyn FnMut(ToolingStep),
        ) -> Result<Paired, ToolingError> {
            self.entered.lock().unwrap().send(()).unwrap();
            self.release.lock().unwrap().recv().unwrap();
            Err(ToolingError::NotAvailable {
                reason: "not installed".into(),
            })
        }
    }

    #[test]
    fn the_lock_is_free_while_the_tooling_runs_and_redeeming_refuses_other_changes() {
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let pairing = HostPairing::with_timers(
            Arc::new(BlockingTooling {
                entered: Mutex::new(entered_tx),
                release: Mutex::new(release_rx),
            }),
            Arc::new(|_| {}),
            false,
        );
        pairing.ingest(&link_for("https://a.test")).unwrap();
        let confirming = {
            let pairing = pairing.clone();
            std::thread::spawn(move || pairing.confirm(1, false))
        };
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("tooling was never called");

        // None of these may block on the in-flight confirm.
        assert!(matches!(
            pairing.view(),
            HostPairingView::Redeeming { ref server_origin, .. } if server_origin == "https://a.test"
        ));
        assert_eq!(
            pairing.ingest(&link_for("https://b.test")).unwrap_err(),
            BUSY
        );
        assert_eq!(
            pairing.ingest_parts("https://b.test", CODE).unwrap_err(),
            BUSY
        );
        assert_eq!(pairing.cancel().unwrap_err(), REDEEMING);
        assert_eq!(pairing.confirm(1, false).unwrap_err(), REDEEMING);

        release_tx.send(()).unwrap();
        let view = confirming.join().unwrap().unwrap();
        assert!(matches!(
            view,
            HostPairingView::Pending { ref server_origin, blocked: Some(_), .. }
                if server_origin == "https://a.test"
        ));
        assert_eq!(pairing.view(), view);
    }

    #[test]
    fn pairing_urls_from_args_keeps_only_mullion_links() {
        let args = |list: &[&str]| list.iter().map(|arg| arg.to_string()).collect::<Vec<_>>();
        assert_eq!(
            pairing_urls_from_args(args(&["/Applications/Mullion Helper", "--background"])),
            Vec::<String>::new()
        );
        assert_eq!(
            pairing_urls_from_args(args(&[
                r"C:\Program Files\Mullion Helper\mullion-helper.exe",
                "MULLION://pair?url=x",
                "--background",
                "https://x.test",
                "mullion:",
                "mull",
                "é",
            ])),
            args(&["MULLION://pair?url=x", "mullion:"])
        );
        assert_eq!(
            pairing_urls_from_args(args(&["mullion://pair-as-exe"])),
            Vec::<String>::new()
        );
        assert!(pairing_urls_from_args(Vec::new()).is_empty());
    }
}

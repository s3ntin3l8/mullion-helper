//! "Is Mullion running on this computer?" — a small probe of the local
//! `GET /ready` endpoint, shown in the tray menu and the window.
//!
//! The probe can't tell a Mullion agent from a primary, or from an unrelated
//! app that happens to answer on the same port with the same shape, so the
//! labels stay neutral ("Mullion on this computer: …").

use serde::Serialize;
use serde_json::Value;
use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpStream},
    sync::{
        atomic::{AtomicBool, Ordering},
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
const PROBE_INTERVAL: Duration = Duration::from_secs(15);
const SLEEP_STEP: Duration = Duration::from_millis(200);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum AgentStatus {
    /// `/ready` answered 200 with the expected shape.
    Running { sessions: u64 },
    /// `/ready` answered 503 `{status: "unavailable"}`.
    NotReady,
    /// Refused, timed out, or anything else.
    NotDetected,
}

impl AgentStatus {
    pub fn label(self) -> String {
        match self {
            Self::Running { sessions } => format!(
                "Mullion on this computer: running ({sessions} {})",
                if sessions == 1 { "session" } else { "sessions" }
            ),
            Self::NotReady => "Mullion on this computer: starting".into(),
            Self::NotDetected => "Mullion on this computer: not detected".into(),
        }
    }

    pub fn view(self) -> AgentStatusView {
        AgentStatusView {
            status: self,
            label: self.label(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AgentStatusView {
    #[serde(flatten)]
    status: AgentStatus,
    label: String,
}

pub trait AgentProbe: Send + Sync {
    fn probe(&self) -> AgentStatus;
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

impl AgentProbe for ReadyEndpointProbe {
    fn probe(&self) -> AgentStatus {
        self.fetch()
            .map_or(AgentStatus::NotDetected, |response| classify(&response))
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

/// Probes every `interval` until `shutdown` is set, calling `on_change` with
/// each status that differs from the previous one (the first probe always
/// counts as a change). Sleeps in short steps so shutdown is prompt.
fn run_probe_loop(
    probe: &dyn AgentProbe,
    shutdown: &AtomicBool,
    interval: Duration,
    mut on_change: impl FnMut(AgentStatus),
) {
    let mut last = None;
    while !shutdown.load(Ordering::SeqCst) {
        let status = probe.probe();
        if last != Some(status) {
            last = Some(status);
            on_change(status);
        }
        let mut slept = Duration::ZERO;
        while slept < interval && !shutdown.load(Ordering::SeqCst) {
            let step = SLEEP_STEP.min(interval - slept);
            thread::sleep(step);
            slept += step;
        }
    }
}

struct Inner<R: Runtime> {
    app: AppHandle<R>,
    item: MenuItem<R>,
    probe: Box<dyn AgentProbe>,
    current: Mutex<AgentStatus>,
    shutdown: AtomicBool,
    worker: Mutex<Option<JoinHandle<()>>>,
    blocking_shutdown: Mutex<()>,
}

/// Owns the background probe thread, the tray menu item it updates, and the
/// latest status for the `agent_status` command. Shuts down like
/// `TrayStatus`.
pub struct AgentStatusSource<R: Runtime = Wry>(Arc<Inner<R>>);

impl<R: Runtime> Clone for AgentStatusSource<R> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<R: Runtime> AgentStatusSource<R> {
    pub fn new(app: AppHandle<R>, item: MenuItem<R>, probe: Box<dyn AgentProbe>) -> Self {
        let _ = item.set_text(AgentStatus::NotDetected.label());
        Self(Arc::new(Inner {
            app,
            item,
            probe,
            current: Mutex::new(AgentStatus::NotDetected),
            shutdown: AtomicBool::new(false),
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
                PROBE_INTERVAL,
                |status| source.set(status),
            )
        }));
    }

    pub fn current(&self) -> AgentStatusView {
        self.0
            .current
            .lock()
            .expect("agent status mutex poisoned")
            .view()
    }

    fn set(&self, status: AgentStatus) {
        *self.0.current.lock().expect("agent status mutex poisoned") = status;
        let _ = self.0.item.set_text(status.label());
        let _ = self.0.app.emit(EVENT, status.view());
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
        ReadyEndpointProbe::new(serve_once(response)).probe()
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
            ReadyEndpointProbe::new(addr).probe(),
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
            ReadyEndpointProbe::new(addr).probe(),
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
        let view = serde_json::to_value(AgentStatus::Running { sessions: 2 }.view()).unwrap();
        assert_eq!(view["state"], "running");
        assert_eq!(view["sessions"], 2);
        assert_eq!(
            view["label"],
            "Mullion on this computer: running (2 sessions)"
        );
    }

    struct Sequence {
        calls: AtomicUsize,
    }

    impl AgentProbe for Sequence {
        fn probe(&self) -> AgentStatus {
            match self.calls.fetch_add(1, Ordering::SeqCst) {
                0 | 1 => AgentStatus::NotDetected,
                _ => AgentStatus::Running { sessions: 1 },
            }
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
                    Duration::from_millis(10),
                    |status| changes.lock().unwrap().push(status),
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
        run_probe_loop(&probe, &shutdown, Duration::from_secs(60), |_| {});
        assert!(started.elapsed() < Duration::from_secs(1));
        stopper.join().unwrap();
    }
}

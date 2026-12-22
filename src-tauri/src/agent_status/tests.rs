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
    let view = serde_json::to_value(AgentReport::bare(AgentStatus::Running { sessions: 2 }).view())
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

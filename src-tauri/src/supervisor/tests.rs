use super::*;

#[test]
#[ignore]
fn child_process_fixture() {
    if env::var_os("MULLION_CHILD_PROCESS_FIXTURE").is_some() {
        thread::sleep(Duration::from_secs(60));
    }
}

fn sleeping_child() -> Child {
    Command::new(env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "supervisor::tests::child_process_fixture",
        ])
        .env("MULLION_CHILD_PROCESS_FIXTURE", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}

#[test]
fn stopping_a_child_synchronously_reaps_it() {
    let child = Mutex::new(Some(sleeping_child()));

    let status = stop_child(&child).expect("child should be stopped and reaped");

    assert!(!status.success());
    assert!(child.lock().unwrap().is_none());
}

#[test]
fn user_operations_are_serialized_by_the_op_lock() {
    let app = tauri::test::mock_app();
    let data_dir = test_data_dir("op-lock");
    let supervisor = Supervisor::new(app.handle().clone(), data_dir.clone()).unwrap();
    let guard = supervisor.lock_op();
    let (tx, rx) = std::sync::mpsc::channel();
    let other = supervisor.clone();
    let handle = std::thread::spawn(move || {
        other.pause();
        tx.send(()).unwrap();
    });
    // pause() must wait for the held lock...
    assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
    drop(guard);
    // ...and complete once it is released.
    rx.recv_timeout(Duration::from_secs(5)).unwrap();
    handle.join().unwrap();
    let _ = fs::remove_dir_all(data_dir);
}

#[test]
fn unpair_stops_a_running_child_before_deleting_the_credential() {
    let app = tauri::test::mock_app();
    let data_dir = test_data_dir("unpair-stops-child");
    let supervisor = Supervisor::new(app.handle().clone(), data_dir.clone()).unwrap();
    *supervisor.0.child.lock().unwrap() = Some(sleeping_child());

    supervisor.unpair().expect("unpair should succeed");

    assert!(supervisor.0.child.lock().unwrap().is_none());
    let _ = fs::remove_dir_all(data_dir);
}

#[test]
fn unpair_deletes_the_credential_and_reports_unpaired() {
    let app = tauri::test::mock_app();
    let data_dir = test_data_dir("unpair");
    let supervisor = Supervisor::new(app.handle().clone(), data_dir.clone()).unwrap();
    let credential_path = data_dir.join("worker/ssh-agent-bridge.json");
    fs::write(&credential_path, b"{}").unwrap();

    let status = supervisor.unpair().expect("unpair should succeed");

    assert_eq!(status.state, BridgeState::Unpaired);
    assert!(!credential_path.exists());
    assert!(!supervisor.0.desired.load(Ordering::SeqCst));
    let _ = fs::remove_dir_all(data_dir);
}

#[test]
fn unpair_is_idempotent_when_already_unpaired() {
    let app = tauri::test::mock_app();
    let data_dir = test_data_dir("unpair-idempotent");
    let supervisor = Supervisor::new(app.handle().clone(), data_dir.clone()).unwrap();
    // No credential file was ever written for this data dir.

    let status = supervisor
        .unpair()
        .expect("unpairing an already-unpaired bridge should succeed, not error");

    assert_eq!(status.state, BridgeState::Unpaired);
    let _ = fs::remove_dir_all(data_dir);
}

// Regression for the migration-durability warning Hermes review round 2
// flagged on PR #47: a legacy-tool credential imported at startup but
// never committed (because the bridge never reached a successful
// "connected" event -- the exact shape of a paired-but-unreachable
// install) left no marker file. Without unpair() finishing that pending
// migration, the next launch's import_legacy_credential would silently
// re-copy the same credential the user just unpaired right back into
// the file unpair() just deleted, undoing the unpair on restart.
#[test]
#[cfg(not(windows))]
fn unpair_completes_a_pending_legacy_migration_so_a_relaunch_cannot_resurrect_it() {
    let _lock = AGENT_ENV_LOCK.lock().unwrap();
    let app = tauri::test::mock_app();
    let data_dir = test_data_dir("unpair-migration");
    fs::create_dir_all(&data_dir).unwrap();
    let legacy_home = test_data_dir("unpair-migration-legacy-home");
    let legacy_dir = legacy_home.join(".local/state/mullion");
    fs::create_dir_all(&legacy_dir).unwrap();
    fs::write(
        legacy_dir.join("ssh-agent-bridge.json"),
        br#"{"baseUrl":"https://example.com","bridgeId":"123e4567-e89b-12d3-a456-426614174000","sessionId":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"}"#,
    )
    .unwrap();
    let _home_guard = EnvVarGuard::set("HOME", legacy_home.to_str().unwrap());
    let _xdg_guard = EnvVarGuard::unset("XDG_STATE_HOME");

    let pending = crate::migration::import_legacy_credential(&data_dir)
        .expect("a valid legacy credential should produce a pending migration");
    // Simulates what lib.rs's setup() does: the pending migration sits
    // in managed state, uncommitted, because should_start was false
    // (or the app was closed) before a "connected" event ever fired.
    app.manage(crate::migration::MigrationState(Mutex::new(Some(pending))));
    let supervisor = Supervisor::new(app.handle().clone(), data_dir.clone()).unwrap();

    supervisor.unpair().expect("unpair should succeed");

    assert!(
        data_dir.join("legacy-migration.json").exists(),
        "unpair must finish the pending migration so a relaunch can't re-import it"
    );
    assert!(
        crate::migration::import_legacy_credential(&data_dir).is_none(),
        "a relaunch must not resurrect the credential the user just unpaired"
    );

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&legacy_home);
}

// Regression for the round-4 note on PR #47: commit() collapses two
// different failure modes into one Result, and disable_legacy_service()
// running first (short-circuiting the marker write via `?`) means BOTH
// failure modes leave the marker unwritten today. unpair() must not
// assume a commit() failure is benign just because the credential was
// already deleted -- it has to check whether the marker actually landed.
#[test]
#[cfg(not(windows))]
fn unpair_reports_error_if_the_migration_marker_was_not_actually_written() {
    use std::os::unix::fs::PermissionsExt;

    let _lock = AGENT_ENV_LOCK.lock().unwrap();
    let app = tauri::test::mock_app();
    let data_dir = test_data_dir("unpair-migration-marker-fails");
    fs::create_dir_all(&data_dir).unwrap();
    let legacy_home = test_data_dir("unpair-migration-marker-fails-legacy-home");
    let legacy_dir = legacy_home.join(".local/state/mullion");
    fs::create_dir_all(&legacy_dir).unwrap();
    fs::write(
        legacy_dir.join("ssh-agent-bridge.json"),
        br#"{"baseUrl":"https://example.com","bridgeId":"123e4567-e89b-12d3-a456-426614174000","sessionId":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"}"#,
    )
    .unwrap();
    let _home_guard = EnvVarGuard::set("HOME", legacy_home.to_str().unwrap());
    let _xdg_guard = EnvVarGuard::unset("XDG_STATE_HOME");

    let pending = crate::migration::import_legacy_credential(&data_dir)
        .expect("a valid legacy credential should produce a pending migration");
    app.manage(crate::migration::MigrationState(Mutex::new(Some(pending))));
    let supervisor = Supervisor::new(app.handle().clone(), data_dir.clone()).unwrap();

    // Make the marker write fail: on Linux, disable_legacy_service() is
    // a no-op Ok(()), so this is the only way commit() can fail here.
    let mut permissions = fs::metadata(&data_dir).unwrap().permissions();
    permissions.set_mode(0o500);
    fs::set_permissions(&data_dir, permissions).unwrap();

    let result = supervisor.unpair();

    // Restore write access before any cleanup that needs it.
    let mut permissions = fs::metadata(&data_dir).unwrap().permissions();
    permissions.set_mode(0o700);
    fs::set_permissions(&data_dir, permissions).unwrap();

    assert!(
        result.is_err(),
        "a commit() failure that left the marker unwritten must surface as an error, not a silent success"
    );
    assert_eq!(supervisor.status().state, BridgeState::Error);
    assert!(!data_dir.join("legacy-migration.json").exists());

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&legacy_home);
}

#[test]
fn late_worker_events_are_ignored_once_desired_is_false() {
    // Regression for the race Hermes review flagged on PR #47: a stray
    // event from the just-killed worker's detached stdout reader
    // thread, dispatched after unpair()/pause() already set a terminal
    // status, must not overwrite it.
    let app = tauri::test::mock_app();
    let data_dir = test_data_dir("late-event-ignored");
    let supervisor = Supervisor::new(app.handle().clone(), data_dir.clone()).unwrap();
    supervisor.set_status(BridgeStatus::new(BridgeState::Unpaired, None));
    assert!(!supervisor.0.desired.load(Ordering::SeqCst));

    supervisor.handle_event(r#"{"type":"connected","base_url":"https://example.com"}"#);
    assert_eq!(supervisor.status().state, BridgeState::Unpaired);

    supervisor.handle_event(r#"{"type":"connect_failed","message":"connection error"}"#);
    assert_eq!(supervisor.status().state, BridgeState::Unpaired);

    supervisor.handle_event(r#"{"type":"dead_credential","message":"revoked"}"#);
    assert_eq!(supervisor.status().state, BridgeState::Unpaired);

    let _ = fs::remove_dir_all(data_dir);
}

#[test]
fn worker_events_still_apply_normally_while_desired() {
    // The gate above must not silently break the ordinary, non-race
    // path: while the supervisor still wants the bridge running, a
    // "connected" event must still land.
    let app = tauri::test::mock_app();
    let data_dir = test_data_dir("normal-event-applies");
    let supervisor = Supervisor::new(app.handle().clone(), data_dir.clone()).unwrap();
    supervisor.0.desired.store(true, Ordering::SeqCst);

    supervisor.handle_event(r#"{"type":"connected","base_url":"https://example.com"}"#);

    assert_eq!(supervisor.status().state, BridgeState::Connected);
    let _ = fs::remove_dir_all(data_dir);
}

#[test]
fn should_restart_for_sustained_failure_only_after_the_threshold_elapses() {
    let now = Instant::now();
    assert!(!should_restart_for_sustained_failure(now, now));
    assert!(!should_restart_for_sustained_failure(
        now - (SUSTAINED_FAILURE_RESTART_AFTER - Duration::from_secs(1)),
        now
    ));
    assert!(should_restart_for_sustained_failure(
        now - SUSTAINED_FAILURE_RESTART_AFTER,
        now
    ));
}

#[test]
fn connect_failed_increments_the_visible_failure_counter_disconnected_does_not() {
    let app = tauri::test::mock_app();
    let data_dir = test_data_dir("failure-counter");
    let supervisor = Supervisor::new(app.handle().clone(), data_dir.clone()).unwrap();
    supervisor.0.desired.store(true, Ordering::SeqCst);

    supervisor.handle_event(r#"{"type":"connect_failed","message":"boom"}"#);
    assert_eq!(supervisor.status().consecutive_connect_failures, 1);

    supervisor.handle_event(r#"{"type":"disconnected"}"#);
    assert_eq!(
        supervisor.status().consecutive_connect_failures,
        1,
        "disconnected must not bump the connect-failure counter"
    );

    supervisor.handle_event(r#"{"type":"connect_failed","message":"boom again"}"#);
    assert_eq!(supervisor.status().consecutive_connect_failures, 2);

    supervisor.handle_event(r#"{"type":"connected","base_url":"https://example.com"}"#);
    assert_eq!(supervisor.status().consecutive_connect_failures, 0);
    let _ = fs::remove_dir_all(data_dir);
}

#[test]
fn connect_failed_and_disconnected_carry_the_worker_own_retry_countdown() {
    // The worker's internal reconnect loop keeps running (and keeps
    // reporting) for as long as the process is alive -- run_loop's own
    // retry_in_ms only ever fires once the child has actually exited,
    // which doesn't happen while a live worker is retrying on its own.
    // Without reading delay_ms from these events too, the frontend's
    // countdown would stay blank for that entire window.
    let app = tauri::test::mock_app();
    let data_dir = test_data_dir("retry-countdown-from-worker");
    let supervisor = Supervisor::new(app.handle().clone(), data_dir.clone()).unwrap();
    supervisor.0.desired.store(true, Ordering::SeqCst);

    supervisor.handle_event(r#"{"type":"connect_failed","message":"boom","delay_ms":5000}"#);
    assert_eq!(supervisor.status().retry_in_ms, Some(5000));

    supervisor.handle_event(r#"{"type":"disconnected","delay_ms":10000}"#);
    assert_eq!(supervisor.status().retry_in_ms, Some(10000));

    supervisor.handle_event(r#"{"type":"connected","base_url":"https://example.com"}"#);
    assert_eq!(
        supervisor.status().retry_in_ms,
        None,
        "a successful connect must clear the leftover countdown, not leave the last one stale"
    );
    let _ = fs::remove_dir_all(data_dir);
}

#[test]
fn a_fresh_connect_failure_streak_does_not_restart_the_worker() {
    let app = tauri::test::mock_app();
    let data_dir = test_data_dir("short-failure-streak");
    let supervisor = Supervisor::new(app.handle().clone(), data_dir.clone()).unwrap();
    supervisor.0.desired.store(true, Ordering::SeqCst);
    *supervisor.0.child.lock().unwrap() = Some(sleeping_child());

    supervisor.handle_event(r#"{"type":"connect_failed","message":"boom"}"#);

    assert!(
        supervisor.0.child.lock().unwrap().is_some(),
        "a failure streak still under the threshold must not restart the worker"
    );
    let _ = fs::remove_dir_all(data_dir);
}

#[test]
fn a_sustained_connect_failure_streak_restarts_the_worker_and_re_arms() {
    let app = tauri::test::mock_app();
    let data_dir = test_data_dir("sustained-failure-restart");
    let supervisor = Supervisor::new(app.handle().clone(), data_dir.clone()).unwrap();
    supervisor.0.desired.store(true, Ordering::SeqCst);
    *supervisor.0.child.lock().unwrap() = Some(sleeping_child());
    // Simulates a streak that's already been unhealthy past the
    // threshold by the time this next connect_failed arrives.
    *supervisor.0.unhealthy_since.lock().unwrap() =
        Some(Instant::now() - SUSTAINED_FAILURE_RESTART_AFTER);
    supervisor
        .0
        .consecutive_connect_failures
        .store(9, Ordering::SeqCst);

    supervisor.handle_event(r#"{"type":"connect_failed","message":"still down"}"#);

    assert!(
        supervisor.0.child.lock().unwrap().is_none(),
        "a sustained failure must kill the wedged child so run_loop respawns it"
    );
    assert!(
        supervisor.0.unhealthy_since.lock().unwrap().is_none(),
        "the streak must re-arm after triggering a restart, not stay tripped"
    );
    assert_eq!(
        supervisor.status().consecutive_connect_failures,
        0,
        "the freshly restarted child must not inherit the pre-restart escalated count"
    );
    let _ = fs::remove_dir_all(data_dir);
}

#[test]
fn pausing_resets_the_failure_streak_so_a_stale_duration_cannot_restart_on_resume() {
    let app = tauri::test::mock_app();
    let data_dir = test_data_dir("pause-resets-failure-streak");
    let supervisor = Supervisor::new(app.handle().clone(), data_dir.clone()).unwrap();
    supervisor.0.desired.store(true, Ordering::SeqCst);
    *supervisor.0.unhealthy_since.lock().unwrap() =
        Some(Instant::now() - SUSTAINED_FAILURE_RESTART_AFTER);
    supervisor
        .0
        .consecutive_connect_failures
        .store(3, Ordering::SeqCst);

    supervisor.pause();

    assert!(supervisor.0.unhealthy_since.lock().unwrap().is_none());
    assert_eq!(supervisor.status().consecutive_connect_failures, 0);
    let _ = fs::remove_dir_all(data_dir);
}

#[test]
fn updater_shutdown_is_idempotent() {
    let app = tauri::test::mock_app();
    let data_dir = test_data_dir("idempotent");
    let supervisor = Supervisor::new(app.handle().clone(), data_dir.clone()).unwrap();
    supervisor.launch();

    supervisor.shutdown_for_update();
    supervisor.shutdown_for_update();

    assert!(supervisor.0.shutdown.load(Ordering::SeqCst));
    assert!(supervisor.0.thread.lock().unwrap().is_none());
    let _ = fs::remove_dir_all(data_dir);
}

#[test]
fn blocking_shutdown_terminates_the_real_supervisor_loop() {
    let app = tauri::test::mock_app();
    let data_dir = test_data_dir("loop-termination");
    let supervisor = Supervisor::new(app.handle().clone(), data_dir.clone()).unwrap();
    supervisor.launch();
    assert!(supervisor.0.thread.lock().unwrap().is_some());

    supervisor.shutdown_for_update();

    assert!(supervisor.0.thread.lock().unwrap().is_none());
    let _ = fs::remove_dir_all(data_dir);
}

fn test_data_dir(name: &str) -> PathBuf {
    let path = env::temp_dir().join(format!(
        "mullion-helper-supervisor-{name}-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&path);
    path
}

/// A `HOME` short enough that `<home>/Library/Group Containers/
/// 2BUA8C4S2C.com.1password/t/agent.sock` still fits inside
/// `sockaddr_un::sun_path` (108 bytes on Linux, 104 on BSD/macOS) when a
/// test needs to really `bind()`/`connect()` a Unix socket there.
/// `test_data_dir`'s descriptive names are far too long for that -- this
/// is deliberately terse instead, hard-coded to `/tmp` rather than
/// `env::temp_dir()` since `$TMPDIR` on macOS is itself often 40+ bytes,
/// which alone can blow the budget.
#[cfg(unix)]
fn short_socket_home(tag: &str) -> PathBuf {
    let path = PathBuf::from("/tmp").join(format!("mh{tag}{}", std::process::id()));
    let _ = fs::remove_dir_all(&path);
    path
}

#[test]
fn explicit_socket_wins() {
    // Deliberately points at nothing -- the whole point of this test is
    // that an explicit override is trusted absolutely, even when the
    // probe behind it can't reach anything.
    let settings = Settings {
        ssh_auth_sock: "/tmp/custom-agent.sock-does-not-exist".into(),
        insecure: false,
        launch_at_login: false,
    };
    assert_eq!(
        resolve_agent_socket(&settings).as_deref(),
        Some("/tmp/custom-agent.sock-does-not-exist")
    );
}

#[test]
fn recognizes_the_macos_launchd_socket_shape() {
    // Confirmed via `launchctl getenv SSH_AUTH_SOCK` on the reporting
    // machine -- the value the earlier, prefix-based version of
    // `is_macos_launchd_socket` failed to match (see its doc comment).
    assert!(is_macos_launchd_socket(
        "/var/run/com.apple.launchd.oLcNuPYLZu/Listeners"
    ));
    // The directory this was originally (incorrectly) assumed to
    // always live under. Also still a launchd socket -- keep both
    // shapes covered since which one macOS hands out isn't something
    // this code controls.
    assert!(is_macos_launchd_socket(
        "/private/tmp/com.apple.launchd.ABC123xyz/Listeners"
    ));
    // A non-launchd SSH_AUTH_SOCK must not be misclassified — that
    // would defer a perfectly good agent for no reason.
    assert!(!is_macos_launchd_socket("/tmp/ssh-AbCdEf/agent.12345"));
    assert!(!is_macos_launchd_socket(
        "/Users/me/Library/Group Containers/2BUA8C4S2C.com.1password/t/agent.sock"
    ));
    // A path that merely contains the substring, rather than having it
    // as the actual parent directory segment, must not match.
    assert!(!is_macos_launchd_socket(
        "/tmp/not-com.apple.launchd.fake/Listeners"
    ));
    assert!(!is_macos_launchd_socket(
        "/var/run/com.apple.launchd.oLcNuPYLZu/NotListeners"
    ));
    // A trailing slash must not defeat the match — a false negative
    // here means trusting an empty agent over 1Password again.
    assert!(is_macos_launchd_socket(
        "/var/run/com.apple.launchd.oLcNuPYLZu/Listeners/"
    ));
}

const LAUNCHD_SOCK: &str = "/var/run/com.apple.launchd.oLcNuPYLZu/Listeners";

fn candidate(
    path: &str,
    label: &'static str,
    reachable: bool,
    identities: Option<u32>,
) -> AgentCandidate {
    AgentCandidate {
        path: path.to_owned(),
        label,
        reachable,
        identities,
    }
}

// Pure regression tests for the reported bug, now expressed on
// `choose_best` over literal `AgentCandidate` values instead of raw
// existence flags -- selection is driven by probed identity counts, not
// by what merely exists on disk.
#[test]
fn choose_best_prefers_any_candidate_with_identities_over_a_merely_reachable_one() {
    let candidates = vec![
        candidate(LAUNCHD_SOCK, "macOS login agent", true, Some(0)),
        candidate("/1p", "1Password", true, Some(3)),
    ];
    assert_eq!(
        choose_best(&candidates).map(|c| c.path.as_str()),
        Some("/1p")
    );
}

#[test]
fn choose_best_falls_back_to_first_reachable_when_nothing_has_identities() {
    // The reported configuration: a locked (connectable, zero-identity)
    // 1Password ranked ahead of the (also zero-identity) launchd agent
    // must still win, purely by list order, once neither has identities.
    let candidates = vec![
        candidate("/1p", "1Password", true, Some(0)),
        candidate(LAUNCHD_SOCK, "macOS login agent", true, Some(0)),
    ];
    assert_eq!(
        choose_best(&candidates).map(|c| c.path.as_str()),
        Some("/1p")
    );
}

#[test]
fn choose_best_skips_unreachable_candidates_entirely() {
    let candidates = vec![
        candidate("/dead", "SSH_AUTH_SOCK", false, None),
        candidate("/1p", "1Password", true, Some(0)),
    ];
    assert_eq!(
        choose_best(&candidates).map(|c| c.path.as_str()),
        Some("/1p")
    );
}

#[test]
fn choose_best_returns_none_when_nothing_is_reachable() {
    let candidates = vec![candidate("/dead", "SSH_AUTH_SOCK", false, None)];
    assert!(choose_best(&candidates).is_none());
}

// `agent_candidate_paths`/`resolve_agent` read process-global env vars
// (`SSH_AUTH_SOCK`, `HOME`), and `cargo test` runs tests in parallel by
// default — every test below that touches either takes this lock so
// runs can't interleave and observe a value neither of them set. Any
// future test touching these two env vars must take it as well.
static AGENT_ENV_LOCK: Mutex<()> = Mutex::new(());

struct EnvVarGuard {
    key: &'static str,
    previous: Option<String>,
}

impl EnvVarGuard {
    fn set(key: &'static str, value: &str) -> Self {
        let previous = env::var(key).ok();
        env::set_var(key, value);
        Self { key, previous }
    }

    fn unset(key: &'static str) -> Self {
        let previous = env::var(key).ok();
        env::remove_var(key);
        Self { key, previous }
    }
}

impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        match &self.previous {
            Some(value) => env::set_var(self.key, value),
            None => env::remove_var(self.key),
        }
    }
}

#[test]
#[cfg(not(windows))]
fn candidate_list_ranks_1password_ahead_of_the_launchd_socket() {
    let _lock = AGENT_ENV_LOCK.lock().unwrap();
    let _sock_guard = EnvVarGuard::set("SSH_AUTH_SOCK", LAUNCHD_SOCK);
    // agent_candidate_paths doesn't check existence, so any HOME value
    // is enough to make the two 1Password paths appear in the list.
    let _home_guard = EnvVarGuard::set("HOME", "/nonexistent-home-for-tests");

    let labels: Vec<&str> = agent_candidate_paths()
        .iter()
        .map(|(_, label)| *label)
        .collect();
    assert_eq!(
        labels,
        vec!["1Password", "1Password (legacy path)", "macOS login agent"]
    );
}

#[test]
#[cfg(not(windows))]
fn candidate_list_omits_the_launchd_socket_when_home_is_unset() {
    let _lock = AGENT_ENV_LOCK.lock().unwrap();
    let _sock_guard = EnvVarGuard::set("SSH_AUTH_SOCK", LAUNCHD_SOCK);
    let _home_guard = EnvVarGuard::unset("HOME");

    let candidates = agent_candidate_paths();
    let paths: Vec<&str> = candidates.iter().map(|(path, _)| path.as_str()).collect();
    assert_eq!(paths, vec![LAUNCHD_SOCK]);
}

#[test]
#[cfg(not(windows))]
fn candidate_list_puts_a_real_non_launchd_sock_first() {
    let _lock = AGENT_ENV_LOCK.lock().unwrap();
    let _sock_guard = EnvVarGuard::set("SSH_AUTH_SOCK", "/tmp/ssh-AbCdEf/agent.12345");
    let _home_guard = EnvVarGuard::set("HOME", "/nonexistent-home-for-tests");

    let candidates = agent_candidate_paths();
    assert_eq!(
        candidates.first().map(|(path, _)| path.as_str()),
        Some("/tmp/ssh-AbCdEf/agent.12345")
    );
    assert_eq!(
        candidates.last().map(|(_, label)| *label),
        Some("1Password (legacy path)")
    );
}

/// Binds a real `UnixListener` at `path` (synchronously, so it's ready
/// to accept the moment this returns) and answers the first connection
/// with either a well-formed `IDENTITIES_ANSWER` carrying
/// `respond_with_identities` identities, or -- if `None` -- accepts the
/// connection and then closes it without replying, exercising the
/// "reachable but the exchange itself doesn't pan out" path.
#[cfg(unix)]
fn spawn_fake_agent(path: &Path, respond_with_identities: Option<u32>) {
    let listener = std::os::unix::net::UnixListener::bind(path).unwrap();
    thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            if let Some(count) = respond_with_identities {
                let mut request = [0u8; 5];
                if stream.read_exact(&mut request).is_ok() {
                    let mut payload = vec![SSH_AGENT_IDENTITIES_ANSWER];
                    payload.extend_from_slice(&count.to_be_bytes());
                    let mut frame = (payload.len() as u32).to_be_bytes().to_vec();
                    frame.extend_from_slice(&payload);
                    let _ = stream.write_all(&frame);
                }
            }
        }
    });
}

#[test]
#[cfg(unix)]
fn exchange_identities_reads_a_well_formed_answer() {
    let (mut client, server) = std::os::unix::net::UnixStream::pair().unwrap();
    thread::spawn(move || {
        let mut server = server;
        let mut request = [0u8; 5];
        server.read_exact(&mut request).unwrap();
        assert_eq!(request, REQUEST_IDENTITIES_FRAME);
        let mut payload = vec![SSH_AGENT_IDENTITIES_ANSWER];
        payload.extend_from_slice(&7u32.to_be_bytes());
        let mut frame = (payload.len() as u32).to_be_bytes().to_vec();
        frame.extend_from_slice(&payload);
        server.write_all(&frame).unwrap();
    });
    assert_eq!(exchange_identities(&mut client).unwrap(), 7);
}

#[test]
#[cfg(unix)]
fn exchange_identities_rejects_a_non_identities_answer() {
    let (mut client, server) = std::os::unix::net::UnixStream::pair().unwrap();
    thread::spawn(move || {
        let mut server = server;
        let mut request = [0u8; 5];
        server.read_exact(&mut request).unwrap();
        // SSH_AGENT_FAILURE (type 5), no count -- what a real agent
        // sends for a rejected/unsupported request.
        let _ = server.write_all(&[0, 0, 0, 1, 5]);
    });
    assert!(exchange_identities(&mut client).is_err());
}

#[test]
#[cfg(unix)]
fn exchange_identities_errors_when_the_connection_closes_without_replying() {
    let (mut client, server) = std::os::unix::net::UnixStream::pair().unwrap();
    drop(server);
    assert!(exchange_identities(&mut client).is_err());
}

#[test]
#[cfg(unix)]
fn probe_agent_reports_unreachable_for_a_path_nothing_is_listening_on() {
    let path = test_data_dir("agent-probe-unreachable").with_extension("sock");
    assert_eq!(probe_agent(path.to_str().unwrap()), (false, None));
}

#[test]
#[cfg(unix)]
fn probe_agent_reports_identities_from_a_real_listener() {
    let path = test_data_dir("agent-probe-identities").with_extension("sock");
    spawn_fake_agent(&path, Some(3));
    assert_eq!(probe_agent(path.to_str().unwrap()), (true, Some(3)));
    let _ = fs::remove_file(&path);
}

#[test]
#[cfg(unix)]
fn probe_agent_reports_reachable_with_unknown_identities_when_the_agent_never_replies() {
    let path = test_data_dir("agent-probe-silent").with_extension("sock");
    spawn_fake_agent(&path, None);
    assert_eq!(probe_agent(path.to_str().unwrap()), (true, None));
    let _ = fs::remove_file(&path);
}

// End-to-end `resolve_agent`/`resolve_agent_socket` tests: real
// `UnixListener`s standing in for 1Password and the launchd agent, so
// these exercise probing and `choose_best` together exactly as
// `run_loop` does, not just the pure ranking proven above.
#[test]
#[cfg(not(windows))]
fn resolve_agent_socket_picks_the_only_candidate_reporting_identities() {
    let _lock = AGENT_ENV_LOCK.lock().unwrap();
    let home = short_socket_home("a");
    fs::create_dir_all(&home).unwrap();
    let onepassword_sock =
        home.join("Library/Group Containers/2BUA8C4S2C.com.1password/t/agent.sock");
    fs::create_dir_all(onepassword_sock.parent().unwrap()).unwrap();
    spawn_fake_agent(&onepassword_sock, Some(2));
    let real_sock = home.join("real-agent.sock");
    spawn_fake_agent(&real_sock, Some(0));
    let _home_guard = EnvVarGuard::set("HOME", home.to_str().unwrap());
    let _sock_guard = EnvVarGuard::set("SSH_AUTH_SOCK", real_sock.to_str().unwrap());

    let settings = Settings::default();
    assert_eq!(
        resolve_agent_socket(&settings).as_deref(),
        onepassword_sock.to_str()
    );

    let _ = fs::remove_dir_all(&home);
}

#[test]
#[cfg(not(windows))]
fn resolve_agent_socket_reported_configuration_picks_1password_over_a_locked_vault_and_launchd() {
    let _lock = AGENT_ENV_LOCK.lock().unwrap();
    let home = short_socket_home("b");
    fs::create_dir_all(&home).unwrap();
    let onepassword_sock =
        home.join("Library/Group Containers/2BUA8C4S2C.com.1password/t/agent.sock");
    fs::create_dir_all(onepassword_sock.parent().unwrap()).unwrap();
    // A locked vault: connects, reports zero identities -- must still
    // beat the launchd agent purely by candidate-list order.
    spawn_fake_agent(&onepassword_sock, Some(0));
    let _home_guard = EnvVarGuard::set("HOME", home.to_str().unwrap());
    let _sock_guard = EnvVarGuard::set("SSH_AUTH_SOCK", LAUNCHD_SOCK);

    let settings = Settings::default();
    assert_eq!(
        resolve_agent_socket(&settings).as_deref(),
        onepassword_sock.to_str()
    );

    let _ = fs::remove_dir_all(&home);
}

#[test]
#[cfg(not(windows))]
fn resolve_agent_socket_returns_none_when_no_candidate_is_reachable() {
    let _lock = AGENT_ENV_LOCK.lock().unwrap();
    let home = short_socket_home("c");
    let _home_guard = EnvVarGuard::set("HOME", home.to_str().unwrap());
    let _sock_guard = EnvVarGuard::set("SSH_AUTH_SOCK", "/tmp/dead-agent-sock-for-tests");

    let settings = Settings::default();
    assert_eq!(resolve_agent_socket(&settings), None);
}

#[test]
fn status_names_are_stable() {
    assert_eq!(
        serde_json::to_string(&BridgeState::NeedsPairing).unwrap(),
        "\"needs_pairing\""
    );
}
#[test]
fn backoff_only_resets_after_a_stable_connection() {
    assert!(!should_reset_backoff(None));
    assert!(!should_reset_backoff(Some(Instant::now())));
    assert!(should_reset_backoff(Some(
        Instant::now() - HEALTHY_CONNECTION_RESET_AFTER
    )));
}

#[test]
fn clean_worker_error_falls_back_when_stderr_is_empty() {
    assert_eq!(
        clean_worker_error(b"   \n  "),
        "The bundled bridge worker failed without an error message"
    );
}

#[test]
fn clean_worker_error_passes_short_text_through_untouched() {
    let stderr = b"line one\nline two\n";
    assert_eq!(clean_worker_error(stderr), "line one\nline two");
}

#[test]
fn clean_worker_error_truncates_and_marks_long_output() {
    let stderr = "x".repeat(WORKER_ERROR_DISPLAY_LIMIT + 500);
    let cleaned = clean_worker_error(stderr.as_bytes());
    assert!(cleaned.starts_with(&"x".repeat(WORKER_ERROR_DISPLAY_LIMIT)));
    assert!(cleaned.ends_with("\n… (truncated, see log)"));
    assert_eq!(
        cleaned.chars().count(),
        WORKER_ERROR_DISPLAY_LIMIT + "\n… (truncated, see log)".chars().count()
    );
}

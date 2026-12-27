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
    assert_eq!(
        select(None, Leftover::None, None, false),
        Selection::Installer
    );
    // A release from before install.json: `current` but no mullion-host.
    assert_eq!(
        select(None, Leftover::Legacy, None, false),
        Selection::Blocked(TOO_OLD.into())
    );
    // What a failed installer run leaves: the installer runs again.
    assert_eq!(
        select(None, Leftover::Partial, None, false),
        Selection::Installer
    );
    assert_eq!(
        select(None, Leftover::Partial, None, true),
        Selection::Installer
    );
    assert_eq!(
        select(None, Leftover::None, None, true),
        Selection::Blocked(NOT_FOUND.into())
    );
    let old = install(None, "agent");
    assert_eq!(
        select(Some(&old), Leftover::None, None, true),
        Selection::Blocked(TOO_OLD.into())
    );
    let current = install(Some(cli_argv()), "agent");
    assert_eq!(
        select(Some(&current), Leftover::None, None, false),
        Selection::HostCli(HostCli::new(cli_argv()))
    );
    let agent = HostStatus {
        schema_version: 1,
        installed: true,
        role: Some("agent".into()),
        ..Default::default()
    };
    assert_eq!(
        select(Some(&current), Leftover::None, Some(&known(agent)), false),
        Selection::HostCli(HostCli::new(cli_argv()))
    );
    assert_eq!(
        select(
            Some(&current),
            Leftover::None,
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
        select(Some(&current), Leftover::None, Some(&known(primary)), false),
        Selection::Blocked(PRIMARY.into())
    );
    assert_eq!(
        select(
            Some(&install(Some(cli_argv()), "primary")),
            Leftover::None,
            None,
            false
        ),
        Selection::Blocked(PRIMARY.into())
    );
    assert!(matches!(
        select(Some(&current), Leftover::None, Some(&Err("boom".into())), false),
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
        leftover: Leftover::None,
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
        false,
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
        false,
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
        installer_too_old: false,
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
fn replacing_through_the_installer_forces_it() {
    let sh = installer_invocation(
        InstallerKind::Sh,
        Path::new("/tmp/i.sh"),
        Path::new("/r"),
        "https://m.example.com",
        true,
    );
    assert!(sh
        .env
        .contains(&("MULLION_AGENT_PAIRING_FORCE".into(), "1".into())));
    let ps = installer_invocation(
        InstallerKind::PowerShell,
        Path::new("/tmp/i.ps1"),
        Path::new("/r"),
        "https://m.example.com",
        true,
    );
    assert_eq!(ps.args.last().map(String::as_str), Some("-PairingForce"));
}

#[test]
fn an_installer_older_than_json_mode_is_named() {
    assert!(says_installer_too_old("Unknown flag: --json"));
    assert!(says_installer_too_old(
        "A parameter cannot be found that matches parameter name 'Json'."
    ));
    assert!(!says_installer_too_old("Unknown flag: --frobnicate"));
    let mut run = run_with(Some(1), false, Some("Unknown flag: --json"));
    run.installer_too_old = true;
    assert_eq!(
        installer_outcome(run),
        Err(ToolingError::NotAvailable {
            reason: INSTALLER_TOO_OLD.into()
        })
    );
}

#[test]
fn an_installed_pairing_is_verified_by_status() {
    let status = |paired| {
        Some(Ok(StatusReport::Known(Box::new(HostStatus {
            schema_version: 1,
            installed: true,
            paired,
            ..Default::default()
        }))))
    };
    assert_eq!(
        verify_installed(Paired::default(), status(true)),
        Ok(Paired::default())
    );
    assert!(matches!(
        verify_installed(Paired::default(), status(false)),
        Err(ToolingError::Failed { message, .. }) if message == INSTALLED_NOT_ADDED
    ));
    assert_eq!(
        verify_installed(Paired::default(), None),
        Ok(Paired {
            warning: Some(UNVERIFIED.into())
        })
    );
    assert_eq!(
        verify_installed(Paired::default(), Some(Err("boom".into()))),
        Ok(Paired {
            warning: Some(UNVERIFIED.into())
        })
    );
}

#[test]
fn the_installer_passing_on_a_paired_host_line_spends_the_code() {
    assert!(says_paired_host("==> paired host h1"));
    assert!(!says_paired_host("==> Installing"));
    assert!(!says_paired_host("refused: already paired host h1"));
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
            let done =
                format!(r#"{{"schemaVersion":1,"step":"done","status":"fail","exitCode":{exit}}}"#);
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

    /// An installer that writes `install.json` into its root (its last
    /// argument), naming `host_cli` (if any) as `hostCli`.
    fn writing_installer(dir: &Path, host_cli: Option<&Path>) -> InstallerTooling {
        let script = dir.join("installer.sh");
        let host_cli = host_cli
            .map(|host| format!(r#","hostCli":["sh","{}"]"#, host.display()))
            .unwrap_or_default();
        std::fs::write(
            &script,
            format!(
                "cat >/dev/null\nfor root; do :; done\nmkdir -p \"$root\"\nprintf '%s\\n' '{{\"role\":\"agent\",\"version\":\"1.2.3\"{host_cli}}}' > \"$root/install.json\"\necho '{{\"step\":\"install\",\"status\":\"log\",\"detail\":\"==> paired host h1\"}}'\necho '{{\"step\":\"done\",\"status\":\"ok\"}}'\n"
            ),
        )
        .unwrap();
        InstallerTooling {
            kind: InstallerKind::Sh,
            base_url: "https://example.invalid/download/".into(),
            install_root: dir.join("root"),
            fetch: Box::new(CopyFetch {
                source: script,
                urls: Default::default(),
            }),
        }
    }

    /// What `install.sh` leaves when pairing fails: `current` (with
    /// `mullion-host`) is linked, `install.json` isn't written yet.
    fn partial_then_exit_6(dir: &Path) -> InstallerTooling {
        let script = dir.join("partial.sh");
        std::fs::write(
            &script,
            format!(
                "cat >/dev/null\nfor root; do :; done\necho run >> '{}/runs'\nmkdir -p \"$root/current/dist/cli\"\n: > \"$root/current/dist/cli/host.mjs\"\necho '{{\"step\":\"install\",\"status\":\"fail\",\"detail\":\"pairing failed: invalid code\",\"exitCode\":6}}'\nexit 6\n",
                dir.display()
            ),
        )
        .unwrap();
        InstallerTooling {
            kind: InstallerKind::Sh,
            base_url: "https://example.invalid/download/".into(),
            install_root: dir.join("root"),
            fetch: Box::new(CopyFetch {
                source: script,
                urls: Default::default(),
            }),
        }
    }

    #[test]
    fn a_failed_installer_run_is_retried_by_the_installer() {
        let dir = temp_dir("partial");
        let tooling = LocalTooling {
            locator: Locator::new(vec![dir.join("root")]),
            observation: SharedObservation::default(),
            installer: partial_then_exit_6(&dir),
            deadline: PAIR_DEADLINE,
        };
        let first = tooling.pair("https://m.example.com", &code(), false, &mut |_| {});
        assert!(matches!(
            first,
            Err(ToolingError::Failed { exit_code: Some(6), ref message, .. }) if message.contains("open the link again")
        ));
        assert!(dir.join("root/current/dist/cli/host.mjs").exists());
        assert!(!dir.join("root/install.json").exists());
        // Not "update Mullion": the installer runs again.
        let preflight = tooling.preflight();
        assert_eq!(preflight.blocked, None);
        assert_eq!(
            preflight.installs_into,
            Some(dir.join("root").display().to_string())
        );
        let _ = tooling.pair("https://m.example.com", &code(), false, &mut |_| {});
        assert_eq!(read(&dir, "runs"), "run\nrun\n");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn local_tooling_verifies_an_install_through_its_status() {
        for (host_status, expect) in [
            (Some(README_STATUS.to_string()), "ok"),
            (
                Some(README_STATUS.replace("\"paired\": true", "\"paired\": false")),
                "not added",
            ),
            (None, "unverified"),
        ] {
            let dir = temp_dir("local-verify");
            let host = dir.join("host.sh");
            if let Some(status) = &host_status {
                std::fs::write(&host, format!("cat <<'EOF'\n{status}\nEOF\n")).unwrap();
            }
            let tooling = LocalTooling {
                locator: Locator::new(vec![dir.join("root")]),
                observation: SharedObservation::default(),
                installer: writing_installer(&dir, host_status.as_ref().map(|_| host.as_path())),
                deadline: PAIR_DEADLINE,
            };
            let result = tooling.pair("https://m.example.com", &code(), false, &mut |_| {});
            match expect {
                "ok" => assert_eq!(result, Ok(Paired::default())),
                "not added" => assert!(matches!(
                    result,
                    Err(ToolingError::Failed { ref message, .. }) if message == INSTALLED_NOT_ADDED
                )),
                _ => assert_eq!(
                    result,
                    Ok(Paired {
                        warning: Some(UNVERIFIED.into())
                    })
                ),
            }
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

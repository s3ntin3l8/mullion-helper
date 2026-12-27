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
        let json = README_STATUS.replacen('{', &format!(r#"{{"macosFullDiskAccess": {value},"#), 1);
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

use std::process::Command;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn health_distinguishes_a_long_sync_from_a_stalled_worker() {
    use postnaru::{
        config::Config,
        engine::Work,
        now,
        progress::{Feed, Frame},
        state::{self, State},
    };

    let dir = tempfile::tempdir().unwrap();
    let mut config: Config = toml::from_str(include_str!("../config.example.toml")).unwrap();
    config.naver_account = "source@naver.com".into();
    config.gmail_account = "dest@gmail.com".into();
    config.state_dir = dir.path().join("state");
    let path = dir.path().join("config.toml");
    std::fs::write(&path, toml::to_string(&config).unwrap()).unwrap();
    state::prepare_dir(&config.state_dir).unwrap();
    let lock = state::lock(&config.state_dir).unwrap();
    let state = State::create(&config.state_dir, &config).unwrap();
    state.set("active", "1").unwrap();
    let feed = Feed::open(&config.state_dir).unwrap();
    let healthy = || {
        Command::new(env!("CARGO_BIN_EXE_postnaru"))
            .arg("--config")
            .arg(&path)
            .arg("health")
            .env_clear()
            .env("NAVER_EMAIL", &config.naver_account)
            .env("GMAIL_EMAIL", &config.gmail_account)
            .output()
            .unwrap()
            .status
            .success()
    };
    let mut frame = Frame::default();
    assert!(!healthy());
    for step in [Work::DiscoverMailboxes, Work::Account] {
        frame.working(step, now());
        feed.publish(&frame);
        assert!(!healthy());
    }
    frame.working(Work::GmailRead, now());
    feed.publish(&frame);
    assert!(healthy()); // First sync, no previous success.
    state
        .set("last_success", &(now() - 3600).to_string())
        .unwrap();
    assert!(healthy()); // Restart with an old success and current progress.
    frame.working(Work::GmailRead, now() - 60);
    feed.publish(&frame);
    assert!(!healthy());
    state.set("last_success", &now().to_string()).unwrap();
    assert!(!healthy()); // Even a recent success cannot hide a new stalled operation.
    frame.working(Work::NaverRead, now());
    feed.publish(&frame);
    for code in ["network", "authentication"] {
        state.set("last_error", code).unwrap();
        assert!(!healthy());
    }
    state
        .set("last_success", &(now() - 3600).to_string())
        .unwrap();
    state.set("last_error", "").unwrap();
    frame.wait_until(now() + 60, None);
    feed.publish(&frame);
    assert!(!healthy());
    drop(feed);
    assert!(!healthy());
    state.set("last_success", &now().to_string()).unwrap();
    assert!(healthy());
    drop(lock);
    assert!(!healthy());
}

#[test]
fn activation_requires_operator_confirmation_before_credentials_or_new_state() {
    let dir = tempfile::tempdir().unwrap();
    let mut config: postnaru::config::Config =
        toml::from_str(include_str!("../config.example.toml")).unwrap();
    config.state_dir = dir.path().join("state");
    let path = dir.path().join("config.toml");
    std::fs::write(&path, toml::to_string(&config).unwrap()).unwrap();
    for args in [vec!["activate"], vec!["activate", "--if-needed"]] {
        let result = Command::new(env!("CARGO_BIN_EXE_postnaru"))
            .arg("--config")
            .arg(&path)
            .args(args)
            .env_clear()
            .env("NAVER_EMAIL", "source@naver.com")
            .env("GMAIL_EMAIL", "dest@gmail.com")
            .output()
            .unwrap();
        assert!(!result.status.success());
        let error = String::from_utf8(result.stderr).unwrap();
        assert!(
            error.contains("onboarding-confirmation-required"),
            "{error}"
        );
        assert!(!config.state_dir.exists());
    }
}

#[test]
fn read_only_check_rejects_another_account_or_partial_history_before_login() {
    use postnaru::{config::Config, state::State};

    let dir = tempfile::tempdir().unwrap();
    let mut config: Config = toml::from_str(include_str!("../config.example.toml")).unwrap();
    config.naver_account = "source@naver.com".into();
    config.gmail_account = "dest@gmail.com".into();
    config.state_dir = dir.path().join("state");
    let path = dir.path().join("config.toml");
    std::fs::write(&path, toml::to_string(&config).unwrap()).unwrap();
    let check = |destination: &str| {
        let output = Command::new(env!("CARGO_BIN_EXE_postnaru"))
            .arg("--config")
            .arg(&path)
            .arg("check")
            .env_clear()
            .env("NAVER_EMAIL", &config.naver_account)
            .env("GMAIL_EMAIL", destination)
            .output()
            .unwrap();
        assert!(!output.status.success());
        let json: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
        json["error"].as_str().unwrap().to_owned()
    };
    assert_eq!(check(&config.gmail_account), "naver-app-password-missing");
    assert!(!config.state_dir.exists());
    postnaru::state::prepare_dir(&config.state_dir).unwrap();
    let state = State::create(&config.state_dir, &config).unwrap();
    state.set("active", "1").unwrap();
    assert_eq!(check("other@gmail.com"), "account-or-transport-changed");
    assert_eq!(state.get("binding").unwrap(), Some(config.binding()));
    assert_eq!(check(&config.gmail_account), "naver-app-password-missing");
    state.set("active", "0").unwrap();
    state
        .db
        .execute(
            "INSERT INTO folders(name,epoch,next_uid,activated) VALUES ('INBOX',1,1,1)",
            [],
        )
        .unwrap();
    assert_eq!(check(&config.gmail_account), "activation-incomplete");
    assert_eq!(state.get("active").unwrap().as_deref(), Some("0"));
}

#[test]
fn an_active_pre_wizard_label_is_migrated_once_before_connecting() {
    use postnaru::{
        config::Config,
        state::{self, State},
    };
    let dir = tempfile::tempdir().unwrap();
    let mut config: Config = toml::from_str(include_str!("../config.example.toml")).unwrap();
    config.naver_account = "old@naver.com".into();
    config.gmail_account = "old@gmail.com".into();
    config.state_dir = dir.path().join("state");
    state::prepare_dir(&config.state_dir).unwrap();
    let state = State::create(&config.state_dir, &config).unwrap();
    state.set("active", "1").unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, toml::to_string(&config).unwrap()).unwrap();
    let cli = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_postnaru"));
        cmd.arg("--config")
            .arg(&path)
            .env_clear()
            .env("NAVER_EMAIL", &config.naver_account)
            .env("GMAIL_EMAIL", &config.gmail_account);
        cmd
    };
    for old_value in ["OldLabel", "ignored"] {
        let result = cli()
            .arg("once")
            .env("GMAIL_LABEL", old_value)
            .output()
            .unwrap();
        // A missing local password stops execution before either server can be contacted.
        assert!(!result.status.success());
        assert!(String::from_utf8_lossy(&result.stderr).contains("naver-app-password-missing"));
        assert_eq!(
            state.get("gmail_label").unwrap().as_deref(),
            Some("OldLabel")
        );
    }
    assert!(cli().arg("reset-onboarding").status().unwrap().success());
    assert!(state.get("gmail_label").unwrap().is_none());
    let reset_label = cli()
        .arg("label")
        .env("GMAIL_LABEL", "OldLabel")
        .output()
        .unwrap();
    assert!(reset_label.status.success());
    assert_eq!(
        String::from_utf8(reset_label.stdout).unwrap().trim(),
        "Gmail 라벨  PostNaru"
    );
}

#[test]
fn imap_setup_uses_both_env_accounts_and_passwords_without_contacting_mailboxes() {
    for (key, value, expected) in [
        (
            "GMAIL_APP_PASSWORD",
            "aaaa bbbb\u{00a0}cccc\u{202f}dddd",
            None,
        ),
        ("NAVER_EMAIL", "", Some("naver-email-missing")),
        ("GMAIL_EMAIL", "", Some("gmail-email-missing")),
        ("NAVER_APP_PASSWORD", "", Some("naver-app-password-missing")),
        ("GMAIL_APP_PASSWORD", "", Some("gmail-app-password-missing")),
        // A fresh installation chooses its label in the wizard, even if an old .env remains.
        ("GMAIL_LABEL", "old invalid label", None),
        ("INITIAL_IMPORT", "", None),
        ("INITIAL_IMPORT", "unread", None),
        ("INITIAL_IMPORT", "count:1", None),
        ("INITIAL_IMPORT", "days:30", None),
        ("INITIAL_IMPORT", "since:2028-02-29", None),
        ("INITIAL_IMPORT", "count:0", Some("initial-import-invalid")),
        ("INITIAL_IMPORT", "days:-1", Some("initial-import-invalid")),
        (
            "INITIAL_IMPORT",
            "since:2026-02-29",
            Some("initial-import-invalid"),
        ),
        (
            "INITIAL_IMPORT",
            "since:2026-2-1",
            Some("initial-import-invalid"),
        ),
        ("INITIAL_IMPORT", "all", Some("initial-import-invalid")),
        ("NAVER_EXTRA_FOLDERS", "", None),
        (
            "NAVER_EXTRA_FOLDERS",
            r#"["업무", "A&B", "inbox", "카페"]"#,
            None,
        ),
        (
            "NAVER_EXTRA_FOLDERS",
            "업무",
            Some("naver-extra-folders-invalid"),
        ),
        (
            "NAVER_EXTRA_FOLDERS",
            r#"[" "]"#,
            Some("naver-extra-folders-invalid"),
        ),
        (
            "NAVER_EXTRA_FOLDERS",
            r#"["a\nb"]"#,
            Some("naver-extra-folders-invalid"),
        ),
        (
            "GMAIL_APP_PASSWORD",
            "too short",
            Some("gmail-app-password-invalid"),
        ),
    ] {
        let result = Command::new(env!("CARGO_BIN_EXE_postnaru"))
            .args(["--config", "config.example.toml", "check-config"])
            .env_clear()
            .envs([
                ("NAVER_EMAIL", "synthetic@naver.com"),
                ("NAVER_APP_PASSWORD", "synthetic#$naver"),
                ("GMAIL_EMAIL", "synthetic@gmail.com"),
                ("GMAIL_APP_PASSWORD", "aaaabbbbccccdddd"),
            ])
            .env(key, value)
            .output()
            .unwrap();
        match expected {
            Some(code) => {
                assert!(!result.status.success());
                assert_eq!(
                    String::from_utf8(result.stderr).unwrap().trim(),
                    format!(r#"{{"error":"{code}"}}"#)
                );
            }
            None => {
                assert!(result.status.success());
                assert_eq!(result.stdout, b"{\"config\":\"valid\"}\n");
            }
        }
    }
}

#[test]
fn diagnostics_offer_human_messages_without_breaking_automation_or_showing_secrets() {
    let dir = tempfile::tempdir().unwrap();
    let mut config: postnaru::config::Config =
        toml::from_str(include_str!("../config.example.toml")).unwrap();
    config.state_dir = dir.path().join("empty");
    let path = dir.path().join("config.toml");
    std::fs::write(&path, toml::to_string(&config).unwrap()).unwrap();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_postnaru"))
            .arg("--config")
            .arg(&path)
            .args(args)
            .env_clear()
            .env("NAVER_EMAIL", "source@naver.com")
            .env("GMAIL_EMAIL", "dest@gmail.com")
            .env("NAVER_APP_PASSWORD", "private-example")
            .env("GMAIL_APP_PASSWORD", "invalid-example")
            .output()
            .unwrap()
    };
    for (cmd, code, hint) in [
        (
            "check-config",
            "gmail-app-password-invalid",
            "Google 앱 비밀번호",
        ),
        ("status", "state-missing-restore-required", "백업"),
    ] {
        let human = run(&[cmd, "--human"]);
        let msg = String::from_utf8(human.stderr).unwrap();
        assert!(
            !human.status.success() && msg.contains(code) && msg.contains(hint),
            "{msg}"
        );
        assert!(!msg.contains("example") && !msg.contains("dest@gmail"));
        let json = run(&[cmd, "--json"]);
        assert!(!json.status.success());
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&json.stderr).unwrap(),
            serde_json::json!({"error":code})
        );
        assert_eq!(run(&[cmd]).stderr, json.stderr);
    }
    let recovery = run(&["recover"]);
    assert!(!recovery.status.success());
    assert!(
        String::from_utf8(recovery.stderr)
            .unwrap()
            .contains("recovery-terminal-required")
    );
    assert!(!config.state_dir.exists());
}

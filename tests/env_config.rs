use std::process::Command;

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

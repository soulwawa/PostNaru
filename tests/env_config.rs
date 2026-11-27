use std::process::Command;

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
        ("GMAIL_LABEL", "", None),
        ("GMAIL_LABEL", "Naver", None),
        ("GMAIL_LABEL", "INBOX", Some("gmail-label-invalid")),
        ("GMAIL_LABEL", "bad label", Some("gmail-label-invalid")),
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

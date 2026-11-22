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

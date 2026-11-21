use crate::{
    error::{Error, Result},
    hash,
};
use serde::Deserialize;
use std::{
    collections::HashSet,
    fs,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Default, Deserialize, serde::Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum GmailTransport {
    #[default]
    Api,
    Imap,
}

#[derive(Clone, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub naver_account: String,
    pub gmail_account: String,
    pub folders: Vec<String>,
    pub gmail_label: String,
    pub state_dir: PathBuf,
    pub naver_password_file: PathBuf,
    #[serde(default)]
    pub gmail_transport: GmailTransport,
    #[serde(default)]
    pub gmail_oauth_file: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gmail_password_file: Option<PathBuf>,
    pub poll_seconds: u64,
    pub max_copies_per_cycle: usize,
    pub max_message_bytes: usize,
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let c: Self =
            toml::from_str(&fs::read_to_string(path)?).map_err(|_| Error("config-invalid"))?;
        c.validate()?;
        Ok(c)
    }
    pub fn validate(&self) -> Result<()> {
        let safe = |s: &str| !s.is_empty() && !s.chars().any(char::is_control);
        if !safe(&self.naver_account)
            || !self.naver_account.ends_with("@naver.com")
            || !safe(&self.gmail_account)
            || !self.gmail_account.contains('@')
            || self.folders.is_empty()
            || self.folders.len() > 20
            || self.folders.iter().any(|f| !safe(f) || !f.is_ascii())
            || self.folders.iter().collect::<HashSet<_>>().len() != self.folders.len()
            || !safe(&self.gmail_label)
            || self.gmail_label.len() > 100
            || self.poll_seconds < 30
            || self.poll_seconds > 86400
            || self.max_copies_per_cycle == 0
            || self.max_copies_per_cycle > 100
            || self.max_message_bytes < 1024
            || self.max_message_bytes > 25_000_000
            || !self.state_dir.is_absolute()
            || !self.naver_password_file.is_absolute()
            || match self.gmail_transport {
                GmailTransport::Api => !self.gmail_oauth_file.is_absolute(),
                GmailTransport::Imap => {
                    !self
                        .gmail_password_file
                        .as_ref()
                        .is_some_and(|p| p.is_absolute())
                        || !valid_imap_label(&self.gmail_label)
                }
            }
        {
            return Err(Error("config-invalid"));
        }
        Ok(())
    }
    pub fn binding(&self) -> String {
        hash(
            format!(
                "naver-imap\0{}\0{}\0{}\0{}",
                self.naver_account,
                match self.gmail_transport {
                    GmailTransport::Api => "gmail-api",
                    GmailTransport::Imap => "gmail-imap",
                },
                self.gmail_account.to_lowercase(),
                self.gmail_label
            )
            .as_bytes(),
        )
    }
}

pub(crate) fn valid_imap_label(name: &str) -> bool {
    // shortcut: ASCII labels only for the IMAP trial; add modified UTF-7 when needed.
    !name.is_empty()
        && name.len() <= 100
        && !name.eq_ignore_ascii_case("INBOX")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub fn secret(path: &Path) -> Result<String> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file() || meta.permissions().mode() & 0o077 != 0 || meta.len() > 16384 {
        return Err(Error("secret-permissions-or-size"));
    }
    fs::read_to_string(path).map_err(Into::into)
}

pub fn private_write_new(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    fs::File::open(path.parent().ok_or(Error("invalid-path"))?)?.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_api_config_keeps_binding_and_imap_requires_its_own_secret_path() {
        let mut config: Config = toml::from_str(include_str!("../config.example.toml")).unwrap();
        config.validate().unwrap();
        let original = hash(
            format!(
                "naver-imap\0{}\0gmail-api\0{}\0{}",
                config.naver_account,
                config.gmail_account.to_lowercase(),
                config.gmail_label
            )
            .as_bytes(),
        );
        assert_eq!(config.binding(), original);
        config.gmail_transport = GmailTransport::Imap;
        assert!(config.validate().is_err());
        config.gmail_password_file = Some("/run/secrets/gmail-app-password".into());
        config.gmail_oauth_file = PathBuf::new();
        config.validate().unwrap();
        assert_ne!(config.binding(), original);
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        crate::state::prepare_dir(&state).unwrap();
        let db = crate::state::State::create(&state, &original).unwrap();
        drop(db);
        assert!(crate::state::State::open(&state, &config.binding(), false).is_err());
        config.gmail_password_file = Some("relative".into());
        assert!(config.validate().is_err());
    }

    #[test]
    fn imap_rejects_system_labels_and_command_injection() {
        for name in [
            "",
            "INBOX",
            "inbox",
            "[Gmail]/Trash",
            "a\r\nDELETE INBOX",
            "a\"b",
            "a/b",
            "한글",
            "a&b",
        ] {
            assert!(!valid_imap_label(name), "{name:?}");
        }
        assert!(valid_imap_label("PostNaru-INBOX-Test-IMAP_1"));
    }
}

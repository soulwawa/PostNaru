use crate::{
    error::{Error, Result},
    hash,
};
use base64::{Engine, engine::general_purpose::STANDARD_NO_PAD};
use chrono::NaiveDate;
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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InitialImport {
    #[default]
    NewOnly,
    Unread,
    Count(u32),
    Days(u32),
    Since(i64),
}

impl InitialImport {
    pub fn description(self) -> Result<String> {
        Ok(match self {
            Self::NewOnly => "새 메일부터".into(),
            Self::Unread => "현재 안 읽은 메일".into(),
            Self::Count(n) => format!("최근 {n}통"),
            Self::Days(n) => format!("최근 {n}일"),
            Self::Since(start) => {
                let date = start
                    .checked_add(9 * 3600)
                    .and_then(|t| chrono::DateTime::from_timestamp(t, 0))
                    .ok_or(Error("initial-import-invalid"))?
                    .date_naive();
                format!("{date}부터 (한국 시간)")
            }
        })
    }
}

impl std::str::FromStr for InitialImport {
    type Err = Error;

    fn from_str(value: &str) -> Result<Self> {
        let value = value.trim();
        if value.is_empty() {
            return Ok(Self::NewOnly);
        }
        if value == "unread" {
            return Ok(Self::Unread);
        }
        let invalid = Error("initial-import-invalid");
        let (mode, arg) = value.split_once(':').ok_or(invalid)?;
        match mode {
            "count" | "days" => {
                let n: u32 = arg.parse().map_err(|_| invalid)?;
                if n == 0 || !arg.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(invalid);
                }
                Ok(if mode == "count" {
                    Self::Count(n)
                } else {
                    Self::Days(n)
                })
            }
            "since" => {
                let date = NaiveDate::parse_from_str(arg, "%Y-%m-%d").map_err(|_| invalid)?;
                if arg.len() != 10 || date.to_string() != arg {
                    return Err(invalid);
                }
                // The public date format denotes midnight in Korea (UTC+09:00).
                let midnight = date.and_hms_opt(0, 0, 0).ok_or(invalid)?;
                Ok(Self::Since(midnight.and_utc().timestamp() - 9 * 3600))
            }
            _ => Err(invalid),
        }
    }
}

#[derive(Clone, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub naver_account: String,
    #[serde(default)]
    pub gmail_account: String,
    pub folders: Vec<String>,
    #[serde(default)]
    pub smart_folders: bool,
    #[serde(skip)]
    pub extra_folders: Vec<String>,
    #[serde(default = "default_gmail_label")]
    pub gmail_label: String,
    #[serde(skip)]
    pub gmail_label_override: Option<String>,
    pub state_dir: PathBuf,
    pub naver_password_file: Option<PathBuf>,
    #[serde(default)]
    pub gmail_transport: GmailTransport,
    #[serde(default)]
    pub gmail_oauth_file: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gmail_password_file: Option<PathBuf>,
    pub poll_seconds: u64,
    pub max_copies_per_cycle: usize,
    pub max_message_bytes: usize,
    #[serde(skip)]
    pub initial_import: InitialImport,
    #[serde(skip)]
    pub sync_existing_read: bool,
    #[serde(skip)]
    pub trash: crate::trash::Settings,
}

pub const DEFAULT_GMAIL_LABEL: &str = "PostNaru";
pub const SMART_FOLDERS: [&str; 4] = ["청구·결제", "프로모션", "SNS", "카페"];

/// IMAP4rev1 mailbox names use modified UTF-7. SQLite keeps the same wire names as before.
pub fn mailbox_name(name: &str) -> String {
    if name.eq_ignore_ascii_case("INBOX") || name == "받은메일함" {
        return "INBOX".into();
    }
    let mut wire = String::new();
    let flush = |wire: &mut String, shifted: &mut Vec<u8>| {
        if !shifted.is_empty() {
            wire.push('&');
            wire.push_str(&STANDARD_NO_PAD.encode(shifted.as_slice()).replace('/', ","));
            wire.push('-');
            shifted.clear();
        }
    };
    let mut shifted = Vec::new();
    for ch in name.chars() {
        if ch.is_ascii() {
            flush(&mut wire, &mut shifted);
            wire.push(ch);
            if ch == '&' {
                wire.push('-');
            }
        } else {
            for unit in ch.encode_utf16(&mut [0; 2]) {
                shifted.extend_from_slice(&unit.to_be_bytes());
            }
        }
    }
    flush(&mut wire, &mut shifted);
    wire
}

fn default_gmail_label() -> String {
    DEFAULT_GMAIL_LABEL.into()
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let mut c: Self =
            toml::from_str(&fs::read_to_string(path)?).map_err(|_| Error("config-invalid"))?;
        match std::env::var("INITIAL_IMPORT") {
            Ok(value) => c.initial_import = value.parse()?,
            Err(std::env::VarError::NotPresent) => (),
            Err(std::env::VarError::NotUnicode(_)) => return Err(Error("initial-import-invalid")),
        }
        if let Some(value) = std::env::var_os("NAVER_EXTRA_FOLDERS") {
            let invalid = Error("naver-extra-folders-invalid");
            let value = value.to_str().ok_or(invalid)?.trim();
            if !value.is_empty() {
                c.extra_folders = serde_json::from_str(value).map_err(|_| invalid)?;
            }
            for name in &c.extra_folders {
                if name.trim().is_empty() || name.chars().any(char::is_control) {
                    return Err(invalid);
                }
                let wire = mailbox_name(name);
                if !c.folders.iter().any(|name| {
                    *name == wire || wire == "INBOX" && name.eq_ignore_ascii_case(&wire)
                }) {
                    c.folders.push(wire);
                }
            }
        }
        if c.uses_env_credentials() {
            c.naver_account = required_env("NAVER_EMAIL", "naver-email-missing")?;
            c.gmail_account = required_env("GMAIL_EMAIL", "gmail-email-missing")?;
        }
        c.validate()?;
        Ok(c)
    }
    pub fn copy_label(&self) -> Option<&str> {
        let label = self
            .gmail_label_override
            .as_deref()
            .unwrap_or(&self.gmail_label);
        (!label.is_empty()).then_some(label)
    }
    pub(crate) fn can_sync_existing_read(&self) -> bool {
        self.gmail_transport == GmailTransport::Imap
            && self.initial_import != InitialImport::NewOnly
    }
    pub fn display_folder<'a>(&'a self, wire: &'a str) -> &'a str {
        if wire.eq_ignore_ascii_case("INBOX") {
            return "받은메일함";
        }
        SMART_FOLDERS
            .into_iter()
            .chain(self.extra_folders.iter().map(String::as_str))
            .find(|name| mailbox_name(name) == wire)
            .unwrap_or(wire)
    }
    pub fn uses_env_credentials(&self) -> bool {
        self.gmail_transport == GmailTransport::Imap
            && self.naver_password_file.is_none()
            && self.gmail_password_file.is_none()
    }
    pub fn validate(&self) -> Result<()> {
        let safe = |s: &str| !s.is_empty() && !s.chars().any(char::is_control);
        self.validate_label(self.copy_label().unwrap_or(""))?;
        let credential_files = self
            .naver_password_file
            .as_deref()
            .is_some_and(Path::is_absolute)
            && match self.gmail_transport {
                GmailTransport::Api => self.gmail_oauth_file.is_absolute(),
                GmailTransport::Imap => self
                    .gmail_password_file
                    .as_deref()
                    .is_some_and(Path::is_absolute),
            };
        if !safe(&self.naver_account)
            || !self.naver_account.ends_with("@naver.com")
            || !safe(&self.gmail_account)
            || !self.gmail_account.contains('@')
            || self.folders.is_empty()
            || self.folders.len() > 20
            || self.folders.iter().any(|f| !safe(f) || !f.is_ascii())
            || self.folders.iter().collect::<HashSet<_>>().len() != self.folders.len()
            || self.poll_seconds < 30
            || self.poll_seconds > 86400
            || self.max_copies_per_cycle == 0
            || self.max_copies_per_cycle > 100
            || self.max_message_bytes < 1024
            || self.max_message_bytes > 25_000_000
            || !self.state_dir.is_absolute()
            || !(self.uses_env_credentials() || credential_files)
        {
            return Err(Error("config-invalid"));
        }
        Ok(())
    }
    pub fn validate_label(&self, label: &str) -> Result<()> {
        if !label.is_empty()
            && (label.len() > 100
                || label.chars().any(char::is_control)
                || (self.gmail_transport == GmailTransport::Imap && !valid_imap_label(label)))
        {
            return Err(Error("gmail-label-invalid"));
        }
        Ok(())
    }
    fn account_identity(&self) -> String {
        format!(
            "naver-imap\0{}\0{}\0{}",
            self.naver_account,
            match self.gmail_transport {
                GmailTransport::Api => "gmail-api",
                GmailTransport::Imap => "gmail-imap",
            },
            self.gmail_account.to_lowercase()
        )
    }
    pub fn binding(&self) -> String {
        hash(self.account_identity().as_bytes())
    }
    pub(crate) fn legacy_label(&self, binding: &str) -> Option<&str> {
        // A v1 database stored only a hash of the accounts, transport and original label.
        let accounts = self.account_identity();
        [
            Some(self.gmail_label.as_str()),
            self.copy_label(),
            Some(DEFAULT_GMAIL_LABEL),
        ]
        .into_iter()
        .flatten()
        .find(|label| {
            !label.is_empty() && hash(format!("{accounts}\0{label}").as_bytes()) == binding
        })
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

fn required_env(key: &str, missing: &'static str) -> Result<String> {
    std::env::var(key)
        .ok()
        .filter(|v| !v.is_empty())
        .ok_or(Error(missing))
}

pub(crate) fn app_password(
    path: Option<&Path>,
    key: &str,
    missing: &'static str,
) -> Result<String> {
    match path {
        Some(path) => Ok(secret(path)?.trim_end_matches(['\r', '\n']).to_owned()),
        None => required_env(key, missing),
    }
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
    fn mailbox_names_use_imap_modified_utf7_for_display_names() {
        assert_eq!(mailbox_name("inbox"), "INBOX");
        assert_eq!(mailbox_name("받은메일함"), "INBOX");
        assert_eq!(mailbox_name("청구·결제"), "&zK2tbAC3rLDIHA-");
        assert_eq!(mailbox_name("프로모션"), "&1QS4XLqowVg-");
        assert_eq!(mailbox_name("카페"), "&znTTmA-");
        assert_eq!(mailbox_name("A&B/업무,🦀"), "A&-B/&xcW7NA-,&2D7dgA-");
    }

    #[test]
    fn legacy_binding_requires_matching_accounts_transport_and_original_label() {
        let mut config: Config = toml::from_str(
            r#"
            naver_account = "synthetic@naver.com"
            gmail_account = "synthetic@gmail.com"
            naver_password_file = "/private/naver"
            gmail_oauth_file = "/private/oauth"
            folders = ["INBOX"]
            gmail_label = "PostNaru"
            state_dir = "/state"
            poll_seconds = 60
            max_copies_per_cycle = 25
            max_message_bytes = 25000000
        "#,
        )
        .unwrap();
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
        let api = config.clone();
        assert_eq!(config.legacy_label(&original), Some("PostNaru"));
        config.gmail_label_override = Some("Naver".into());
        assert_eq!(config.copy_label(), Some("Naver"));
        assert_eq!(config.binding(), api.binding());
        assert_eq!(config.legacy_label(&original), Some("PostNaru"));
        config.gmail_transport = GmailTransport::Imap;
        assert!(config.validate().is_err());
        config.gmail_password_file = Some("/run/secrets/gmail-app-password".into());
        config.gmail_oauth_file = PathBuf::new();
        config.validate().unwrap();
        assert_ne!(config.binding(), api.binding());
        assert_eq!(config.legacy_label(&original), None);
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        crate::state::prepare_dir(&state).unwrap();
        let db = crate::state::State::create(&state, &api).unwrap();
        db.set("active", "1").unwrap();
        drop(db);
        assert!(crate::state::State::open(&state, &config, false).is_err());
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

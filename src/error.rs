use std::fmt;

pub type Result<T> = std::result::Result<T, Error>;

// Only fixed codes reach logs: provider errors can contain credentials or mail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Error(pub &'static str);

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        if e.raw_os_error() == Some(28) {
            Self("storage-full")
        } else {
            Self("local-io")
        }
    }
}
impl From<rusqlite::Error> for Error {
    fn from(e: rusqlite::Error) -> Self {
        use rusqlite::ErrorCode;
        match e.sqlite_error_code() {
            Some(ErrorCode::DiskFull) => Self("storage-full"),
            Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase) => Self("state-corrupt"),
            _ => Self("state-write-or-read-failed"),
        }
    }
}

impl Error {
    pub fn fatal(self) -> bool {
        matches!(
            self.0,
            "storage-full" | "state-corrupt" | "state-write-or-read-failed"
        )
    }
    pub fn delay(self, attempts: u32) -> i64 {
        if matches!(self.0, "authentication" | "permission" | "capacity") {
            3600
        } else {
            (30_i64 * 2_i64.pow(attempts.min(7))).min(3600)
        }
    }
}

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
    pub fn timeout_at(self, phase: &'static str) -> Self {
        if self.0 == "network-timeout" {
            Self(phase)
        } else {
            self
        }
    }
    pub fn progress_message(self) -> &'static str {
        match self.0 {
            "authentication" => "계정 인증 실패",
            "permission" => "계정 접근 권한 부족",
            "capacity" => "Gmail 저장 용량 부족",
            "rate-limit" => "계정 요청 한도 도달",
            "gmail-original-search-timeout" => "Gmail 기존 메일 검색 시간 초과",
            "gmail-label-timeout" => "Gmail 라벨 확인 시간 초과",
            "gmail-recovery-timeout" => "이전 Gmail 전송 결과 조회 시간 초과",
            "gmail-insert-timeout" => "Gmail 전송 응답 시간 초과",
            "gmail-verification-timeout" => "Gmail 전송 결과 확인 시간 초과",
            "gmail-read-timeout" => "Gmail 읽음 상태 조회 시간 초과",
            "naver-fetch-timeout" => "네이버 원문 조회 시간 초과",
            "naver-read-timeout" => "네이버 읽음 반영 응답 시간 초과",
            "gmail-account-check-timeout" => "Gmail 계정 연결 시간 초과",
            "naver-mailbox-timeout" => "네이버 메일함 조회 시간 초과",
            "existing-mail-in-spam-or-trash" => "Gmail 스팸함·휴지통에서 발견해 이 메일만 보류",
            code => code,
        }
    }
    pub fn blocks_account(self) -> bool {
        matches!(
            self.0,
            "authentication" | "permission" | "rate-limit" | "capacity"
        )
    }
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

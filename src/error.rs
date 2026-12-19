use std::{borrow::Cow, fmt};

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
    pub fn progress_message(self) -> Cow<'static, str> {
        match self.description() {
            Some(text) => text.into(),
            None => format!("이번 작업을 마치지 못했습니다. 진단 코드 {}", self.0).into(),
        }
    }
    pub(crate) fn description(self) -> Option<&'static str> {
        Self::explain(self.0)
    }
    /// Saved codes may predate this binary. Never print arbitrary database text.
    pub fn explain(code: &str) -> Option<&'static str> {
        Some(match code {
            "recovery-terminal-required" => {
                "터미널에서 docker compose run --rm bridge recover 를 실행하세요."
            }
            "recovery-imap-only" => {
                "한 통씩 복구하는 기능은 Gmail IMAP 연결에서만 사용할 수 있습니다."
            }
            "recovery-invalid-choice" => "목록에서 복구할 메일의 번호를 하나만 선택하세요.",
            "recovery-file-too-large" => {
                "원문을 첨부한 메일이 크기 제한을 넘습니다. 네이버에서 원본을 확인하세요."
            }
            "source-missing" => "네이버의 원래 메일함에서 이 메일을 찾지 못했습니다.",
            "source-content-changed" => {
                "네이버 메일의 원문 또는 수신 시각이 바뀌어 처리를 멈췄습니다."
            }
            "state-missing-restore-required" => {
                "연동 이력을 찾을 수 없습니다. 처음이라면 ./scripts/start.sh를 실행하세요. 기존 설치라면 사용하던 볼륨과 백업을 확인하세요."
            }
            "account-or-transport-changed" | "account-or-label-changed" => {
                "저장된 연동 설정과 현재 계정 또는 연결 방식이 다릅니다. 기존 이력을 지우지 말고 이전 설정을 확인하세요."
            }
            "state-identity-mismatch" => {
                "연동 기록과 설치 정보가 서로 다릅니다. 같은 백업에서 두 파일을 함께 복원하세요."
            }
            "activation-incomplete" | "onboarding-confirmation-required" => {
                "연동 설정이 끝나지 않았습니다. ./scripts/start.sh에서 시작을 확인하세요."
            }
            "cycle-has-pending-problems" => {
                "처리 결과를 확인하지 못한 작업이 있습니다. 진행 화면에서 Enter를 눌러 확인하세요."
            }
            "local-io" => {
                "로컬 파일을 열거나 저장할 수 없습니다. 파일 경로와 접근 권한을 확인하세요."
            }
            "state-directory-permissions" | "secret-permissions-or-size" => {
                "설정 파일이나 연동 이력 폴더의 소유자와 접근 권한을 확인하세요."
            }
            "gmail-label-invalid" => {
                "Gmail 라벨에는 영문, 숫자, 하이픈, 밑줄을 사용할 수 있습니다. INBOX는 사용할 수 없습니다."
            }
            "gmail-append-not-sent" => {
                "Gmail이 메일을 받을 준비가 되기 전에 전송이 중단됐습니다. 자동으로 다시 보냅니다."
            }
            "gmail-append-rejected" => {
                "Gmail이 메일 저장을 거절했습니다. 자동으로 다시 보냅니다. 계속 실패하면 Gmail 저장 공간을 확인하세요."
            }
            "imap-rejected" | "imap-protocol" => {
                "메일 서버가 요청을 처리하지 못했습니다. 연결 상태와 메일함 설정을 확인하세요."
            }
            "naver-review-timeout" => {
                "네이버 휴지통 조회 시간이 길어졌습니다. 다음 확인 때 다시 조회합니다."
            }
            "monitor-terminal-required" => "진행 화면은 터미널에서 열어 주세요.",
            "monitor-unavailable" => "실행 중인 동기화의 진행 화면에 연결할 수 없습니다.",
            "monitor-disconnected" => "진행 화면 연결이 끊겨 현재 연동 상태를 확인할 수 없습니다.",
            "monitor-stopped" => {
                "연동이 중지되었습니다. ./scripts/start.sh 로 이어서 시작할 수 있습니다."
            }
            "gmail-authentication" => {
                "Gmail에 로그인하지 못했습니다. .env에서 GMAIL_EMAIL과 GMAIL_APP_PASSWORD를 확인하세요. Google에서 발급한 앱 비밀번호로 로그인해야 합니다."
            }
            "naver-authentication" => {
                "네이버 메일에 로그인하지 못했습니다. 네이버 메일의 IMAP 사용 설정과 .env의 NAVER_EMAIL, NAVER_APP_PASSWORD를 확인하세요."
            }
            "gmail-email-missing" => ".env에 Gmail 주소(GMAIL_EMAIL)를 입력하세요.",
            "naver-email-missing" => ".env에 네이버 주소(NAVER_EMAIL)를 입력하세요.",
            "gmail-app-password-missing" | "gmail-app-password-invalid" => {
                ".env의 GMAIL_APP_PASSWORD에 Google 앱 비밀번호 16자리를 입력하세요. 네 글자마다 있는 공백은 그대로 두셔도 됩니다."
            }
            "naver-app-password-missing" => {
                ".env의 NAVER_APP_PASSWORD에 네이버 앱 비밀번호를 입력하세요."
            }
            "naver-extra-folders-invalid" => {
                ".env의 NAVER_EXTRA_FOLDERS에 개인 메일함 이름을 JSON 배열로 입력하세요."
            }
            "naver-folder-not-receiving" => {
                "네이버의 개인 메일함 목록을 확인하세요. 휴지통, 스팸함, 보낸메일함 등 특수 메일함은 연동할 수 없습니다."
            }
            "naver-folder-unavailable" => {
                "네이버에서 선택한 메일함을 찾을 수 없습니다. 메일함 이름과 IMAP 공개 설정을 확인하세요."
            }
            "gmail-imap-special-folders-missing" => {
                "Gmail 전체보관함, 스팸함, 휴지통 중 확인할 수 없는 메일함이 있습니다. Gmail 설정에서 각 라벨의 IMAP 표시를 확인하세요."
            }
            "config-invalid" => {
                "계정 주소와 설정 형식을 확인하세요. 네이버 주소는 @naver.com까지 입력하세요."
            }
            "initial-import-invalid" => {
                ".env의 INITIAL_IMPORT 값을 확인하세요. 새 메일부터 받으려면 값을 비워 두세요."
            }
            "authentication" => {
                "메일 계정에 로그인하지 못했습니다. 계정 주소와 인증 정보를 확인해 주세요."
            }
            "permission" => {
                "메일 서버가 접근을 거부했습니다. 계정의 메일 접근 권한을 확인해 주세요."
            }
            "capacity" => "Gmail 저장 공간이 가득 찼습니다. 여유 공간을 확보해 주세요.",
            "rate-limit" => "메일 서버의 요청 한도에 도달했습니다.",
            "network" => "메일 서버에 연결하지 못했습니다. 인터넷 연결을 확인하세요.",
            "network-timeout" => "메일 서버가 제한 시간 안에 응답하지 않았습니다.",
            "provider-transient" => "메일 서버에서 일시적인 오류가 발생했습니다.",
            "tls" => "메일 서버와 보안 연결을 맺지 못했습니다.",
            "storage-full" => "동기화 기록을 저장할 디스크 공간이 부족합니다.",
            "state-corrupt" => "저장된 동기화 기록이 손상되었습니다.",
            "state-write-or-read-failed" => "동기화 기록을 읽거나 저장할 수 없습니다.",
            "instance-locked" => "같은 동기화 기록을 사용하는 작업이 이미 실행 중입니다.",
            "gmail-imap-capability-unconfirmed" => {
                "Gmail에서 메일과 라벨을 확인하는 데 필요한 응답을 받지 못했습니다."
            }
            "gmail-imap-extension-missing" => {
                "이번 Gmail 연결에서는 메일과 라벨을 확인할 수 없었습니다."
            }
            "gmail-original-search-timeout" => {
                "Gmail 응답이 늦어 기존 메일 검색을 마치지 못했습니다."
            }
            "gmail-label-timeout" => "Gmail 응답이 늦어 라벨을 확인하지 못했습니다.",
            "gmail-recovery-timeout" | "gmail-verification-timeout" => {
                "Gmail 응답이 늦어 이전에 보낸 메일의 도착 여부를 확인하지 못했습니다."
            }
            "gmail-insert-timeout" => "Gmail에서 메일 전송 결과를 제시간에 받지 못했습니다.",
            "gmail-before-append-timeout" => {
                "Gmail에 메일을 보내기 전 연결 또는 받은편지함 확인 시간이 초과됐습니다."
            }
            "gmail-append-response-timeout" => {
                "Gmail에 메일 추가를 요청한 뒤 응답 시간이 초과됐습니다. 도착 여부를 다시 확인합니다."
            }
            "gmail-appended-lookup-timeout" => {
                "Gmail이 메일 추가를 확인했습니다. 전송한 원문을 대조하던 중 시간이 초과됐습니다."
            }
            "gmail-appended-label-timeout" => {
                "Gmail에서 원문을 확인했습니다. 라벨을 적용하고 결과를 확인하던 중 시간이 초과됐습니다."
            }
            "gmail-read-timeout" => "Gmail 응답이 늦어 메일을 읽었는지 확인하지 못했습니다.",
            "naver-fetch-timeout" => "네이버 응답이 늦어 메일 원문을 가져오지 못했습니다.",
            "naver-before-write-timeout" => {
                "네이버 원본을 확인하다 시간이 초과됐습니다. 변경 요청을 보내기 전이어서 자동으로 다시 시도합니다."
            }
            "naver-trash-unavailable" => {
                "네이버에서 휴지통이나 메일 이동 기능을 사용할 수 없습니다."
            }
            "seen-not-permanent" => {
                "네이버가 이 메일함에 읽음 상태를 저장할 수 없다고 응답했습니다."
            }
            "reconciliation-incomplete" => {
                "메일 목록을 끝까지 확인하지 못했습니다. 잠시 뒤 다시 시도해 주세요."
            }
            "initial-list-incomplete" => {
                "네이버 메일 목록을 모두 확인하지 못해 이번 설정을 저장하지 않았습니다. 잠시 뒤 다시 시작해 주세요."
            }
            "naver-trash-timeout" | "trash-write-uncertain" => {
                "네이버에서 휴지통 처리 결과를 확인하지 못했습니다. 원본 상태를 확인해 주세요."
            }
            "trash-no-longer-eligible" => {
                "미리보기 이후 메일 상태나 적용 범위가 달라 해당 메일을 건너뛰었습니다."
            }
            "naver-read-timeout" | "read-write-outcome-unknown" => {
                "읽음 요청의 응답을 받지 못했습니다. 다음 동기화 때 네이버 원본이 읽음 상태인지 확인합니다."
            }
            "gmail-account-check-timeout" => "Gmail 응답이 늦어 계정 연결을 확인하지 못했습니다.",
            "naver-mailbox-timeout" => "네이버 응답이 늦어 메일함을 확인하지 못했습니다.",
            "existing-mail-in-spam-or-trash" => GMAIL_SKIPPED,
            "existing-original-mismatch" => {
                "같은 메일 ID로 찾은 Gmail 메일의 내용이 네이버 원문과 다릅니다."
            }
            "existing-multiple-matches" => {
                "Gmail에 같은 메일 ID가 여러 개 있어 어느 메일과 연결할지 확인할 수 없습니다."
            }
            "copy-outcome-unknown" => {
                "Gmail에 메일이 도착했는지 확인 중입니다. 중복을 막기 위해 자동으로 다시 보내지 않습니다."
            }
            "copy-label-unverified" => {
                "Gmail에서 찾은 메일 1통의 라벨을 확인하지 못했습니다. 재전송 없이 이 메일만 다시 확인합니다."
            }
            "copy-label-removed" => {
                "이전에 선택한 Gmail 라벨이 사라졌습니다. 다음 확인에서 메일 연결을 마무리합니다."
            }
            "copy-label-outside-inbox" => {
                "Gmail 받은편지함에서 메일이 이동했습니다. 다음 확인에서 전체보관함을 조회합니다."
            }
            "uidnext-regressed" => {
                "최근 메일이 어디로 이동했는지 확인할 수 없어 이 메일함의 연동을 멈췄습니다. 네이버 휴지통을 비우거나 연동 이력을 지우지 마세요."
            }
            "uidvalidity-changed" | "source-uid-reused" => {
                "네이버 메일 번호가 바뀌거나 재사용되어 이 메일함의 연동을 멈췄습니다. 연동 이력을 보존하고 메일함 복원 여부를 확인하세요."
            }
            "imap-missing-date" => "네이버에서 메일을 받은 시각을 확인할 수 없습니다.",
            _ => return None,
        })
    }
    pub fn blocks_account(self) -> bool {
        matches!(
            self.0,
            "authentication"
                | "gmail-authentication"
                | "naver-authentication"
                | "permission"
                | "rate-limit"
                | "capacity"
        )
    }
    pub fn fatal(self) -> bool {
        matches!(
            self.0,
            "storage-full" | "state-corrupt" | "state-write-or-read-failed"
        )
    }
    pub fn delay(self, attempts: u32) -> i64 {
        if self.blocks_account() && self.0 != "rate-limit" {
            3600
        } else {
            let cap = if self.0 == "rate-limit" { 3600 } else { 300 };
            (30_i64 * 2_i64.pow(attempts.min(7))).min(cap)
        }
    }
}

pub(crate) const UNKNOWN_EXCLUSION: &str = "저장된 기록에서 사유를 확인할 수 없음";
pub(crate) const UNCONFIRMED_MOVE: &str = "네이버 휴지통에 있는지 아직 확인하지 못했습니다.";
pub(crate) const GMAIL_SKIPPED: &str =
    "Gmail 스팸함이나 휴지통에 있던 메일과 중복될 수 있어 가져오지 않았습니다.";
pub(crate) const UNCONFIRMED_TRASH_READ: &str =
    "네이버에서 읽음으로 표시하려 했지만 결과를 확인하지 못했습니다.";

// Stored codes can come from older versions. Only fixed text goes to the monitor.
pub(crate) fn exclusion_reason(code: Option<&str>) -> &'static str {
    match code {
        Some("existing-mail-in-spam-or-trash") => GMAIL_SKIPPED,
        Some("trash-no-longer-eligible") => "휴지통 미리보기의 적용 조건이 바뀜",
        Some("trash-write-uncertain") => "네이버 휴지통 처리 결과를 확인할 수 없음",
        Some("naver-trash-unavailable") => "네이버 휴지통 이동 기능을 확인할 수 없음",
        Some("existing-original-mismatch") => "같은 메일 ID의 Gmail 메일과 네이버 원문이 다름",
        Some("existing-multiple-matches") => "Gmail에 같은 메일 ID가 여러 통 있음",
        Some("existing-already-linked") => "Gmail 메일이 다른 네이버 원본과 이미 연결됨",
        Some("uidvalidity-changed") => "네이버 메일함의 메일 번호가 바뀜",
        Some("source-missing") => "네이버 메일함에서 원본을 찾을 수 없음",
        Some("source-content-changed") => "네이버 원본이 이전에 확인한 기록과 다름",
        Some("message-too-large") => "메일이 가져오기 크기 제한을 초과함",
        Some("ambiguous-arrival") => "네이버 원본의 도착 기록을 구분할 수 없음",
        Some("non-crlf-mime") => "원문의 줄바꿈 형식을 보존해 가져올 수 없음",
        Some("reserved-header-present") => "원문에 PostNaru가 사용하는 식별 헤더가 이미 있음",
        _ => UNKNOWN_EXCLUSION,
    }
}

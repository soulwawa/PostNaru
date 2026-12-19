use crate::{
    config::{Config, SMART_FOLDERS, mailbox_name},
    engine::{Report, Work},
    error::{Error, GMAIL_SKIPPED, Result, UNCONFIRMED_MOVE, UNCONFIRMED_TRASH_READ},
    menu::{Layout, bar, segment, terminal_key},
    now,
    skipped::{self, MailDetail},
    state::{QueueProgress, State},
};
use console::{Alignment, Key, Style, Term, measure_text_width, pad_str, style, truncate_str};
use rustix::termios::{LocalModes, OptionalActions, Termios, tcgetattr, tcsetattr};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs, io,
    io::{IsTerminal, Write},
    os::unix::fs::FileTypeExt,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixDatagram, UnixListener, UnixStream},
    sync::watch,
    task::JoinHandle,
};

const SOCKET: &str = "progress.sock";
const CONTROL: &str = "monitor-actions.sock";
const QUIET_SECONDS: i64 = 60;

// Resolve the folder name only in the interactive terminal, never in logs or on the socket.
#[derive(Clone, Serialize, Deserialize)]
struct PausedFolder {
    key: String,
    recheck_trash: bool,
    code: String,
    #[serde(skip)]
    name: String,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Frame {
    counts: Option<QueueProgress>,
    previous_held: usize,
    reasons: BTreeMap<String, usize>,
    activity: String,
    issue: String,
    #[serde(default)]
    notice: Option<Notice>,
    next_check: Option<i64>,
    #[serde(default)]
    work: Option<ReportedWork>,
    #[serde(default)]
    retry_wait: bool,
    #[serde(skip)]
    poll_now: bool,
    #[serde(default)]
    skip_token: Option<String>,
    #[serde(default)]
    paused: Vec<PausedFolder>,
    #[serde(default)]
    folder_count: usize,
    // Populated only by the attached terminal, never by the daemon or its progress socket.
    #[serde(skip)]
    current_skip: Option<(usize, Option<MailDetail>)>,
    #[serde(default)]
    action_reply: String,
    #[serde(default)]
    action_serial: u64,
    #[serde(default)]
    reply_until: i64,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
struct ReportedWork {
    step: Work,
    at: i64,
}

#[derive(Clone, Serialize, Deserialize)]
struct Notice {
    code: String,
    follow_up: FollowUp,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
enum FollowUp {
    RetryMail,
    RetryCycle,
    Check,
    Info,
}

impl Notice {
    fn new(error: Error, waiting: bool) -> Self {
        let follow_up = match error.0 {
            "copy-outcome-unknown"
            | "authentication"
            | "gmail-authentication"
            | "naver-authentication"
            | "permission"
            | "capacity"
            | "naver-read-timeout"
            | "read-write-outcome-unknown"
            | "naver-trash-timeout"
            | "trash-write-uncertain" => FollowUp::Check,
            _ if waiting || error.blocks_account() => FollowUp::RetryCycle,
            "gmail-imap-capability-unconfirmed"
            | "gmail-imap-extension-missing"
            | "gmail-original-search-timeout"
            | "gmail-label-timeout"
            | "gmail-recovery-timeout"
            | "gmail-insert-timeout"
            | "gmail-before-append-timeout"
            | "gmail-append-response-timeout"
            | "gmail-appended-lookup-timeout"
            | "gmail-appended-label-timeout"
            | "gmail-verification-timeout"
            | "gmail-read-timeout"
            | "naver-fetch-timeout"
            | "naver-before-write-timeout"
            | "seen-not-permanent"
            | "naver-trash-unavailable"
            | "gmail-append-not-sent"
            | "gmail-append-rejected"
            | "copy-label-unverified" => FollowUp::RetryMail,
            _ => FollowUp::Info,
        };
        Self {
            code: error.0.into(),
            follow_up,
        }
    }

    fn presentation(&self) -> (&'static str, &'static str, Style) {
        match self.follow_up {
            FollowUp::RetryMail => (
                if matches!(
                    self.code.as_str(),
                    "gmail-append-not-sent" | "gmail-append-rejected"
                ) {
                    "재전송 대기"
                } else {
                    "자동 재확인"
                },
                if matches!(
                    self.code.as_str(),
                    "copy-label-unverified"
                        | "gmail-append-response-timeout"
                        | "gmail-append-not-sent"
                        | "gmail-append-rejected"
                ) {
                    "다른 메일은 계속 처리합니다."
                } else {
                    "이 메일은 다시 확인합니다. 다른 메일은 계속 처리합니다."
                },
                Style::new().blue().bright(),
            ),
            FollowUp::RetryCycle => (
                "재시도 대기",
                "다음 확인 때 동기화를 다시 시도합니다.",
                Style::new().yellow(),
            ),
            FollowUp::Check => ("확인 필요", "", Style::new().yellow()),
            FollowUp::Info => ("처리 안내", "", Style::new().cyan()),
        }
    }
}

fn notice_panel(layout: &Layout, cause: &str, notice: Option<&Notice>) -> Vec<String> {
    let (kind, next, accent) = notice.map_or_else(
        || ("처리 안내", "", Style::new().cyan()),
        Notice::presentation,
    );
    let width = layout.width;
    if width < 6 {
        return vec![layout.clip(kind)];
    }
    let badge = format!(" {kind} ");
    let badge = truncate_str(&badge, width - 3, "…");
    let rail = width - 3 - measure_text_width(&badge);
    let title = "─ 최근 알림 ";
    let title = if measure_text_width(title) <= rail {
        title
    } else {
        ""
    };
    let mut lines = vec![format!(
        "{}{}{}",
        accent.apply_to(format!(
            "╭{title}{}",
            "─".repeat(rail - measure_text_width(title))
        )),
        accent.clone().reverse().bold().apply_to(badge),
        accent.apply_to("─╮"),
    )];
    let padding = if width >= 44 { "  " } else { " " };
    let body = Layout {
        width: width - 2 * (1 + padding.len()),
        height: layout.height,
    };
    let side = accent.apply_to("│");
    let row = |s: &str| {
        format!(
            "{side}{padding}{}{padding}{side}",
            pad_str(s, body.width, Alignment::Left, None)
        )
    };
    let spacious = width >= 44 && layout.height >= 22;
    if spacious {
        lines.push(row(""));
    }
    for line in body.wrap(cause.split_whitespace(), " ") {
        lines.push(row(&style(line).bold().to_string()));
    }
    if !next.is_empty() {
        if spacious && layout.height >= 26 {
            lines.push(row(""));
        }
        let indent = if width >= 44 { 2 } else { 0 };
        let note = Layout {
            width: body.width - indent,
            height: layout.height,
        };
        for (i, line) in note
            .wrap(next.split_whitespace(), " ")
            .into_iter()
            .enumerate()
        {
            let prefix = if indent == 0 {
                ""
            } else if i == 0 {
                "↳ "
            } else {
                "  "
            };
            lines.push(row(&format!("{}{line}", accent.apply_to(prefix))));
        }
    }
    if spacious {
        lines.push(row(""));
    }
    lines.push(
        accent
            .apply_to(format!("╰{}╯", "─".repeat(width - 2)))
            .to_string(),
    );
    lines
}

fn mail_card(
    layout: &Layout,
    index: usize,
    total: usize,
    mail: Option<&MailDetail>,
    expanded: bool,
) -> Vec<String> {
    let heading = if total == 1 {
        "Gmail로 가져오지 않은 메일".into()
    } else {
        format!("Gmail로 가져오지 않은 메일  {} / {total}", index + 1)
    };
    let mut card = vec![style(layout.clip(&heading)).yellow().bold().to_string()];
    if let Some(mail) = mail {
        let fields = [
            ("제목", mail.subject.as_deref().unwrap_or("확인할 수 없음")),
            ("Gmail", mail.gmail.unwrap_or("위치 확인 안 됨")),
            ("네이버", mail.naver.as_deref().unwrap_or("위치 확인 안 됨")),
        ];
        for (label, value) in fields {
            let row = format!("{}  {value}", pad_str(label, 6, Alignment::Left, None));
            if expanded {
                card.extend(layout.wrap(row.chars().map(|c| c.to_string()), ""));
            } else {
                card.push(layout.clip(&row));
            }
        }
    } else {
        card.push(layout.clip("메일 제목과 위치를 확인하고 있습니다…"));
    }
    card
}

impl Frame {
    pub fn begin_cycle(&mut self) {
        *self = Self {
            counts: self.counts,
            previous_held: self.counts.map_or(0, |counts| counts.held),
            reasons: std::mem::take(&mut self.reasons),
            skip_token: self.skip_token.take(),
            paused: std::mem::take(&mut self.paused),
            folder_count: self.folder_count,
            action_reply: std::mem::take(&mut self.action_reply),
            action_serial: self.action_serial,
            reply_until: self.reply_until,
            ..Default::default()
        };
    }

    pub fn working(&mut self, step: Work, at: i64) {
        self.work = Some(ReportedWork { step, at });
        self.next_check = None;
        self.retry_wait = false;
    }

    fn set_notice(&mut self, error: Error, waiting: bool) {
        self.issue = error
            .description()
            .unwrap_or("이번 작업을 마치지 못했습니다.")
            .to_owned();
        self.notice = Some(Notice::new(error, waiting));
    }

    fn has_details(&self) -> bool {
        !self.paused.is_empty()
            || self.notice.is_some()
            || self.counts.is_some_and(|c| {
                c.held > 0
                    || c.unconfirmed > 0
                    || c.completed_moves > 0
                    || c.naver.rows().next().is_some()
            })
    }

    fn naver_lines(&self, layout: &Layout, details: bool) -> Vec<String> {
        let mut lines = Vec::new();
        if let Some(c) = self.counts.filter(|c| c.unconfirmed > 0) {
            let msg = format!(
                "{}통은 Gmail에 도착했는지만 확인합니다. 자동으로 다시 보내지 않습니다.",
                c.unconfirmed
            );
            lines.extend(layout.wrap(msg.split_whitespace(), " "));
        }
        if details
            && self
                .counts
                .is_some_and(|c| c.unconfirmed + c.recoverable_files > 0)
        {
            if self.counts.is_some_and(|c| c.recoverable_files > 0) {
                lines.extend(
                    layout.wrap(
                        "형식이나 수신 시각 때문에 건너뛴 메일은 원문 파일로 가져올 수 있습니다."
                            .split_whitespace(),
                        " ",
                    ),
                );
            }
            lines.extend(
                layout.wrap(
                    "Gmail IMAP에서 한 통씩 복구하려면 연동을 멈추고 아래 명령을 실행하세요."
                        .split_whitespace(),
                    " ",
                ),
            );
            lines.extend(layout.wrap(
                "docker compose run --rm bridge recover".split_whitespace(),
                " ",
            ));
        }
        for (i, folder) in self.paused.iter().enumerate() {
            let extra = if !details && self.paused.len() > 1 {
                format!(" 외 {}개", self.paused.len() - 1)
            } else {
                String::new()
            };
            let title = format!("연동 멈춤 · {}{extra}", folder.name);
            if i > 0 {
                lines.push(String::new());
            }
            if details {
                lines.extend(
                    layout
                        .wrap(title.split_whitespace(), " ")
                        .into_iter()
                        .map(|s| style(s).yellow().bold().to_string()),
                );
            } else {
                lines.push(style(layout.clip(&title)).yellow().bold().to_string());
            }
            let reason = if folder.recheck_trash {
                "최근 메일을 찾는 동안 새 메일을 가져오지 않습니다. 다음 확인 때 네이버 휴지통을 다시 살펴봅니다."
            } else {
                "네이버 메일 번호가 바뀌어 원래 메일을 구별할 수 없습니다."
            };
            lines.extend(layout.wrap(reason.split_whitespace(), " "));
            if !details {
                break;
            }
            lines.extend(layout.wrap(
                format!("진단 코드 · {}", folder.code).split_whitespace(),
                " ",
            ));
        }
        if !self.paused.is_empty() {
            let other = self.folder_count.saturating_sub(self.paused.len());
            if other > 0 {
                lines.extend(layout.wrap(
                    format!("나머지 메일함 {other}개는 계속 확인합니다.").split_whitespace(),
                    " ",
                ));
            }
            if details {
                lines.extend(layout.wrap("네이버 휴지통과 연동 이력을 지우지 마세요. 최근 메일을 이동하거나 메일함을 복원했다면 네이버에서 원본 위치를 확인하세요.".split_whitespace(), " "));
                if self.paused.iter().any(|f| f.recheck_trash) {
                    lines.extend(layout.wrap("같은 메일로 확인되면 자동으로 재개합니다. 직접 이동한 메일의 번호가 바뀌면 연동을 재개할 수 없습니다.".split_whitespace(), " "));
                }
                lines.push(String::new());
            }
        }
        lines.extend(
            self.counts
                .into_iter()
                .flat_map(|c| c.naver.outside_exclusions(&self.reasons).rows())
                .flat_map(|(label, count)| {
                    let amount = format!("{count}통");
                    if measure_text_width(label) + measure_text_width(&amount) + 2 <= layout.width {
                        vec![layout.columns(label, &amount)]
                    } else {
                        layout.wrap(label.split_whitespace().chain([amount.as_str()]), " ")
                    }
                }),
        );
        lines
    }

    pub fn observe(
        &mut self,
        counts: QueueProgress,
        reasons: BTreeMap<String, usize>,
        issue: Option<Error>,
    ) {
        if let Some(work) = &mut self.work {
            work.at = now();
        }
        let previous = self.counts.replace(counts);
        if previous.is_none() {
            self.previous_held = counts.held;
        }
        self.reasons = reasons;
        if self.notice.as_ref().is_some_and(|n| match n.code.as_str() {
            "copy-outcome-unknown" => counts.unconfirmed == 0,
            "naver-read-timeout" | "read-write-outcome-unknown" => counts.naver.read_check == 0,
            "trash-write-uncertain" | "naver-trash-timeout" => {
                counts.naver.move_check + counts.naver.read_check == 0
            }
            "existing-mail-in-spam-or-trash" => !self.reasons.contains_key(GMAIL_SKIPPED),
            _ => false,
        }) {
            self.issue.clear();
            self.notice = None;
        }
        if let Some(e) = issue.filter(|_| counts.held <= previous.unwrap_or(counts).held) {
            self.set_notice(e, false);
        }
    }

    pub fn refresh_notices(&mut self, state: &State, folders: &[String]) -> Result<()> {
        self.folder_count = folders.len();
        let mut stmt = state.db.prepare_cached(
            "SELECT f.name, f.epoch=0 AND m.value IS 'uidnext-regressed', m.value
             FROM folders f LEFT JOIN meta m ON m.key='folder-block-reason:'||f.name
             WHERE f.blocked=1 ORDER BY f.name",
        )?;
        let mut rows = stmt.query([])?;
        self.paused.clear();
        while let Some(row) = rows.next()? {
            let name: String = row.get(0)?;
            if folders.contains(&name) {
                self.paused.push(PausedFolder {
                    key: crate::hash(name.as_bytes()),
                    recheck_trash: row.get(1)?,
                    code: match row.get::<_, Option<String>>(2)?.as_deref() {
                        Some("uidnext-regressed") => "uidnext-regressed",
                        Some("source-uid-reused") => "source-uid-reused",
                        _ => "uidvalidity-changed",
                    }
                    .to_owned(),
                    name: String::new(),
                });
            }
        }
        if !self.paused.is_empty()
            && self.notice.as_ref().is_some_and(|n| {
                matches!(
                    n.code.as_str(),
                    "uidnext-regressed" | "uidvalidity-changed" | "source-uid-reused"
                )
            })
        {
            self.notice = None;
            self.issue.clear();
        }
        self.skip_token = if self.reasons.contains_key(GMAIL_SKIPPED) {
            state.skip_notice_token(folders)?
        } else {
            None
        };
        Ok(())
    }

    fn resolve_paused_names(&mut self, config: &Config) {
        for folder in &mut self.paused {
            let smart = SMART_FOLDERS.map(mailbox_name);
            folder.name = config
                .folders
                .iter()
                .chain(&smart)
                .find(|wire| crate::hash(wire.as_bytes()) == folder.key)
                .map(|wire| skipped::screen_text(config.display_folder(wire)))
                .unwrap_or_else(|| "이전에 선택한 개인 메일함".into());
        }
    }

    pub fn reply(&mut self, message: String) {
        self.action_reply = message;
        self.action_serial = self.action_serial.wrapping_add(1);
        self.reply_until = now() + 15;
    }

    pub fn review_finished(&mut self, confirmed: usize, issue: Option<Error>) {
        let remaining = self.counts.map_or(0, |c| c.naver.move_check);
        self.reply(if issue.is_some() {
            format!("휴지통 이동 완료 {confirmed}통 확인 · 조회를 마치지 못한 메일 {remaining}통")
        } else if confirmed == 0 && remaining == 0 {
            "다시 확인할 휴지통 이동이 없습니다.".into()
        } else {
            format!("휴지통 이동 완료 {confirmed}통 확인 · 아직 확인할 메일 {remaining}통")
        });
    }

    fn exclusion_summary(&self, layout: &Layout, room: usize) -> Vec<String> {
        let Some(counts) = self.counts.filter(|c| c.held > 0) else {
            return Vec::new();
        };
        let title = if self.reasons.contains_key(UNCONFIRMED_MOVE) {
            "메일별 확인 상태".to_owned()
        } else {
            format!(
                "건너뛴 {}통은 자동으로 다시 처리하지 않습니다.",
                counts.held
            )
        };
        let only_mail =
            self.current_skip.is_some() && self.reasons.get(GMAIL_SKIPPED) == Some(&counts.held);
        let mut lines: Vec<_> = layout
            .wrap(title.split_whitespace(), " ")
            .into_iter()
            .filter(|_| !only_mail)
            .map(|line| style(line).bold().yellow().to_string())
            .collect();
        if lines.len() > room {
            return Vec::new();
        }
        if !only_mail && counts.held > self.previous_held {
            let new = counts.held - self.previous_held;
            let parts = format!("기존 {}통 + 이번 {new}통", self.previous_held);
            let parts = layout.wrap(parts.split_whitespace(), " ");
            if lines.len() + parts.len() <= room {
                lines.extend(parts.into_iter().map(|s| style(s).dim().to_string()));
            }
        }
        let indent = if layout.width >= 20 { "  " } else { "" };
        let body = Layout {
            width: layout.width - indent.len(),
            height: layout.height,
        };
        let amount_width = measure_text_width(&format!("{}통", counts.held));
        for (reason, n) in counts.exclusion_reasons(&self.reasons) {
            if reason == GMAIL_SKIPPED
                && let Some((index, mail)) = &self.current_skip
            {
                let card = mail_card(layout, *index, n, mail.as_ref(), room == usize::MAX);
                if lines.len() + card.len() <= room {
                    lines.extend(card);
                } else if lines.len() < room {
                    lines.push(layout.clip("가져오지 않은 메일 · Enter로 보기"));
                }
                continue;
            }
            let amount = format!("{n}통");
            let wrapped = if body.width >= 30 {
                let prefix = format!(
                    "{} · ",
                    pad_str(&amount, amount_width, Alignment::Right, None)
                );
                let gutter = measure_text_width(&prefix);
                let continuation = " ".repeat(gutter);
                let message = Layout {
                    width: body.width.saturating_sub(gutter),
                    height: body.height,
                };
                message
                    .wrap(reason.split_whitespace(), " ")
                    .into_iter()
                    .enumerate()
                    .map(|(i, line)| {
                        format!("{}{line}", if i == 0 { &prefix } else { &continuation })
                    })
                    .collect()
            } else {
                body.wrap(format!("{amount} · {reason}").split_whitespace(), " ")
            };
            if lines.len() + wrapped.len() > room {
                if lines.len() < room {
                    lines.push(layout.clip("모든 사유 보기 · Enter"));
                }
                break;
            }
            lines.extend(wrapped.into_iter().map(|s| format!("{indent}{s}")));
        }
        lines
    }

    pub fn finish(&mut self, report: &Report) {
        let mut actions = report.mail_actions();
        let displayed = self.counts.map_or(0, |c| {
            c.retrying + c.naver.rows().map(|(_, n)| n).sum::<usize>()
        });
        if report.pending_checks > displayed {
            actions.push(format!("확인이 필요한 메일 총 {}통", report.pending_checks));
        }
        if report.incomplete_checks > 0 {
            actions.push(format!("마치지 못한 확인 {}건", report.incomplete_checks));
        }
        self.activity = actions.join(" · ");
    }

    pub fn wait_until(&mut self, at: i64, error: Option<Error>) {
        self.next_check = Some(at);
        self.retry_wait = error.is_some();
        if let Some(e) = error {
            self.set_notice(e, true);
        }
    }

    fn can_retry(&self) -> bool {
        self.next_check.is_some()
            && !self.notice.as_ref().is_some_and(|n| n.code == "rate-limit")
            && (self.retry_wait
                || self.counts.is_some_and(|c| {
                    c.retrying + c.naver.read_pending + c.naver.move_pending + c.naver.read_check
                        > 0
                }))
    }

    pub fn take_retry(&mut self) -> bool {
        std::mem::take(&mut self.poll_now)
    }

    fn live_status(&self, time: i64) -> (String, String, String) {
        if let Some(at) = self.next_check {
            let left = at.saturating_sub(time);
            if left > 0 {
                let (badge, detail) = if self.retry_wait {
                    (
                        style(" ↻ 재시도 대기 ").black().on_yellow(),
                        format!("다시 시도하기까지 {left}초"),
                    )
                } else {
                    (
                        style(" Ⅱ 대기 중 ").reverse().blue(),
                        format!("다음 확인까지 {left}초"),
                    )
                };
                return (badge.to_string(), detail, String::new());
            }
            let late = time.saturating_sub(at);
            return (
                style(if late < QUIET_SECONDS {
                    " 갱신 대기 "
                } else {
                    " ! 진행 확인 지연 "
                })
                .black()
                .on_yellow()
                .to_string(),
                "다음 작업 신호 대기".into(),
                format!("예정 시각에서 {late}초"),
            );
        }
        let Some(work) = self.work else {
            return (
                style(" 상태 미확인 ").reverse().to_string(),
                "작업 신호 대기".into(),
                String::new(),
            );
        };
        let age = time.saturating_sub(work.at).max(0);
        let badge = if age >= QUIET_SECONDS {
            style(" ! 진행 확인 지연 ").black().on_yellow()
        } else {
            style(" ▶ 처리 중 ").black().on_cyan()
        };
        let task = match work.step {
            Work::DiscoverMailboxes | Work::Mailboxes => "네이버 메일함 확인",
            Work::Account => "Gmail 계정 확인",
            Work::Mail => "네이버 메일 가져오기",
            Work::GmailRead => "Gmail 읽음 상태 확인",
            Work::NaverRead => "네이버 읽음 반영",
            Work::NaverTrash => "네이버 휴지통 처리",
            Work::CheckTrash => "네이버 휴지통에서 메일 찾는 중",
        };
        let when = match age {
            0 => "방금".to_owned(),
            1..60 => format!("{age}초 전"),
            _ => format!("{}분 {}초 전", age / 60, age % 60),
        };
        (badge.to_string(), task.into(), when)
    }

    fn lines(
        &self,
        layout: &Layout,
        page: Option<usize>,
        time: i64,
        can_stop: bool,
    ) -> (Vec<String>, usize) {
        let (badge, task, when) = self.live_status(time);
        if let Some(page) = page.filter(|_| self.has_details()) {
            return self.detail_page(layout, page, can_stop, &badge, time);
        }
        let excluded = self.counts.is_some_and(|c| c.held > 0);
        let mut naver = self.naver_lines(layout, false);
        let detail_key = if naver.is_empty() {
            match (self.notice.is_some(), excluded) {
                (true, true) => Some("Enter 알림·제외 사유"),
                (true, false) => Some("Enter 알림 상세"),
                (false, true)
                    if self.reasons.contains_key(UNCONFIRMED_MOVE)
                        || self.reasons.contains_key(UNCONFIRMED_TRASH_READ) =>
                {
                    Some("Enter 확인 방법")
                }
                (false, true) if self.current_skip.is_some() => Some("Enter 메일 상세"),
                (false, true) => Some("Enter 건너뛴 이유"),
                (false, false) if self.counts.is_some_and(|c| c.completed_moves > 0) => {
                    Some("Enter 완료 내역")
                }
                (false, false) => None,
            }
        } else {
            Some("Enter 처리 상세")
        };
        let footer = self.monitor_keys(layout, detail_key, can_stop, time);
        let room = layout.height.saturating_sub(footer.len());
        let mut panel = if self.notice.is_some() || !self.issue.is_empty() {
            notice_panel(layout, &self.issue, self.notice.as_ref())
        } else {
            Vec::new()
        };
        // On a very short screen keep the notice heading and its closing edge.
        let panel_room = room.saturating_sub(1);
        if panel.len() > panel_room {
            let bottom = panel.pop();
            panel.truncate(panel_room - usize::from(panel_room > 1));
            if panel_room > 1 {
                panel.extend(bottom);
            }
        }
        let available = room.saturating_sub(panel.len());
        if naver.len() > available.saturating_sub(3) {
            naver = if available > 1 {
                vec![layout.clip(if !self.paused.is_empty() {
                    "메일함 연동 멈춤 · Enter로 확인"
                } else if self.counts.is_some_and(|c| c.unconfirmed > 0) {
                    "Gmail 도착 확인 중 · Enter로 확인"
                } else {
                    "네이버 반영 상태 · Enter로 확인"
                })]
            } else {
                Vec::new()
            };
        }
        let exclusion_note =
            self.exclusion_summary(layout, available.saturating_sub(naver.len() + 5));
        let summary_room = available - exclusion_note.len() - naver.len();
        let mut lines = layout.brand();
        if layout.height >= 14 {
            lines.push(layout.rule(true));
        }
        let header_len = lines.len();
        let activity_time = if layout.width >= 44 && self.next_check.is_none() && !when.is_empty() {
            format!("마지막 활동 {when}")
        } else {
            when
        };
        let task_line = if activity_time.is_empty() {
            layout.clip(&task)
        } else {
            layout.columns(&task, &activity_time)
        };
        if let Some(counts) = self.counts {
            let values = [
                counts.completed,
                counts.retrying,
                counts.held,
                counts.waiting,
            ];
            let total_label = counts.total_label();
            let heading = if layout.width >= 44 {
                format!(
                    "{}   {}",
                    style("연동 현황").bold(),
                    style(&total_label).cyan()
                )
            } else {
                total_label
            };
            if measure_text_width(&heading) + measure_text_width(&badge) + 2 <= layout.width {
                lines.push(layout.columns(&heading, &badge));
            } else {
                lines.push(layout.clip(&badge));
                lines.push(layout.clip(&heading));
            }
            let task_row = lines.len();
            if self.work.is_some() || self.next_check.is_some() {
                lines.push(task_line);
            }
            if layout.width >= 56 && summary_room >= lines.len() + 8 {
                lines.push(String::new());
            }
            let graph_index = lines.len();
            lines.push(bar(&values, layout.width));
            if layout.height >= 18 {
                lines.push(String::new());
            }
            let labels = [
                "연동 완료",
                counts.retry_label(),
                "건너뛴 메일",
                "처리 대기",
            ];
            let metrics: Vec<_> = labels
                .into_iter()
                .zip(values)
                .enumerate()
                .filter(|(_, (_, n))| *n > 0)
                .collect();
            if metrics.is_empty() {
                lines.push(layout.clip("아직 집계된 메일이 없습니다."));
            } else if layout.width >= 56 && layout.height >= 18 {
                let col_width = layout.width / 2;
                let rows = metrics
                    .iter()
                    .map(|&(i, (label, n))| {
                        format!(
                            "{} {label}  {}",
                            segment(i, 1),
                            style(format!("{n}통")).bold()
                        )
                    })
                    .collect::<Vec<_>>();
                let groups = rows
                    .chunks(2)
                    .map(|pair| match pair {
                        [left, right]
                            if measure_text_width(left) + 2 <= col_width
                                && measure_text_width(right) <= layout.width - col_width =>
                        {
                            vec![format!(
                                "{}{right}",
                                pad_str(left, col_width, Alignment::Left, None)
                            )]
                        }
                        _ => pair.iter().map(|s| layout.clip(s)).collect(),
                    })
                    .collect();
                lines.extend(layout.sections(groups, summary_room.saturating_sub(lines.len())));
            } else if (!panel.is_empty() || excluded || !naver.is_empty())
                && lines[header_len..].iter().filter(|r| !r.is_empty()).count() + metrics.len()
                    > summary_room
            {
                let short = ["완료", counts.retry_label(), "건너뜀", "대기"];
                let groups = metrics
                    .iter()
                    .map(|&(i, (_, n))| format!("{} {n}통", short[i]))
                    .collect::<Vec<_>>();
                let compact: Vec<_> = groups
                    .chunks(2)
                    .flat_map(|pair| layout.wrap(pair, "  "))
                    .collect();
                if graph_index - header_len + 1 + compact.len() > summary_room {
                    lines.truncate(graph_index);
                    if task_row < graph_index
                        && lines.len() - header_len + compact.len() > summary_room
                    {
                        lines.remove(task_row);
                    }
                }
                lines.extend(compact);
            } else {
                let label_width = metrics
                    .iter()
                    .map(|(_, (s, _))| measure_text_width(s))
                    .max()
                    .unwrap_or(0);
                let amount_width =
                    measure_text_width(&format!("{}통", values.iter().max().unwrap_or(&0)));
                for (i, (label, n)) in metrics {
                    let mark = segment(i, 1);
                    let amount = format!("{n}통");
                    let row = format!(
                        "{mark} {}  {}",
                        pad_str(label, label_width, Alignment::Left, None),
                        pad_str(&amount, amount_width, Alignment::Right, None)
                    );
                    lines.push(if measure_text_width(&row) <= layout.width {
                        row
                    } else {
                        layout.columns(&format!("{mark} {label}"), &amount)
                    });
                }
            }
        } else {
            lines.push(layout.columns("연동 현황", &badge));
            lines.push(task_line);
        }
        if lines.len() > summary_room {
            lines.drain(..header_len);
            lines.retain(|line| !line.is_empty());
            lines.truncate(summary_room);
        }
        if !self.activity.is_empty() {
            let activity = layout.wrap(self.activity.split_whitespace(), " ");
            if lines.len() + activity.len() <= summary_room {
                lines.extend(activity);
            }
        }
        if (!exclusion_note.is_empty() || !naver.is_empty()) && lines.len() < summary_room {
            lines.push(String::new());
        }
        lines.extend(naver);
        lines.extend(exclusion_note);
        if !panel.is_empty() && lines.len() < available {
            lines.push(String::new());
        }
        lines.extend(panel);
        (with_toolbar(layout, lines, footer), 0)
    }

    fn detail_page(
        &self,
        layout: &Layout,
        page: usize,
        can_stop: bool,
        badge: &str,
        time: i64,
    ) -> (Vec<String>, usize) {
        let close = self.monitor_keys(layout, Some("Enter 접기"), can_stop, time);
        let next = self.monitor_keys(layout, Some("Enter 다음 쪽"), can_stop, time);
        let footer_height = close.len().max(next.len());
        let mut lines = layout.brand();
        if layout.height >= 14 {
            lines.push(layout.rule(true));
        }
        let naver = self.naver_lines(layout, true);
        let title = if !naver.is_empty() {
            "처리 상세"
        } else if self.notice.is_some() {
            "알림 상세"
        } else if self
            .counts
            .is_some_and(|c| c.held == 0 && c.completed_moves > 0)
        {
            "완료 내역"
        } else {
            "건너뛴 메일"
        };
        let title = style(layout.clip(title)).bold().to_string();
        if measure_text_width(&title) + measure_text_width(badge) + 2 <= layout.width {
            lines.push(layout.columns(&title, badge));
        } else {
            lines.push(title);
        }
        if layout.height >= 18 {
            lines.push(String::new());
        }
        let mut details = naver;
        if let Some(counts) = self.counts.filter(|c| c.completed_moves > 0) {
            let line = format!(
                "연동 완료 {}통 중 네이버 휴지통 이동 완료는 {}통입니다.",
                counts.completed, counts.completed_moves
            );
            details.extend(layout.wrap(line.split_whitespace(), " "));
        }
        if let Some(updates) = self
            .counts
            .map(|c| c.naver.outside_exclusions(&self.reasons))
        {
            if updates.read_pending + updates.move_pending > 0 {
                details.extend(layout.wrap("대기 중인 작업은 Gmail 상태와 네이버 원본을 다시 확인한 뒤 자동으로 시도합니다.".split_whitespace(), " "));
            }
            if updates.read_check > 0 {
                details.extend(layout.wrap("읽음 요청의 응답이 끊기면 네이버 원본을 다시 확인합니다. 원본이 아직 안 읽은 상태라면 네이버에서 직접 읽음으로 표시해 주세요. 같은 요청은 자동으로 다시 실행하지 않습니다.".split_whitespace(), " "));
            }
            if updates.move_check > 0 {
                details.extend(layout.wrap("휴지통 이동 요청은 자동으로 다시 실행하지 않습니다. 네이버에서 원본의 위치를 확인해 주세요.".split_whitespace(), " "));
            }
        }
        if let Some(notice) = &self.notice {
            let panel = notice_panel(layout, &self.issue, Some(notice));
            let fits_panel = lines.len() + panel.len() + footer_height + 4 <= layout.height;
            if fits_panel {
                lines.extend(panel);
                lines.push(String::new());
            }
            let code_line = format!("진단 코드 · {}", notice.code);
            if measure_text_width(&code_line) <= layout.width {
                details.push(code_line);
            } else {
                details.push(layout.clip("진단 코드"));
                details.extend(layout.wrap(notice.code.chars().map(|c| c.to_string()), ""));
            }
            if !fits_panel {
                let (kind, follow_up, accent) = notice.presentation();
                details.push(accent.bold().apply_to(layout.clip(kind)).to_string());
                details.extend(layout.wrap(self.issue.split_whitespace(), " "));
                if !follow_up.is_empty() {
                    details.extend(layout.wrap(follow_up.split_whitespace(), " "));
                }
            }
        }
        if self.counts.is_some_and(|c| c.held > 0) {
            if !details.is_empty() {
                details.push(String::new());
            }
            details.extend(self.exclusion_summary(layout, usize::MAX));
            if self.reasons.contains_key(UNCONFIRMED_MOVE) {
                details.push(String::new());
                details.extend(layout.wrap("PostNaru가 네이버의 원래 메일함과 휴지통을 다시 확인합니다. 같은 원문이 휴지통에만 한 통 있으면 이동 완료로 표시합니다.".split_whitespace(), " "));
            }
            if self.current_skip.is_some() {
                details.extend(layout.wrap(GMAIL_SKIPPED.split_whitespace(), " "));
            }
            if self.reasons.contains_key(UNCONFIRMED_TRASH_READ) {
                details.extend(
                    layout.wrap(
                        "네이버 원본을 다시 조회해 읽음으로 확인되면 완료로 표시합니다."
                            .split_whitespace(),
                        " ",
                    ),
                );
            }
        }
        if self
            .counts
            .is_some_and(|c| c.naver.read_check + c.naver.move_check > 0)
        {
            details.extend(
                layout.wrap(
                    "결과를 확인하지 못한 기록이 남으면 Docker에 unhealthy(점검 필요)가 뜰 수 있습니다. 지금 동기화가 진행 중인지는 오른쪽 위에 표시됩니다."
                        .split_whitespace(),
                    " ",
                ),
            );
        }
        let space = layout
            .height
            .saturating_sub(lines.len() + footer_height + 1)
            .max(1);
        let pages = details.len().div_ceil(space);
        let page = page.min(pages.saturating_sub(1));
        lines.extend(details.into_iter().skip(page * space).take(space));
        let footer = if page + 1 < pages { next } else { close };
        (with_toolbar(layout, lines, footer), pages)
    }
    fn monitor_keys(
        &self,
        layout: &Layout,
        detail: Option<&str>,
        can_stop: bool,
        time: i64,
    ) -> Vec<String> {
        let dismiss = self
            .skip_token
            .as_ref()
            .and_then(|_| self.reasons.get(GMAIL_SKIPPED))
            .map(|&n| {
                if n == 1 {
                    "D 이 알림 닫기".into()
                } else {
                    format!("D 알림 {n}통 모두 닫기")
                }
            });
        let keys = self
            .reasons
            .contains_key(UNCONFIRMED_MOVE)
            .then_some("R 지금 다시 확인")
            .into_iter()
            .chain(self.can_retry().then_some("T 지금 재시도"))
            .chain(
                (self.current_skip.is_some()
                    && self.reasons.get(GMAIL_SKIPPED).copied().unwrap_or(0) > 1)
                    .then_some("←→ 다른 메일"),
            )
            .chain(dismiss.as_deref())
            .chain(detail)
            .chain(can_stop.then_some("S 연동 종료"))
            .chain(["Ctrl+C 화면 닫기"])
            .collect::<Vec<_>>();
        let mut footer = Vec::new();
        if time < self.reply_until && !self.action_reply.is_empty() {
            footer.extend(layout.wrap(self.action_reply.split_whitespace(), " "));
        }
        footer.extend(layout.hints(&keys));
        footer
    }
}

fn with_toolbar(layout: &Layout, mut lines: Vec<String>, footer: Vec<String>) -> Vec<String> {
    let room = layout.height.saturating_sub(footer.len());
    lines.truncate(room);
    if lines.len() < room {
        lines.resize(room - 1, String::new());
        lines.push(layout.rule(false));
    }
    lines.extend(footer.into_iter().take(layout.height));
    lines
}

pub struct Feed {
    latest: watch::Sender<Frame>,
    listener: JoinHandle<()>,
    path: PathBuf,
    actions: UnixDatagram,
}

enum Action {
    Review,
    Retry,
    Dismiss(String),
}

impl Action {
    fn parse(data: &[u8]) -> Option<Self> {
        match data {
            b"R" => Some(Self::Review),
            b"T" => Some(Self::Retry),
            [b'D', token @ ..] if token.len() == 64 && token.iter().all(u8::is_ascii_hexdigit) => {
                Some(Self::Dismiss(std::str::from_utf8(token).ok()?.to_owned()))
            }
            _ => None,
        }
    }

    async fn send(&self, dir: &Path) -> io::Result<()> {
        let wire = match self {
            Self::Review => "R".to_owned(),
            Self::Retry => "T".to_owned(),
            Self::Dismiss(token) => format!("D{token}"),
        };
        UnixDatagram::unbound()?
            .send_to(wire.as_bytes(), dir.join(CONTROL))
            .await?;
        Ok(())
    }
}

impl Feed {
    // The daemon already owns the state directory's exclusive instance lock.
    pub fn open(dir: &Path) -> io::Result<Self> {
        let path = dir.join(SOCKET);
        let control = dir.join(CONTROL);
        for stale in [&path, &control] {
            if fs::symlink_metadata(stale).is_ok_and(|m| m.file_type().is_socket()) {
                fs::remove_file(stale)?;
            }
        }
        let socket = UnixListener::bind(&path)?;
        let actions = UnixDatagram::bind(&control).inspect_err(|_| {
            let _ = fs::remove_file(&path);
        })?;
        let (latest, rx) = watch::channel(Frame::default());
        let listener = tokio::spawn(async move {
            while let Ok((mut client, _)) = socket.accept().await {
                let data = serde_json::to_vec(&*rx.borrow());
                if let Ok(data) = data {
                    let _ =
                        tokio::time::timeout(Duration::from_secs(1), client.write_all(&data)).await;
                }
            }
        });
        Ok(Self {
            latest,
            listener,
            path,
            actions,
        })
    }

    pub fn publish(&self, frame: &Frame) {
        self.latest.send_replace(frame.clone());
    }

    pub async fn actions_ready(feed: Option<&Self>) -> io::Result<()> {
        match feed {
            Some(feed) => feed.actions.readable().await,
            None => std::future::pending().await,
        }
    }

    pub fn accept_actions(
        &self,
        state: &State,
        folders: &[String],
        frame: &mut Frame,
        review_requested: &mut bool,
    ) -> Result<()> {
        let mut data = [0u8; 66];
        loop {
            let n = match self.actions.try_recv(&mut data) {
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(e) => return Err(e.into()),
            };
            match Action::parse(&data[..n]) {
                Some(Action::Retry) => {
                    if frame.can_retry() && !frame.poll_now {
                        state.wake_retries(folders)?;
                        frame.poll_now = true;
                        frame.reply("대기를 끝내고 지금 다시 확인합니다.".into());
                    } else {
                        frame.reply("지금은 재시도 대기 중인 작업이 없습니다.".into());
                    }
                }
                Some(Action::Review) => {
                    *review_requested = true;
                    frame.reply("네이버 휴지통 재확인을 요청했습니다.".into());
                }
                Some(Action::Dismiss(shown)) => {
                    let reply = match state.dismiss_gmail_skips(folders, &shown)? {
                        Some(n) => format!("건너뛴 메일 {n}통의 알림을 닫았습니다."),
                        None => {
                            "알림 목록이 바뀌었습니다. 현재 표시된 메일을 확인해 주세요.".into()
                        }
                    };
                    let (counts, reasons) = state.queue_progress_with_reasons(folders)?;
                    frame.observe(counts, reasons, None);
                    frame.refresh_notices(state, folders)?;
                    frame.reply(reply);
                }
                None => continue,
            }
            self.publish(frame);
        }
    }
}

impl Drop for Feed {
    fn drop(&mut self) {
        self.listener.abort();
        let _ = fs::remove_file(&self.path);
        let _ = fs::remove_file(self.path.with_file_name(CONTROL));
    }
}

async fn read_frame(path: &Path) -> io::Result<Frame> {
    let mut socket = UnixStream::connect(path).await?;
    let mut data = Vec::new();
    socket.read_to_end(&mut data).await?;
    Ok(serde_json::from_slice(&data)?)
}

/// Read the running worker's last operation without contacting either mail provider.
pub async fn sync_is_healthy(dir: &Path, recent_success: bool) -> bool {
    let Ok(Ok(frame)) =
        tokio::time::timeout(Duration::from_secs(1), read_frame(&dir.join(SOCKET))).await
    else {
        // Progress reporting is optional. A completed poll can still establish health.
        return recent_success;
    };
    let Some(work) = frame.work.filter(|_| frame.next_check.is_none()) else {
        return recent_success;
    };
    // A past successful poll cannot vouch for a stalled operation in the current poll.
    (0..QUIET_SECONDS).contains(&now().saturating_sub(work.at))
        && (recent_success || !matches!(work.step, Work::DiscoverMailboxes | Work::Account))
}

fn connection_error(dir: &Path, fallback: Error) -> Error {
    if matches!(crate::state::is_running(dir), Ok(false)) {
        Error("monitor-stopped")
    } else {
        fallback
    }
}

pub enum MonitorExit {
    Closed,
    StopRequested,
}

fn stop_confirmation(layout: &Layout, stop: bool) -> Vec<String> {
    let mut lines = layout.brand();
    lines.push(layout.rule(true));
    let title = vec![style(layout.clip("연동을 종료할까요?")).bold().to_string()];
    let mut effect = layout.wrap(
        "메일 가져오기와 읽음 반영을 멈춥니다.".split_whitespace(),
        " ",
    );
    effect.extend(layout.wrap(
        "다음 시작 때 저장된 이력에서 이어갈 수 있습니다.".split_whitespace(),
        " ",
    ));
    let buttons = ["계속 연동", "연동 종료"]
        .into_iter()
        .enumerate()
        .map(|(i, label)| {
            if i == usize::from(stop) {
                style(format!("[ › {label} ]")).reverse().bold().to_string()
            } else {
                format!("[   {label} ]")
            }
        });
    let buttons = layout.wrap(buttons, "    ");
    let keys = layout.hints(&["←→ 선택", "Enter 결정", "Esc 돌아가기"]);
    lines.extend(layout.sections(
        vec![title, effect, buttons, keys],
        layout.height.saturating_sub(lines.len()),
    ));
    lines
}

struct Terminal(Termios);

impl Terminal {
    fn open() -> io::Result<Self> {
        let saved = tcgetattr(io::stdin())?;
        let mut mode = saved.clone();
        mode.local_modes
            .remove(LocalModes::ICANON | LocalModes::ECHO | LocalModes::ECHONL | LocalModes::ISIG);
        tcsetattr(io::stdin(), OptionalActions::Now, &mode)?;
        let screen = Self(saved);
        io::stdout().write_all(b"\x1b[?1049h\x1b[?25l")?;
        Ok(screen)
    }

    async fn key(&self) -> io::Result<Key> {
        // Only enter the blocking console key decoder with input ready. No reader
        // outlives the screen or keeps its terminal mode after a disconnect.
        while rustix::io::ioctl_fionread(io::stdin())? == 0 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        terminal_key(&mut || Term::stdout().read_key_raw())
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = tcsetattr(io::stdin(), OptionalActions::Now, &self.0);
        let _ = io::stdout().lock().write_all(b"\x1b[?25h\x1b[?1049l");
        let _ = io::stdout().flush();
    }
}

pub async fn monitor(config: &Config, can_stop: bool) -> Result<MonitorExit> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(Error("monitor-terminal-required"));
    }
    let dir = &config.state_dir;
    let path = dir.join(SOCKET);
    let mut frame = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Ok(frame) = read_frame(&path).await {
                break frame;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .map_err(|_| connection_error(dir, Error("monitor-unavailable")))?;
    if std::env::var_os("NO_COLOR").is_some_and(|s| !s.is_empty()) {
        console::set_colors_enabled(false);
    }
    let mut interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let screen = Terminal::open()?;
    let mut page = None;
    let mut confirm = None;
    let mut pending_action = None;
    let mut shown_skips = None;
    let mut index = 0usize;
    let mut lookup = None;
    let mut mail = None;
    let mut refresh = false;
    let mut previous = Vec::new();
    let mut tick = tokio::time::interval(Duration::from_millis(500));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        if shown_skips != frame.skip_token {
            shown_skips.clone_from(&frame.skip_token);
            index = 0;
            refresh = true;
        }
        if refresh {
            mail = None;
            lookup = shown_skips
                .clone()
                .map(|token| Box::pin(skipped::load(config, token, index)));
            refresh = false;
        }
        let layout = Layout::terminal();
        let mut display = frame.clone();
        display.resolve_paused_names(config);
        display.current_skip = shown_skips.as_ref().map(|_| (index, mail.clone()));
        if let Some((serial, text)) = pending_action {
            if serial == frame.action_serial {
                display.action_reply = String::from(text);
                display.reply_until = i64::MAX;
            } else {
                pending_action = None;
            }
        }
        let (lines, pages) = match confirm {
            Some(stop) => (stop_confirmation(&layout, stop), 0),
            None => display.lines(&layout, page, now(), can_stop),
        };
        if lines != previous {
            let mut output = String::from("\x1b[H");
            for (i, line) in lines.iter().enumerate() {
                if i > 0 {
                    output.push_str("\r\n");
                }
                output.push_str("  ");
                output.push_str(&layout.clip(line));
                output.push_str("\x1b[K");
            }
            output.push_str("\x1b[J");
            let mut stdout = io::stdout().lock();
            stdout.write_all(output.as_bytes())?;
            stdout.flush()?;
            previous = lines;
        }
        tokio::select! {
            _ = interrupt.recv() => break,
            _ = terminate.recv() => break,
            result = async { lookup.as_mut().expect("active lookup").await }, if lookup.is_some() => {
                mail = Some(result.unwrap_or_default());
                lookup = None;
            }
            key = screen.key() => {
                let key = match key {
                    Ok(Key::CtrlC | Key::Char('\x03' | '\x04')) => break,
                    Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => break,
                    other => other?,
                };
                match (confirm, key) {
                    (None, Key::Char('t' | 'T')) if pending_action.is_none() && frame.can_retry() => {
                        Action::Retry.send(dir).await?;
                        pending_action = Some((frame.action_serial, "재시도를 요청했습니다."));
                    }
                    (None, Key::Char('r' | 'R')) if pending_action.is_none() && frame.reasons.contains_key(UNCONFIRMED_MOVE) => {
                        Action::Review.send(dir).await?;
                        pending_action = Some((frame.action_serial, "재확인을 요청했습니다. 진행 중인 작업이 끝나면 확인합니다."));
                    }
                    (None, Key::Char('d' | 'D')) if pending_action.is_none() => {
                        if let Some(token) = &frame.skip_token {
                            Action::Dismiss(token.clone()).send(dir).await?;
                            pending_action = Some((frame.action_serial, "표시된 메일의 알림을 닫고 있습니다."));
                        }
                    }
                    (None, Key::Char('s' | 'S')) if can_stop => confirm = Some(false),
                    (Some(_), Key::ArrowRight | Key::ArrowDown) => confirm = Some(true),
                    (Some(_), Key::ArrowLeft | Key::ArrowUp) => confirm = Some(false),
                    (Some(true), Key::Enter) => return Ok(MonitorExit::StopRequested),
                    (Some(_), Key::Escape | Key::Enter) => confirm = None,
                    (None, key @ (Key::ArrowLeft | Key::ArrowRight)) if shown_skips.is_some() => {
                        let total = frame.reasons.get(GMAIL_SKIPPED).copied().unwrap_or(0);
                        let next = if key == Key::ArrowLeft { index.saturating_sub(1) }
                            else { (index + 1).min(total.saturating_sub(1)) };
                        if index != next {
                            index = next;
                            page = page.map(|_| 0);
                            refresh = true;
                        }
                    }
                    (None, Key::Enter) => {
                        if page.is_none() && mail.is_some() { refresh = true; }
                        page = match page {
                            None if frame.has_details() => Some(0),
                            Some(p) if p + 1 < pages => Some(p + 1),
                            _ => None,
                        };
                    }
                    _ => (),
                }
            }
            _ = tick.tick() => {
                frame = tokio::time::timeout(Duration::from_secs(2), read_frame(&path)).await
                    .ok().and_then(|result| result.ok())
                    .ok_or_else(|| connection_error(dir, Error("monitor-disconnected")))?;
                if !frame.has_details() { page = None; }
            }
        }
    }
    Ok(MonitorExit::Closed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use console::strip_ansi_codes;

    fn exclusions(code: &str, n: usize) -> BTreeMap<String, usize> {
        [(crate::error::exclusion_reason(Some(code)).to_owned(), n)].into()
    }

    fn screen_text(rows: &[String]) -> String {
        rows.iter()
            .map(|row| strip_ansi_codes(row))
            .map(|row| {
                row.trim()
                    .trim_matches('│')
                    .trim()
                    .trim_start_matches("↳ ")
                    .to_owned()
            })
            .filter(|line| !line.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn bar_uses_the_terminal_width_and_preserves_small_nonempty_groups() {
        let bar_text = bar(&[12, 7, 27, 157], 76);
        assert_eq!(
            strip_ansi_codes(&bar_text),
            format!(
                "{}{}{}{}",
                "█".repeat(4),
                "▓".repeat(3),
                "▒".repeat(10),
                "░".repeat(59)
            )
        );
        for width in 0..80 {
            assert_eq!(measure_text_width(&bar(&[0; 4], width)), width);
            let text = bar(&[1, 50_000, 1, 1], width);
            assert_eq!(measure_text_width(&text), width);
            if width >= 4 {
                assert!("█▓▒░".chars().all(|ch| text.contains(ch)));
            }
        }
    }

    #[test]
    fn unchanged_counts_can_be_active_quiet_or_waiting_until_the_worker_reports_again() {
        let legacy = r#"{"counts":null,"previous_held":0,"reasons":{},"activity":"","issue":"","next_check":null}"#;
        let mut frame: Frame = serde_json::from_str(legacy).unwrap();
        let layout = Layout {
            width: 76,
            height: 24,
        };
        let render = |f: &Frame, time| screen_text(&f.lines(&layout, None, time, true).0);
        assert!(render(&frame, 100).contains("상태 미확인"));
        frame.observe(
            QueueProgress {
                completed: 20,
                waiting: 98,
                ..Default::default()
            },
            BTreeMap::new(),
            None,
        );
        frame.working(Work::GmailRead, 100);
        let active = render(&frame, 107);
        assert!(
            active.contains("▶ 처리 중")
                && active.contains("Gmail 읽음 상태 확인")
                && active.contains("마지막 활동 7초 전")
        );
        let quiet = render(&frame, 160);
        assert!(
            quiet.contains("진행 확인 지연")
                && quiet.contains("1분 0초 전")
                && !quiet.contains("연동이 중지")
        );
        frame.working(Work::GmailRead, 161);
        assert!(render(&frame, 161).contains("마지막 활동 방금"));
        frame.wait_until(240, None);
        assert!(render(&frame, 200).contains("다음 확인까지 40초"));
        assert!(render(&frame, 241).contains("다음 작업 신호 대기"));
        assert!(render(&frame, 300).contains("진행 확인 지연"));
        frame.wait_until(400, Some(Error("network")));
        assert!(render(&frame, 300).contains("다시 시도하기까지 100초"));
        frame.working(Work::Mail, 401);
        assert!(render(&frame, 402).contains("▶ 처리 중"));
        assert!(!render(&frame, 402).contains("다시 시도하기까지"));
    }

    #[test]
    fn socket_loss_is_reported_as_stopped_only_when_the_worker_lock_is_free() {
        let dir = tempfile::tempdir().unwrap();
        let disconnected = Error("monitor-disconnected");
        assert_eq!(connection_error(dir.path(), disconnected), disconnected);
        let worker = crate::state::lock(dir.path()).unwrap();
        assert_eq!(connection_error(dir.path(), disconnected), disconnected);
        drop(worker);
        assert_eq!(
            connection_error(dir.path(), disconnected),
            Error("monitor-stopped")
        );
    }

    #[test]
    fn paused_mailboxes_stay_visible_without_publishing_their_names() {
        let dir = tempfile::tempdir().unwrap();
        let mut config: Config = toml::from_str(include_str!("../config.example.toml")).unwrap();
        config.state_dir = dir.path().join("state");
        crate::state::prepare_dir(&config.state_dir).unwrap();
        let state = State::create(&config.state_dir, &config).unwrap();
        let private = mailbox_name("개인 보관함");
        config.extra_folders.push("개인 보관함".into());
        config.folders.push(private.clone());
        config.folders.push("SNS".into());
        for name in ["INBOX", &private, "SNS", "retired"] {
            state.add_folder(name, 0, 3, 100).unwrap();
        }
        state
            .db
            .execute("UPDATE folders SET blocked=1 WHERE name<>'SNS'", [])
            .unwrap();
        state
            .set("folder-block-reason:INBOX", "uidnext-regressed")
            .unwrap();
        state
            .set(
                &format!("folder-block-reason:{private}"),
                "source-uid-reused",
            )
            .unwrap();
        let mut frame = Frame::default();
        frame.observe(
            QueueProgress::default(),
            BTreeMap::new(),
            Some(Error("uidnext-regressed")),
        );
        frame.refresh_notices(&state, &config.folders).unwrap();
        frame.begin_cycle();
        frame.wait_until(200, None);
        let wire = serde_json::to_string(&frame).unwrap();
        assert!(!wire.contains(&private) && !wire.contains("개인 보관함"));
        let mut display: Frame = serde_json::from_str(&wire).unwrap();
        display.resolve_paused_names(&config);
        assert!(display.has_details());
        for (width, height) in [(76, 24), (38, 16)] {
            let layout = Layout { width, height };
            let overview = display.lines(&layout, None, 100, true).0;
            assert!(screen_text(&overview).contains("연동 멈춤"));
            let mut all = String::new();
            for i in 0..10 {
                let (lines, pages) = display.lines(&layout, Some(i), 100, true);
                assert!(
                    lines.len() <= height
                        && lines.iter().all(|line| measure_text_width(line) <= width)
                );
                all.push_str(&screen_text(&lines));
                if i + 1 >= pages {
                    break;
                }
            }
            for text in [
                "받은메일함",
                "개인 보관함",
                "나머지 메일함 1개",
                "uidnext-regressed",
                "source-uid-reused",
                "자동으로 재개",
            ] {
                assert!(all.contains(text), "{width} {text} {all}");
            }
        }
        state
            .db
            .execute("UPDATE folders SET blocked=0", [])
            .unwrap();
        frame.refresh_notices(&state, &config.folders).unwrap();
        assert!(!frame.has_details());
    }

    #[test]
    fn skipped_mail_shows_provider_locations_and_keeps_private_fields_off_the_feed() {
        let mut frame = Frame::default();
        frame.observe(
            QueueProgress {
                held: 2,
                ..Default::default()
            },
            exclusions("existing-mail-in-spam-or-trash", 2),
            None,
        );
        frame.skip_token = Some("opaque".into());
        frame.current_skip = Some((
            1,
            Some(MailDetail {
                subject: Some("배송 안내".into()),
                gmail: Some("스팸함"),
                naver: Some("주문 내역".into()),
            }),
        ));
        let layout = Layout {
            width: 76,
            height: 24,
        };
        let screen = screen_text(&frame.lines(&layout, None, 0, false).0);
        let words = screen.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            words.contains("2 / 2 제목 배송 안내 Gmail 스팸함 네이버 주문 내역"),
            "{words}"
        );
        assert!(words.contains("←→ 다른 메일"));
        assert!(words.contains("D 알림 2통 모두 닫기"));
        let wire = serde_json::to_string(&frame).unwrap();
        assert!(!wire.contains("배송 안내") && !wire.contains("주문 내역"));
        frame.current_skip = Some((
            0,
            Some(MailDetail {
                subject: Some("다른 메일".into()),
                naver: Some("휴지통".into()),
                gmail: None,
            }),
        ));
        let compact = Layout {
            width: 26,
            height: 11,
        };
        let (_, pages) = frame.lines(&compact, Some(0), 0, false);
        let mut all = String::new();
        for page in 0..pages {
            let (rows, _) = frame.lines(&compact, Some(page), 0, false);
            assert!(
                rows.len() <= compact.height
                    && rows.iter().all(|l| measure_text_width(l) <= compact.width)
            );
            all.push_str(&screen_text(&rows));
        }
        assert!(
            all.contains("위치 확인 안 됨") && all.contains("휴지통"),
            "{all}"
        );
        assert!(!all.contains("주문 내역"));
        frame.observe(
            QueueProgress {
                held: 1,
                ..Default::default()
            },
            exclusions("existing-mail-in-spam-or-trash", 1),
            None,
        );
        let single = screen_text(&frame.lines(&layout, None, 0, false).0);
        assert!(single.contains("다른 메일") && single.contains("D 이 알림 닫기"));
        assert!(!single.contains("←→") && !single.contains("1 / 1"));
    }

    #[test]
    fn dashboard_shows_cumulative_exclusions_and_explains_the_retry_policy() {
        let initial = QueueProgress {
            completed: 12,
            retrying: 7,
            held: 2,
            waiting: 182,
            ..Default::default()
        };
        let mut view = Frame::default();
        let mut reasons = exclusions("source-missing", 2);
        view.observe(initial, reasons.clone(), None);
        for n in 1..=25 {
            reasons.extend(exclusions("existing-mail-in-spam-or-trash", n));
            view.observe(
                QueueProgress {
                    held: 2 + n,
                    waiting: 182 - n,
                    ..initial
                },
                reasons.clone(),
                Some(Error("existing-mail-in-spam-or-trash")),
            );
        }
        view.wait_until(160, None);
        for layout in [
            Layout {
                width: 76,
                height: 24,
            },
            Layout {
                width: 35,
                height: 15,
            },
        ] {
            let (rows, _) = view.lines(&layout, None, 100, true);
            let text = screen_text(&rows);
            assert!(
                ["203통", "27통", "157통", "기존 2통 + 이번 25통"]
                    .iter()
                    .all(|item| text.contains(item)),
                "{text}"
            );
            assert!(
                text.contains("60초")
                    && text.contains("자동 재확인")
                    && text.contains("Enter 건너뛴 이유")
            );
            assert!(
                text.contains("25통 · Gmail 스팸함") && !text.contains("(외"),
                "{text}"
            );
            assert!(
                text.contains("건너뛴 27통은 자동으로 다시 처리하지 않습니다."),
                "{text}"
            );
            assert!(
                rows.len() <= layout.height
                    && rows
                        .iter()
                        .all(|row| measure_text_width(row) <= layout.width)
            );
            let (_, pages) = view.lines(&layout, Some(0), 101, true);
            let all = (0..pages)
                .map(|page| {
                    let (open, _) = view.lines(&layout, Some(page), 101, true);
                    assert!(
                        open.len() <= layout.height
                            && open
                                .iter()
                                .all(|row| measure_text_width(row) <= layout.width)
                    );
                    screen_text(&open)
                })
                .collect::<Vec<_>>()
                .join(" ");
            assert!(
                all.contains("25통 · Gmail 스팸함") && all.contains("2통 · 네이버"),
                "{all}"
            );
        }
        view.begin_cycle();
        assert_eq!(view.previous_held, 27);
        assert_eq!(view.reasons, reasons);
        let next = screen_text(
            &view
                .lines(
                    &Layout {
                        width: 76,
                        height: 24,
                    },
                    None,
                    102,
                    true,
                )
                .0,
        );
        assert!(next.contains("25통 · Gmail 스팸함") && !next.contains("이번 0통"));
    }

    #[test]
    fn dashboard_lists_the_129_moves_and_the_one_gmail_match_under_the_130_exclusions() {
        let mut frame = Frame::default();
        let mut counts = QueueProgress {
            completed: 89,
            held: 130,
            ..Default::default()
        };
        counts.naver.move_check = 129;
        let mut reasons = exclusions("existing-mail-in-spam-or-trash", 1);
        reasons.insert(UNCONFIRMED_MOVE.to_owned(), 129);
        frame.observe(counts, reasons, None);
        frame.working(Work::GmailRead, 100);
        for (width, height) in [(76, 24), (35, 15)] {
            let layout = Layout { width, height };
            let (rows, _) = frame.lines(&layout, None, 101, true);
            let text = screen_text(&rows);
            assert!(rows.len() <= height && rows.iter().all(|r| measure_text_width(r) <= width));
            for item in [
                "전체 219통",
                "처리 중",
                "Gmail 읽음 상태 확인",
                "89통",
                "메일별 확인 상태",
                "129통 · 네이버 휴지통",
                "1통 · Gmail 스팸함이나 휴지통",
                "Enter 확인 방법",
            ] {
                assert!(text.contains(item), "{item} missing in {text}");
            }
            assert_eq!(text.matches("129통").count(), 1);
            assert!(
                !text.contains("자동 재확인")
                    && !text.contains("처리 대기")
                    && !text.contains("(외")
            );
            assert!(text.find("129통").unwrap() < text.find("1통 · Gmail").unwrap());
            let (_, pages) = frame.lines(&layout, Some(0), 101, true);
            let detail = (0..pages)
                .map(|p| screen_text(&frame.lines(&layout, Some(p), 101, true).0))
                .collect::<Vec<_>>()
                .join(" ");
            assert!(
                detail.contains("원래 메일함과 휴지통") && detail.contains("unhealthy"),
                "{detail}"
            );
        }
    }

    #[test]
    fn recovery_detail_separates_arrival_search_from_automatic_retries() {
        for (retrying, label) in [(1, "도착 확인 중"), (2, "처리 확인 중")] {
            let mut frame = Frame::default();
            frame.observe(
                QueueProgress {
                    retrying,
                    unconfirmed: 1,
                    held: 1,
                    recoverable_files: 1,
                    ..Default::default()
                },
                exclusions("non-crlf-mime", 1),
                None,
            );
            frame.wait_until(160, None);
            for (width, height) in [(76, 24), (38, 15)] {
                let layout = Layout { width, height };
                let (rows, _) = frame.lines(&layout, None, 100, true);
                let text = screen_text(&rows);
                assert!(
                    text.contains(label) && text.contains("T 지금 재시도"),
                    "{text}"
                );
                let pages = frame.lines(&layout, Some(0), 100, true).1;
                let detail = (0..pages)
                    .map(|page| {
                        let lines = frame.lines(&layout, Some(page), 100, true).0;
                        assert!(
                            lines.len() <= height
                                && lines.iter().all(|l| measure_text_width(l) <= width)
                        );
                        screen_text(&lines)
                    })
                    .collect::<Vec<_>>()
                    .join(" ");
                assert!(
                    detail.contains("자동으로 다시 보내지 않습니다.")
                        && detail.contains("원문 파일로")
                        && detail.contains("docker compose run --rm bridge recover"),
                    "{detail}"
                );
            }
        }
    }

    #[test]
    fn older_frames_only_attribute_exclusions_with_a_recorded_reason() {
        let saved = r#"{"counts":{"completed":0,"retrying":0,"held":5,"waiting":0},"previous_held":3,"reasons":{"네이버 원본 없음":2},"activity":"","issue":"","next_check":null}"#;
        let frame: Frame = serde_json::from_str(saved).unwrap();
        let screen = screen_text(
            &frame
                .lines(
                    &Layout {
                        width: 76,
                        height: 24,
                    },
                    Some(0),
                    0,
                    true,
                )
                .0,
        );
        assert!(screen.contains("건너뛴 5통은 자동으로 다시 처리하지 않습니다."));
        assert!(screen.contains("2통 · 네이버 원본 없음"));
        assert!(screen.contains(&format!("3통 · {}", crate::error::UNKNOWN_EXCLUSION)));
    }

    #[test]
    fn label_alert_stays_scoped_to_one_message_as_other_mail_completes() {
        let counts = QueueProgress {
            completed: 14,
            retrying: 8,
            held: 28,
            waiting: 154,
            ..Default::default()
        };
        let mut frame = Frame::default();
        frame.observe(counts, exclusions("source-missing", 28), None);
        frame.observe(
            counts,
            exclusions("source-missing", 28),
            Some(Error("copy-label-unverified")),
        );
        frame.observe(
            QueueProgress {
                completed: 15,
                waiting: 153,
                ..counts
            },
            exclusions("source-missing", 28),
            None,
        );
        for width in [35, 76] {
            let (rows, _) = frame.lines(&Layout { width, height: 24 }, None, 0, false);
            let text = screen_text(&rows);
            assert!(
                text.contains("자동 재확인") && text.contains("Gmail에서 찾은 메일 1통의 라벨")
            );
            assert!(text.contains("재전송 없이 이 메일만 다시 확인합니다."));
            assert!(text.contains("204통") && text.contains("15통"));
            assert!(!text.contains("copy-label-unverified"));
            assert!(rows.iter().all(|line| measure_text_width(line) <= width));
        }
        assert_eq!(frame.reasons, exclusions("source-missing", 28));
    }

    #[test]
    fn gmail_alert_shows_scope_and_next_step_with_the_diagnostic_code_in_details() {
        let counts = QueueProgress {
            completed: 12,
            retrying: 2,
            held: 0,
            waiting: 190,
            ..Default::default()
        };
        let error = Error("gmail-imap-extension-missing");
        let mut frame = Frame::default();
        frame.observe(counts, BTreeMap::new(), None);
        frame.observe(counts, BTreeMap::new(), Some(error));
        for (width, height) in [(76, 24), (35, 15), (28, 14)] {
            let layout = Layout { width, height };
            let render = |page| {
                let (rows, pages) = frame.lines(&layout, page, 0, true);
                assert_eq!(rows.len(), height);
                assert!(rows.iter().all(|row| measure_text_width(row) <= width));
                if page.is_none() {
                    let visible: Vec<_> = rows.iter().map(|r| strip_ansi_codes(r)).collect();
                    let top = visible.iter().position(|r| r.starts_with('╭')).unwrap();
                    let bottom = visible.iter().position(|r| r.starts_with('╰')).unwrap();
                    let keys = visible
                        .iter()
                        .position(|r| r.contains("Enter 알림 상세"))
                        .unwrap();
                    assert!(top > 0 && bottom > top + 1 && keys > bottom);
                    for row in &visible[top..=bottom] {
                        assert_eq!(measure_text_width(row), width);
                    }
                    for row in &visible[top + 1..bottom] {
                        assert!(row.starts_with('│') && row.ends_with('│'));
                    }
                    assert!(visible.last().unwrap().contains("Ctrl+C 화면 닫기"));
                    if width == 76 {
                        assert!(visible[top - 1].is_empty() && visible[keys - 1].starts_with('─'));
                    }
                }
                (screen_text(&rows), pages)
            };
            let (main, _) = render(None);
            assert!(
                ["204통", "12통", "2통", "190통", "자동 재확인"]
                    .iter()
                    .all(|s| main.contains(s)),
                "{main}"
            );
            assert!(main.contains("이번 Gmail 연결에서는 메일과 라벨을 확인할 수 없었습니다."));
            assert!(main.contains("이 메일은 다시 확인합니다. 다른 메일은 계속 처리합니다."));
            assert!(main.contains("Enter 알림 상세") && main.contains("S 연동 종료"));
            assert!(!main.contains(error.0) && !main.contains("오류 코드"));
            let mut active = frame.clone();
            active.working(Work::Mail, 100);
            let active = screen_text(&active.lines(&layout, None, 105, true).0);
            assert!(
                ["처리 중", "204통", "12통", "2통", "190통"]
                    .iter()
                    .all(|word| active.contains(word)),
                "{active}"
            );
            let (_, pages) = render(Some(0));
            let detail = (0..pages)
                .map(|p| render(Some(p)).0)
                .collect::<Vec<_>>()
                .join(" ");
            assert!(
                detail.contains("진단 코드") && detail.contains(error.0),
                "{detail}"
            );
        }

        frame.wait_until(65, Some(error));
        let text = frame
            .lines(
                &Layout {
                    width: 76,
                    height: 24,
                },
                None,
                5,
                true,
            )
            .0
            .join(" ");
        assert!(text.contains("재시도 대기") && text.contains("60초"));
        assert!(!text.contains("다른 메일은 계속 처리합니다."));
    }

    #[test]
    fn naver_work_remains_visible_after_restart_without_inflating_the_mail_total() {
        let mut frame = Frame::default();
        let mut counts = QueueProgress {
            completed: 2,
            ..Default::default()
        };
        counts.naver.read_pending = 1;
        counts.naver.move_check = 1;
        frame.observe(counts, BTreeMap::new(), None);
        frame.begin_cycle();
        for (width, height) in [(76, 24), (38, 13)] {
            let layout = Layout { width, height };
            let (rows, _) = frame.lines(&layout, None, 0, true);
            let summary = screen_text(&rows);
            for expected in [
                "전체 2통",
                "네이버 읽음 반영 대기",
                "네이버 휴지통 이동 확인 필요",
                "Enter",
            ] {
                assert!(summary.contains(expected), "{summary}");
            }
            let (_, pages) = frame.lines(&layout, Some(0), 0, true);
            let all = (0..pages)
                .map(|page| screen_text(&frame.lines(&layout, Some(page), 0, true).0))
                .collect::<Vec<_>>()
                .join(" ");
            assert!(
                all.contains("자동으로 시도합니다.") && all.contains("확인해 주세요."),
                "{all}"
            );
        }
        let old = r#"{"completed":2,"retrying":0,"held":0,"waiting":0}"#;
        assert!(
            serde_json::from_str::<QueueProgress>(old)
                .unwrap()
                .naver
                .rows()
                .next()
                .is_none()
        );
    }

    #[test]
    fn manual_checks_and_unknown_errors_never_promise_an_automatic_retry() {
        let mut frame = Frame::default();
        let layout = Layout {
            width: 76,
            height: 24,
        };
        for (error, expected) in [
            (
                Error("naver-read-timeout"),
                "네이버 원본이 읽음 상태인지 확인합니다.",
            ),
            (Error("permission"), "메일 접근 권한을 확인해 주세요."),
            (Error("future-mail-error"), "이번 작업을 마치지 못했습니다."),
        ] {
            frame.observe(QueueProgress::default(), BTreeMap::new(), Some(error));
            let main = screen_text(&frame.lines(&layout, None, 0, false).0);
            assert!(main.contains(expected) && !main.contains("자동 재확인"));
            assert!(!main.contains(error.0));
            let detail = frame.lines(&layout, Some(0), 0, false).0.join(" ");
            assert!(detail.contains(error.0));
        }
    }

    #[test]
    fn narrow_detail_pages_keep_both_the_alert_code_and_the_hold_reason() {
        let mut frame = Frame::default();
        frame.observe(
            QueueProgress::default(),
            BTreeMap::new(),
            Some(Error("gmail-imap-capability-unconfirmed")),
        );
        frame.observe(
            QueueProgress {
                held: 1,
                ..Default::default()
            },
            exclusions("existing-mail-in-spam-or-trash", 1),
            Some(Error("existing-mail-in-spam-or-trash")),
        );
        let layout = Layout {
            width: 27,
            height: 10,
        };
        let (_, pages) = frame.lines(&layout, Some(0), 0, true);
        assert!(pages > 1);
        let mut all = String::new();
        for page in 0..pages {
            let (rows, _) = frame.lines(&layout, Some(page), 0, true);
            assert!(
                rows.len() <= layout.height
                    && rows.iter().all(|r| measure_text_width(r) <= layout.width)
            );
            all.push_str(&rows.join(""));
        }
        assert!(all.contains("gmail-imap-capability-unconfirmed"));
        assert!(all.contains("1통 · Gmail 스팸함"));
    }

    #[tokio::test]
    async fn attaching_reads_the_latest_frame_and_detaching_leaves_the_feed_running() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(SOCKET);
        let feed = Feed::open(dir.path()).unwrap();
        assert!(read_frame(&path).await.unwrap().counts.is_none());
        let mut frame = Frame::default();
        frame.observe(
            QueueProgress {
                held: 2,
                ..Default::default()
            },
            exclusions("source-missing", 2),
            None,
        );
        frame.observe(
            QueueProgress {
                held: 3,
                ..Default::default()
            },
            exclusions("source-missing", 3),
            Some(Error("source-missing")),
        );
        feed.publish(&frame);
        for _ in 0..2 {
            let latest = read_frame(&path).await.unwrap();
            assert_eq!((latest.previous_held, latest.counts.unwrap().held), (2, 3));
            assert_eq!(latest.reasons, exclusions("source-missing", 3));
        }
        drop(feed);
        assert!(!path.exists());
    }
}

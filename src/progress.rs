use crate::{
    engine::{Report, Work},
    error::{Error, Result, UNKNOWN_EXCLUSION},
    menu::{Layout, bar, segment, terminal_key},
    now,
    state::QueueProgress,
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
    net::{UnixListener, UnixStream},
    sync::watch,
    task::JoinHandle,
};

const SOCKET: &str = "progress.sock";
const QUIET_SECONDS: i64 = 60;
const EXCLUSION_POLICY: &str = "자동 재시도 없음 · 네이버 읽음 반영 없음";

// Only counts and fixed application messages cross this local, read-only connection.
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
            "authentication" | "permission" | "capacity" | "naver-read-timeout" => FollowUp::Check,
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
            | "copy-outcome-unknown"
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
                "자동 재확인",
                if matches!(
                    self.code.as_str(),
                    "copy-label-unverified" | "gmail-append-response-timeout"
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

impl Frame {
    pub fn begin_cycle(&mut self) {
        *self = Self {
            counts: self.counts,
            previous_held: self.counts.map_or(0, |counts| counts.held),
            reasons: std::mem::take(&mut self.reasons),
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
        self.notice.is_some() || self.counts.is_some_and(|c| c.held > 0)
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
        if let Some(e) = issue.filter(|_| counts.held <= previous.unwrap_or(counts).held) {
            self.set_notice(e, false);
        }
    }

    fn exclusion_counts(&self) -> impl Iterator<Item = (&str, usize)> {
        // Older monitor frames only supplied reasons for the current cycle.
        let missing = self
            .counts
            .map_or(0, |c| c.held)
            .saturating_sub(self.reasons.values().sum());
        self.reasons
            .iter()
            .map(|(reason, n)| (reason.as_str(), *n))
            .chain((missing > 0).then_some((UNKNOWN_EXCLUSION, missing)))
    }

    fn exclusion_summary(&self, layout: &Layout, room: usize) -> Vec<String> {
        let Some((reason, count)) = self.exclusion_counts().max_by_key(|(_, count)| *count) else {
            return Vec::new();
        };
        let remaining = self.counts.map_or(0, |c| c.held).saturating_sub(count);
        let mut text = format!("제외 사유 · {count}통 · {reason}");
        if remaining > 0 {
            text.push_str(&format!(" (외 {remaining}통)"));
        }
        let mut lines = layout.wrap(text.split_whitespace(), " ");
        let policy = layout.wrap(EXCLUSION_POLICY.split(" · "), " · ");
        if lines.len() + policy.len() > room {
            lines.clear();
        }
        lines.extend(policy);
        lines.truncate(room);
        lines
            .into_iter()
            .map(|s| style(s).yellow().to_string())
            .collect()
    }

    pub fn finish(&mut self, report: &Report) {
        let mut actions = report.mail_actions();
        // Pending checks already include every receipt in the retrying group.
        let other_checks = report
            .pending_checks
            .saturating_sub(self.counts.map_or(0, |c| c.retrying));
        if other_checks > 0 {
            actions.push(format!("추가로 확인할 처리 기록 {other_checks}건"));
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
            Work::Mailboxes => "네이버 메일함 확인",
            Work::Account => "Gmail 계정 확인",
            Work::Mail => "네이버 메일 가져오기",
            Work::GmailRead => "Gmail 읽음 상태 확인",
            Work::NaverRead => "네이버 읽음 반영",
            Work::NaverTrash => "네이버 휴지통 처리",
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
            return self.detail_page(layout, page, can_stop, &badge);
        }
        let excluded = self.counts.is_some_and(|c| c.held > 0);
        let detail_key = match (self.notice.is_some(), excluded) {
            (true, true) => Some("Enter 알림·제외 사유"),
            (true, false) => Some("Enter 알림 상세"),
            (false, true) => Some("Enter 제외 사유"),
            (false, false) => None,
        };
        let footer = monitor_keys(layout, detail_key, can_stop);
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
        let exclusion_note = self.exclusion_summary(layout, available.saturating_sub(5));
        let summary_room = available - exclusion_note.len();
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
            let total: usize = values.iter().sum();
            let total_label = format!("전체 {total}통");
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
            let labels = ["연동 완료", "재확인 필요", "자동 처리 제외", "처리 대기"];
            if layout.width >= 56 && layout.height >= 18 {
                // Leave a gutter between the two columns and keep each number with its label.
                let metrics = labels
                    .into_iter()
                    .zip(values)
                    .enumerate()
                    .map(|(i, (label, n))| {
                        format!(
                            "{} {label}  {}",
                            segment(i, 1),
                            style(format!("{n}통")).bold()
                        )
                    })
                    .collect::<Vec<_>>();
                let mut groups = Vec::new();
                for pair in metrics.as_chunks::<2>().0 {
                    let width = layout.width / 2;
                    if measure_text_width(&pair[0]) + 2 <= width
                        && measure_text_width(&pair[1]) <= layout.width - width
                    {
                        groups.push(vec![format!(
                            "{}{}",
                            pad_str(&pair[0], width, Alignment::Left, None),
                            pair[1]
                        )]);
                    } else {
                        groups.push(pair.iter().map(|s| layout.clip(s)).collect());
                    }
                }
                if counts.held > self.previous_held {
                    let new = counts.held - self.previous_held;
                    groups.last_mut().unwrap().push(
                        style(format!("  기존 {}통 + 이번 {new}통", self.previous_held))
                            .dim()
                            .to_string(),
                    );
                }
                lines.extend(layout.sections(groups, summary_room.saturating_sub(lines.len())));
            } else if (!panel.is_empty() || excluded)
                && lines[header_len..].iter().filter(|r| !r.is_empty()).count() + labels.len()
                    > summary_room
            {
                let labels = ["완료", "재확인 필요", "자동 제외", "대기"];
                let groups = labels
                    .into_iter()
                    .zip(values)
                    .map(|(label, n)| format!("{label} {n}통"))
                    .collect::<Vec<_>>();
                let compact: Vec<_> = groups
                    .chunks(2)
                    .flat_map(|pair| layout.wrap(pair, "  "))
                    .collect();
                if graph_index - header_len + 1 + compact.len() > summary_room {
                    lines.truncate(graph_index);
                    // The badge still shows the worker state when only the two count rows fit.
                    if task_row < graph_index
                        && lines.len() - header_len + compact.len() > summary_room
                    {
                        lines.remove(task_row);
                    }
                }
                lines.extend(compact);
            } else {
                let label_width = labels
                    .iter()
                    .map(|s| measure_text_width(s))
                    .max()
                    .unwrap_or(0);
                let amount_width =
                    measure_text_width(&format!("{}통", values.iter().max().unwrap_or(&0)));
                for (i, (label, value)) in labels.into_iter().zip(values).enumerate() {
                    let mark = segment(i, 1);
                    let amount = format!("{value}통");
                    let row = format!(
                        "{mark} {}  {}",
                        pad_str(label, label_width, Alignment::Left, None),
                        pad_str(&amount, amount_width, Alignment::Right, None)
                    );
                    let row = if measure_text_width(&row) <= layout.width {
                        row
                    } else {
                        layout.columns(&format!("{mark} {label}"), &amount)
                    };
                    if i == 2 && value > self.previous_held {
                        let new = value.saturating_sub(self.previous_held);
                        let parts = format!("기존 {}통 + 이번 {new}통", value - new);
                        let with_parts = format!("{row}  {}", style(format!("({parts})")).dim());
                        if measure_text_width(&with_parts) <= layout.width {
                            lines.push(with_parts);
                        } else {
                            lines.push(row);
                            let wrapped = layout.wrap(parts.split_whitespace(), " ");
                            let used = lines[header_len..].iter().filter(|r| !r.is_empty()).count();
                            // Keep the final waiting count visible before the optional breakdown.
                            if used + wrapped.len() < summary_room {
                                lines.extend(
                                    wrapped.into_iter().map(|s| style(s).dim().to_string()),
                                );
                            }
                        }
                    } else {
                        lines.push(row);
                    }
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
        if !exclusion_note.is_empty() && lines.len() < summary_room {
            lines.push(String::new());
        }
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
    ) -> (Vec<String>, usize) {
        let close = monitor_keys(layout, Some("Enter 접기"), can_stop);
        let next = monitor_keys(layout, Some("Enter 다음 쪽"), can_stop);
        let footer_height = close.len().max(next.len());
        let mut lines = layout.brand();
        if layout.height >= 14 {
            lines.push(layout.rule(true));
        }
        let title = if self.notice.is_some() {
            "알림 상세"
        } else {
            "자동 처리 제외"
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
        let mut details = Vec::new();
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
        if let Some(counts) = self.counts.filter(|c| c.held > 0) {
            if !details.is_empty() {
                details.push(String::new());
            }
            details.push(
                style(layout.clip(&format!("누적 제외 사유 · {}통", counts.held)))
                    .bold()
                    .to_string(),
            );
            details.extend(layout.wrap(EXCLUSION_POLICY.split_whitespace(), " "));
            if counts.held > self.previous_held {
                let new = counts.held - self.previous_held;
                details.extend(layout.wrap(
                    [
                        format!("기존 {}통", self.previous_held),
                        format!("이번 {new}통"),
                    ],
                    " + ",
                ));
            }
            for (reason, count) in self.exclusion_counts() {
                if layout.height >= 18 {
                    details.push(String::new());
                }
                details
                    .extend(layout.wrap(format!("{count}통 · {reason}").split_whitespace(), " "));
            }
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
}

fn monitor_keys(layout: &Layout, detail: Option<&str>, can_stop: bool) -> Vec<String> {
    let keys = detail
        .into_iter()
        .chain(can_stop.then_some("S 연동 종료"))
        .chain(["Ctrl+C 화면 닫기"])
        .collect::<Vec<_>>();
    layout.hints(&keys)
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
}

impl Feed {
    // The daemon already owns the state directory's exclusive instance lock.
    pub fn open(dir: &Path) -> io::Result<Self> {
        let path = dir.join(SOCKET);
        if fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_socket()) {
            fs::remove_file(&path)?;
        }
        let socket = UnixListener::bind(&path)?;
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
        })
    }

    pub fn publish(&self, frame: &Frame) {
        self.latest.send_replace(frame.clone());
    }
}

impl Drop for Feed {
    fn drop(&mut self) {
        self.listener.abort();
        let _ = fs::remove_file(&self.path);
    }
}

async fn read_frame(path: &Path) -> io::Result<Frame> {
    let mut socket = UnixStream::connect(path).await?;
    let mut data = Vec::new();
    socket.read_to_end(&mut data).await?;
    Ok(serde_json::from_slice(&data)?)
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

pub async fn monitor(dir: &Path, can_stop: bool) -> Result<MonitorExit> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(Error("monitor-terminal-required"));
    }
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
    let mut previous = Vec::new();
    let mut tick = tokio::time::interval(Duration::from_millis(500));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        let layout = Layout::terminal();
        let (lines, pages) = match confirm {
            Some(stop) => (stop_confirmation(&layout, stop), 0),
            None => frame.lines(&layout, page, now(), can_stop),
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
            key = screen.key() => {
                let key = match key {
                    Ok(Key::CtrlC | Key::Char('\x03' | '\x04')) => break,
                    Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => break,
                    other => other?,
                };
                match (confirm, key) {
                    (None, Key::Char('s' | 'S')) if can_stop => confirm = Some(false),
                    (Some(_), Key::ArrowRight | Key::ArrowDown) => confirm = Some(true),
                    (Some(_), Key::ArrowLeft | Key::ArrowUp) => confirm = Some(false),
                    (Some(true), Key::Enter) => return Ok(MonitorExit::StopRequested),
                    (Some(_), Key::Escape | Key::Enter) => confirm = None,
                    (None, Key::Enter) => {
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
    fn dashboard_shows_cumulative_exclusions_and_explains_the_retry_policy() {
        let initial = QueueProgress {
            completed: 12,
            retrying: 7,
            held: 2,
            waiting: 182,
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
                    && text.contains("재확인 필요")
                    && text.contains("Enter 제외 사유")
            );
            assert!(
                text.contains("25통 · Gmail 스팸함") && text.contains("외 2통"),
                "{text}"
            );
            assert!(
                text.contains("자동 재시도 없음") && text.contains("네이버 읽음 반영 없음"),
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
        assert!(screen.contains("누적 제외 사유 · 5통"));
        assert!(screen.contains("2통 · 네이버 원본 없음"));
        assert!(screen.contains(&format!("3통 · {UNKNOWN_EXCLUSION}")));
    }

    #[test]
    fn label_alert_stays_scoped_to_one_message_as_other_mail_completes() {
        let counts = QueueProgress {
            completed: 14,
            retrying: 8,
            held: 28,
            waiting: 154,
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
                ["처리 중", "204통", "12통", "2통", "0통", "190통"]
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
    fn manual_checks_and_unknown_errors_never_promise_an_automatic_retry() {
        let mut frame = Frame::default();
        let layout = Layout {
            width: 76,
            height: 24,
        };
        for (error, expected) in [
            (Error("naver-read-timeout"), "읽음 상태를 확인해 주세요."),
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

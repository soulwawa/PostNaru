use crate::{
    engine::Report,
    error::{Error, Result},
    menu::{Layout, terminal_key},
    now,
    state::QueueProgress,
};
use console::{Alignment, Key, Term, measure_text_width, pad_str, style};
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

// Only counts and fixed application messages cross this local, read-only connection.
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Frame {
    counts: Option<QueueProgress>,
    previous_held: usize,
    reasons: BTreeMap<String, usize>,
    activity: String,
    issue: String,
    next_check: Option<i64>,
}

impl Frame {
    pub fn observe(&mut self, counts: QueueProgress, issue: Option<Error>) {
        let previous = self.counts.replace(counts);
        if previous.is_none() {
            self.previous_held = counts.held;
        }
        let added = counts.held.saturating_sub(previous.unwrap_or(counts).held);
        if added > 0 {
            let reason = match issue {
                Some(Error("existing-mail-in-spam-or-trash")) => {
                    "Gmail 스팸함 또는 휴지통에서 같은 메일 ID를 찾았습니다.".into()
                }
                Some(e) => e.progress_message().into_owned(),
                None => "보류 사유를 확인할 수 없습니다.".into(),
            };
            *self.reasons.entry(reason).or_default() += added;
        } else if let Some(e) = issue {
            self.issue = format!("최근 알림 · {}", e.progress_message());
        }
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
        if let Some(e) = error {
            self.issue = e.progress_message().into_owned();
        }
    }

    fn lines(
        &self,
        layout: &Layout,
        page: Option<usize>,
        time: i64,
        can_stop: bool,
    ) -> (Vec<String>, usize) {
        let mut lines = layout.brand();
        if layout.height >= 14 {
            lines.push(layout.rule(true));
        }
        let phase = match self.next_check {
            Some(at) if at > time => format!("다음 확인까지 {}초", at - time),
            _ => "확인 중…".into(),
        };
        if let Some(counts) = self.counts {
            let values = [
                counts.completed,
                counts.retrying,
                counts.held,
                counts.waiting,
            ];
            let total: usize = values.iter().sum();
            let heading = format!("전체 {total}통");
            if measure_text_width(&heading) + measure_text_width(&phase) + 2 <= layout.width {
                lines.push(layout.columns(&heading, &phase));
            } else {
                lines.push(layout.clip(&heading));
                lines.push(layout.clip(&phase));
            }
            lines.push(bar(&values, layout.width));
            if layout.height >= 18 {
                lines.push(String::new());
            }
            let labels = ["연동 완료", "재확인 필요", "보류", "처리 대기"];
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
                if i == 2 && value > 0 {
                    let new = value.saturating_sub(self.previous_held);
                    let parts = format!("기존 {}통 + 이번 {new}통", value - new);
                    let with_parts = format!("{row}  {}", style(format!("({parts})")).dim());
                    if measure_text_width(&with_parts) <= layout.width {
                        lines.push(with_parts);
                    } else {
                        lines.push(row);
                        lines.extend(
                            layout
                                .wrap(parts.split_whitespace(), " ")
                                .into_iter()
                                .map(|s| style(s).dim().to_string()),
                        );
                    }
                } else {
                    lines.push(row);
                }
            }
        } else {
            lines.push(layout.clip(&format!("동기화 현황 · {phase}")));
        }
        for text in [&self.activity, &self.issue]
            .into_iter()
            .filter(|s| !s.is_empty())
        {
            lines.extend(layout.wrap(text.split_whitespace(), " "));
        }
        if layout.height >= 14 {
            lines.push(layout.rule(false));
        }

        let mut pages = 0;
        let footer_with = |detail: Option<&str>| {
            layout.wrap(
                detail
                    .into_iter()
                    .chain(can_stop.then_some("S 연동 종료"))
                    .chain(["Ctrl+C 화면 닫기"]),
                "  ·  ",
            )
        };
        let mut footer = footer_with((!self.reasons.is_empty()).then_some(if page.is_some() {
            "Enter 접기"
        } else {
            "Enter 보류 사유 펼치기"
        }));
        if !self.reasons.is_empty()
            && let Some(page) = page
        {
            let mut details = Vec::new();
            for (reason, count) in &self.reasons {
                details
                    .extend(layout.wrap(format!("{count}통 · {reason}").split_whitespace(), " "));
            }
            if lines.len() + footer.len() + 2 > layout.height {
                lines = vec!["이번 보류 사유".to_owned()];
            }
            let space = layout
                .height
                .saturating_sub(lines.len() + footer.len() + 1)
                .max(1);
            pages = details.len().div_ceil(space);
            let page = page.min(pages.saturating_sub(1));
            lines.extend(details.into_iter().skip(page * space).take(space));
            if page + 1 < pages {
                footer = footer_with(Some("Enter 다음 사유"));
            }
        }
        lines.truncate(layout.height.saturating_sub(footer.len()));
        lines.extend(footer);
        (lines, pages)
    }
}

fn segment(index: usize, width: usize) -> String {
    let mark = ["█", "▓", "▒", "░"][index].repeat(width);
    match index {
        0 => style(mark).cyan(),
        1 => style(mark).blue(),
        2 => style(mark).yellow(),
        _ => style(mark).dim(),
    }
    .to_string()
}

fn bar(values: &[usize; 4], width: usize) -> String {
    let total: u128 = values.iter().map(|&n| n as u128).sum();
    if total == 0 {
        return style("─".repeat(width)).dim().to_string();
    }
    // Reserve a cell for each non-empty group when it fits, even for a single mail.
    let groups = values.iter().filter(|&&n| n > 0).count();
    let mut remaining_groups = groups;
    let mut sum = 0;
    let mut used = 0;
    let mut marks = String::new();
    for (i, &n) in values.iter().enumerate() {
        if n == 0 {
            continue;
        }
        remaining_groups -= 1;
        sum += n as u128;
        let mut end = ((sum * width as u128 + total / 2) / total) as usize;
        if width >= groups {
            end = end.clamp(used + 1, width - remaining_groups);
        }
        marks.push_str(&segment(i, end - used));
        used = end;
    }
    marks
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

pub enum MonitorExit {
    Closed,
    StopRequested,
}

fn stop_confirmation(layout: &Layout, stop: bool) -> Vec<String> {
    let mut lines = layout.brand();
    lines.push(layout.rule(true));
    lines.push(style("연동을 종료할까요?").bold().to_string());
    lines.extend(layout.wrap(
        "메일 가져오기와 읽음 반영을 멈춥니다.".split_whitespace(),
        " ",
    ));
    lines.extend(layout.wrap(
        "다음 시작 때 저장된 이력에서 이어갈 수 있습니다.".split_whitespace(),
        " ",
    ));
    lines.push(String::new());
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
    lines.extend(layout.wrap(buttons, "  "));
    lines.extend(layout.wrap(["← → 선택", "Enter 결정", "Esc 돌아가기"], "  ·  "));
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
    .map_err(|_| Error("monitor-unavailable"))?;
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
                            None if !frame.reasons.is_empty() => Some(0),
                            Some(p) if p + 1 < pages => Some(p + 1),
                            _ => None,
                        };
                    }
                    _ => (),
                }
            }
            _ = tick.tick() => {
                frame = tokio::time::timeout(Duration::from_secs(2), read_frame(&path)).await
                    .ok().and_then(|result| result.ok()).ok_or(Error("monitor-disconnected"))?;
                if frame.reasons.is_empty() { page = None; }
            }
        }
    }
    Ok(MonitorExit::Closed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use console::strip_ansi_codes;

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
    fn dashboard_keeps_the_cycle_baseline_and_only_opens_its_own_hold_reasons() {
        let initial = QueueProgress {
            completed: 12,
            retrying: 7,
            held: 2,
            waiting: 182,
        };
        let mut view = Frame::default();
        view.observe(initial, None);
        for n in 1..=25 {
            view.observe(
                QueueProgress {
                    held: 2 + n,
                    waiting: 182 - n,
                    ..initial
                },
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
            let text = rows.join("\n");
            assert!(
                text.contains("203통")
                    && text.contains("27통")
                    && text.contains("기존 2통 + 이번 25통")
            );
            assert!(
                text.contains("60초") && text.contains("재확인 필요") && text.contains("펼치기")
            );
            assert!(!text.contains("스팸함"));
            assert!(
                rows.len() <= layout.height
                    && rows
                        .iter()
                        .all(|row| measure_text_width(row) <= layout.width)
            );
            let (open, _) = view.lines(&layout, Some(0), 101, true);
            assert!(open.join(" ").contains("25통 · Gmail 스팸함"));
            assert!(
                open.len() <= layout.height
                    && open
                        .iter()
                        .all(|row| measure_text_width(row) <= layout.width)
            );
        }
        let mut next = Frame::default();
        next.observe(view.counts.unwrap(), None);
        assert_eq!(next.previous_held, 27);
        assert!(next.reasons.is_empty());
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
        frame.observe(counts, None);
        frame.observe(counts, Some(Error("copy-label-unverified")));
        frame.observe(
            QueueProgress {
                completed: 15,
                waiting: 153,
                ..counts
            },
            None,
        );
        for width in [35, 76] {
            let (rows, _) = frame.lines(&Layout { width, height: 24 }, None, 0, false);
            let text = rows.join(" ");
            assert!(text.contains("최근 알림 · Gmail에서 찾은 메일 1통의 라벨"));
            assert!(text.contains("재전송 없이 이 메일만 다시 확인합니다."));
            assert!(text.contains("204통") && text.contains("15통"));
            assert!(!text.contains("copy-label-unverified"));
            assert!(rows.iter().all(|line| measure_text_width(line) <= width));
        }
        assert!(frame.reasons.is_empty());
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
            None,
        );
        frame.observe(
            QueueProgress {
                held: 3,
                ..Default::default()
            },
            Some(Error("source-missing")),
        );
        feed.publish(&frame);
        for _ in 0..2 {
            let latest = read_frame(&path).await.unwrap();
            assert_eq!((latest.previous_held, latest.counts.unwrap().held), (2, 3));
            assert_eq!(latest.reasons.values().copied().sum::<usize>(), 1);
        }
        drop(feed);
        assert!(!path.exists());
    }
}

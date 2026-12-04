use crate::{
    config::{Config, GmailTransport},
    error::{Error, Result},
    state::QueueProgress,
    trash::PreviewProgress,
};
use console::{Alignment, Key, Term, measure_text_width, pad_str, style, truncate_str};
use std::{
    collections::BTreeMap,
    io::{self, Write},
    time::Duration,
};

pub(crate) enum Choice {
    Focused(usize),
    Typed(String),
    Back,
}

pub(crate) fn terminal_key(read: &mut impl FnMut() -> io::Result<Key>) -> io::Result<Key> {
    let key = read()?;
    // In application cursor mode, console returns the SS3 prefix and its final byte separately.
    if matches!(&key, Key::UnknownEscSeq(seq) if seq == &['O']) {
        return Ok(match read()? {
            Key::Char('A') => Key::ArrowUp,
            Key::Char('B') => Key::ArrowDown,
            Key::Char('C') => Key::ArrowRight,
            Key::Char('D') => Key::ArrowLeft,
            key @ (Key::CtrlC | Key::Char('\x04')) => key,
            _ => Key::Unknown,
        });
    }
    Ok(key)
}

fn next_key(read: &mut impl FnMut() -> io::Result<Key>) -> Result<Key> {
    match terminal_key(read) {
        Ok(Key::CtrlC | Key::Char('\x04')) => Err(Error("onboarding-cancelled")),
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Err(Error("onboarding-cancelled")),
        result => Ok(result?),
    }
}

const STEPS: [&str; 3] = ["메일함 선택", "가져올 범위", "시작 확인"];
const RANGES: [&str; 5] = [
    "새 메일부터",
    "현재 안 읽은 메일 전부",
    "최근 N통",
    "최근 N일",
    "지정 날짜부터",
];
const ACTIONS: [&str; 3] = ["취소", "이 설정으로 시작", "이전 단계"];
const LABEL_OPTIONS: [&str; 4] = ["기본값 사용", "이름 변경", "라벨 끄기", "돌아가기"];
pub(crate) const PREVIEW_REFRESH: Duration = Duration::from_millis(250);

type Counts<'a> = &'a [(&'a str, usize)];

fn folder_totals(counts: Counts<'_>, checks: &[bool]) -> [String; 2] {
    let all: usize = counts.iter().map(|(_, unread)| unread).sum();
    let selected: usize = counts
        .iter()
        .zip(checks)
        .filter(|(_, checked)| **checked)
        .map(|((_, unread), _)| unread)
        .sum();
    [
        format!("전체 안 읽음 {all}통"),
        format!("선택 안 읽음 {selected}통"),
    ]
}

pub(crate) struct ReviewRow<'a> {
    pub name: &'a str,
    pub in_range: usize,
    pub planned: usize,
    pub retries: usize,
    pub completed: usize,
    pub held: usize,
    pub discarded: usize,
    pub linking: usize,
    pub continuing_outside: usize,
}

pub(crate) fn invalid_label_hint(transport: GmailTransport, name: &str) -> &'static str {
    match transport {
        GmailTransport::Imap if name.eq_ignore_ascii_case("INBOX") => "INBOX는 예약된 이름입니다.",
        GmailTransport::Imap => "영문·숫자·-·_ 1~100자를 쓰세요.",
        GmailTransport::Api => "제어 문자 없이 100바이트 이내로 입력하세요.",
    }
}

struct LabelField {
    text: String,
    // A newly focused name is selected in full. Once editing, this is a UTF-8 boundary.
    cursor: Option<usize>,
    error: Option<&'static str>,
}

enum ReviewField {
    Buttons,
    Label(LabelField),
    ExistingRead,
    Trash,
}

impl LabelField {
    fn new(name: &str) -> Self {
        Self {
            text: name.to_owned(),
            cursor: None,
            error: None,
        }
    }

    fn edit(&mut self, key: Key) {
        let start = self.cursor.unwrap_or(0);
        let end = self.cursor.unwrap_or(self.text.len());
        let before = self.text[..start]
            .char_indices()
            .next_back()
            .map_or(0, |(i, _)| i);
        let after = end + self.text[end..].chars().next().map_or(0, char::len_utf8);
        self.cursor = Some(match key {
            Key::ArrowLeft => before,
            Key::ArrowRight => after,
            Key::Home => 0,
            Key::End => self.text.len(),
            Key::Backspace => {
                self.text.replace_range(before..end, "");
                before
            }
            Key::Del => {
                self.text.replace_range(start..after, "");
                start
            }
            Key::Char(c) if !c.is_control() => {
                self.text.replace_range(start..end, &c.to_string());
                start + c.len_utf8()
            }
            _ => return,
        });
        self.error = None;
    }

    fn display(&self, width: usize) -> String {
        let Some(cursor) = self.cursor else {
            let value = if self.text.is_empty() {
                "끄기"
            } else {
                &self.text
            };
            return style(truncate_str(value, width, ""))
                .reverse()
                .bold()
                .to_string();
        };
        let (left, right) = self.text.split_at(cursor);
        // Scroll long names horizontally so the caret stays inside the field.
        let start = left
            .char_indices()
            .rev()
            .take_while(|(i, _)| measure_text_width(&left[*i..]) < width)
            .last()
            .map_or(left.len(), |(i, _)| i);
        let visible = &left[start..];
        let room = width.saturating_sub(measure_text_width(visible) + 1);
        format!(
            "{visible}{}{}",
            style("│").cyan().bold(),
            truncate_str(right, room, "")
        )
    }
}

pub(crate) struct ResumeOverview {
    pub settings: Vec<(&'static str, String)>,
    pub counts: QueueProgress,
    pub reasons: BTreeMap<String, usize>,
}

pub(crate) enum Page<'a> {
    Resume(&'a ResumeOverview),
    Folders {
        counts: Counts<'a>,
        checks: &'a mut [bool],
    },
    Range {
        initial: usize,
        preset: &'a str,
    },
    Review {
        counts: &'a [ReviewRow<'a>],
        config: &'a mut Config,
    },
    Label {
        planned: usize,
    },
    TrashOptions {
        title: &'a str,
        description: &'a str,
        options: &'a [&'a str],
    },
}

pub(crate) struct Layout {
    pub(crate) width: usize,
    pub(crate) height: usize,
}

pub(crate) fn segment(index: usize, width: usize) -> String {
    let mark = ["█", "▓", "▒", "░"][index].repeat(width);
    match index {
        0 => style(mark).cyan(),
        1 => style(mark).blue(),
        2 => style(mark).yellow(),
        _ => style(mark).dim(),
    }
    .to_string()
}

pub(crate) fn bar(values: &[usize; 4], width: usize) -> String {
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

impl Layout {
    pub(crate) fn terminal() -> Self {
        let (rows, cols) = Term::stdout()
            .size_checked()
            .or_else(|| {
                let size = std::env::var("POSTNARU_TERM_SIZE").ok()?;
                let mut dims = size.split_whitespace();
                Some((dims.next()?.parse().ok()?, dims.next()?.parse().ok()?))
                    .filter(|&(rows, cols)| rows > 0 && cols > 0)
            })
            .unwrap_or((24, 80));
        Self {
            width: usize::from(cols).saturating_sub(3).min(76),
            height: usize::from(rows),
        }
    }

    pub(crate) fn clip(&self, text: &str) -> String {
        truncate_str(text, self.width, "…").into_owned()
    }

    pub(crate) fn columns(&self, label: &str, value: &str) -> String {
        let value = truncate_str(value, self.width, "");
        let remaining = self.width.saturating_sub(measure_text_width(&value));
        if remaining < 3 {
            return format!("{}{value}", " ".repeat(remaining));
        }
        let label = truncate_str(label, remaining.saturating_sub(2), "…");
        let gap = remaining.saturating_sub(measure_text_width(&label));
        format!("{label}{}{value}", " ".repeat(gap))
    }

    pub(crate) fn rule(&self, active: bool) -> String {
        if active {
            style("━".repeat(self.width)).cyan().to_string()
        } else {
            style("─".repeat(self.width)).dim().to_string()
        }
    }

    pub(crate) fn brand(&self) -> Vec<String> {
        let mut lines = Vec::new();
        if self.height >= 16 {
            let brand = " PostNaru ";
            let route = "네이버 → Gmail";
            let gap = self
                .width
                .saturating_sub(measure_text_width(brand) + measure_text_width(route));
            if gap > 0 {
                lines.push(format!(
                    "{}{}{}",
                    style(brand).black().on_cyan(),
                    " ".repeat(gap),
                    style(route).bold()
                ));
            } else {
                lines.push(style(self.clip("PostNaru")).bold().to_string());
            }
            if self.height >= 22 {
                lines.push(String::new());
            }
        }
        lines
    }

    fn header(&self, completed: &[&str]) -> Vec<String> {
        let mut lines = self.brand();
        for (i, result) in completed.iter().enumerate() {
            let mark = if self.height >= 18 {
                lines.push(self.rule(false));
                "✓"
            } else {
                "─ ✓"
            };
            let (title, value) = if self.width < 44 {
                let step = ["메일함", "범위"][i];
                (
                    format!("{mark} {}/3 {step}", i + 1),
                    result.trim_end_matches(" (한국 시간)"),
                )
            } else {
                (format!("{mark} {}/3  {}", i + 1, STEPS[i]), *result)
            };
            lines.push(self.columns(&title, value));
        }
        let stage = completed.len();
        let compact_review = stage == 2 && self.height < 16;
        if !compact_review {
            lines.push(self.rule(true));
        }
        lines.push(self.clip(&format!(
            "{}{}  {}",
            if compact_review { "━ " } else { "" },
            style(format!("{}/3", stage + 1)).cyan().bold(),
            style(STEPS[stage]).bold()
        )));
        if self.height >= 22 {
            lines.push(String::new());
        }
        lines
    }

    pub(crate) fn wrap(
        &self,
        groups: impl IntoIterator<Item = impl AsRef<str>>,
        gap: &str,
    ) -> Vec<String> {
        let mut lines = Vec::new();
        let mut line = String::new();
        for group in groups {
            let group = group.as_ref();
            if !line.is_empty()
                && measure_text_width(&line) + measure_text_width(gap) + measure_text_width(group)
                    > self.width
            {
                lines.push(std::mem::take(&mut line));
            }
            if !line.is_empty() {
                line.push_str(gap);
            }
            line.push_str(&self.clip(group));
        }
        lines.push(line);
        lines
    }

    pub(crate) fn hints(&self, groups: &[&str]) -> Vec<String> {
        self.wrap(
            groups.iter().map(|group| {
                let (key, action) = group.split_once(' ').unwrap_or((group, ""));
                format!("{} {}", style(key).bold(), style(action).dim())
            }),
            "   ",
        )
    }

    fn focus(&self, row: String, focused: bool) -> String {
        if focused {
            style(row).reverse().bold().to_string()
        } else {
            row
        }
    }

    fn actions(&self, focus: Option<usize>) -> Vec<String> {
        let mut labels: Vec<_> = ACTIONS
            .iter()
            .enumerate()
            .map(|(i, label)| {
                let cursor = if Some(i) == focus { "›" } else { " " };
                format!("[ {cursor} {label} ]")
            })
            .collect();
        if measure_text_width(&labels.join("  ")) > self.width {
            let compact: Vec<_> = ["취소", "시작", "이전 단계"]
                .iter()
                .enumerate()
                .map(|(i, label)| {
                    format!("[{}{}]", if Some(i) == focus { "› " } else { "" }, label)
                })
                .collect();
            if measure_text_width(&compact.join("  ")) <= self.width {
                labels = compact;
            }
        }
        let horizontal = measure_text_width(&labels.join("  ")) <= self.width;
        let buttons: Vec<_> = labels
            .iter()
            .enumerate()
            .map(|(i, label)| {
                let label = self.clip(label);
                if i == 1 && Some(i) != focus {
                    style(label).cyan().to_string()
                } else {
                    self.focus(label, Some(i) == focus)
                }
            })
            .collect();
        if horizontal {
            vec![buttons.join("  ")]
        } else {
            buttons
        }
    }

    fn options(
        &self,
        lines: &mut Vec<String>,
        count: usize,
        focus: usize,
        hints: &[&str],
        row: impl Fn(usize) -> (String, String),
    ) {
        let keys = self.hints(hints);
        // Leave space for the rule, controls, and the terminal cursor below the frame.
        let visible = self
            .height
            .saturating_sub(lines.len() + keys.len() + 2)
            .max(1);
        let first = (focus + 1).saturating_sub(visible);
        for i in first..(first + visible).min(count) {
            let cursor = if i == focus { "›" } else { " " };
            let (label, value) = row(i);
            let row = self.columns(&format!("{cursor} {label}"), &value);
            lines.push(self.focus(row, i == focus));
        }
        lines.push(self.rule(false));
        lines.extend(keys);
    }

    fn saved_field(&self, lines: &mut Vec<String>, name: &str, mut value: &str) {
        let indent = if self.width >= 48 { 24 } else { 2 };
        let mut prefix = if self.width >= 48 {
            style(pad_str(name, indent, Alignment::Left, None))
                .dim()
                .to_string()
        } else {
            lines.push(style(self.clip(name)).dim().to_string());
            "  ".into()
        };
        let continuation = " ".repeat(indent);
        let width = self.width.saturating_sub(indent).max(2);
        loop {
            let fit = truncate_str(value, width, "");
            if fit.len() == value.len() {
                lines.push(self.clip(&format!("{prefix}{value}")));
                break;
            }
            let end = fit.rfind(' ').filter(|&i| i > 0).unwrap_or(fit.len());
            lines.push(self.clip(&format!("{prefix}{}", &value[..end])));
            value = value[end..].trim_start();
            prefix.clone_from(&continuation);
        }
    }

    fn resume(
        &self,
        lines: &mut Vec<String>,
        saved: &ResumeOverview,
        focus: usize,
        offset: &mut usize,
    ) -> usize {
        if self.height >= 16 {
            lines.push(self.rule(true));
        }
        lines.push(style(self.clip("저장된 연동 설정")).bold().to_string());
        let mut details = Vec::new();
        for (name, value) in &saved.settings {
            self.saved_field(&mut details, name, value);
        }
        let counts = saved.counts;
        let total = counts.completed + counts.retrying + counts.held + counts.waiting;
        details.push(self.rule(false));
        details.push(self.columns(
            &style("지난 처리 결과").bold().to_string(),
            &format!("전체 {total}통"),
        ));
        details.extend(self.wrap(counts.to_string().split(" · "), " · "));
        if counts.held > 0 {
            details.extend(
                self.wrap(
                    "자동 제외 사유 · 이어서 시작해도 다시 가져오지 않습니다.".split_whitespace(),
                    " ",
                )
                .into_iter()
                .map(|s| style(s).yellow().to_string()),
            );
            for (reason, n) in &saved.reasons {
                details.extend(self.wrap(format!("{n}통 · {reason}").split_whitespace(), " "));
            }
        }

        let mut footer = Vec::new();
        if self.height >= 16 {
            footer.push(self.rule(false));
        }
        let actions = [
            ("이어서 시작", "지금 설정으로 바로 연동", "바로 연동"),
            ("설정 다시 선택", "예상 통수 확인 후 시작 결정", "미리보기"),
            ("취소", "연동 없이 닫기", "닫기"),
        ];
        self.options(
            &mut footer,
            actions.len(),
            focus,
            &["↑↓ 이동", "Enter 선택", "Esc/Q 취소"],
            |i| {
                let (action, effect, short) = actions[i];
                (
                    action.into(),
                    if self.width >= 48 { effect } else { short }.into(),
                )
            },
        );
        let room = self.height.saturating_sub(lines.len() + footer.len() + 1);
        let pages = details.len() > room;
        let size = room.saturating_sub(usize::from(pages)).max(1);
        // Keep the actions visible while long folder lists and small terminals page the details.
        let last_page = (details.len() - 1) / size;
        let page = (*offset / size).min(last_page);
        *offset = page * size;
        lines.extend(details.into_iter().skip(*offset).take(size));
        if pages {
            lines.push(
                style(self.clip(&format!(
                    "정보 {}/{}   [ 이전   ] 다음",
                    page + 1,
                    last_page + 1
                )))
                .cyan()
                .to_string(),
            );
        }
        lines.extend(footer);
        size
    }

    fn preview_lines(
        &self,
        completed: &[&str],
        progress: PreviewProgress,
        elapsed: Duration,
        waiting: Duration,
    ) -> Vec<String> {
        let seconds = elapsed.as_secs();
        let clock = format!("경과 {:02}:{:02}", seconds / 60, seconds % 60);
        let mut panel =
            vec![self.columns(&style("기존 휴지통 미리보기").bold().to_string(), &clock)];
        let mut task = progress.task.to_owned();
        if let Some((done, total)) = progress.counts.filter(|(_, all)| *all > 0) {
            let percent = (done as u128 * 100) / total as u128;
            panel.push(self.columns(
                &format!("대조 완료 {done}/{total}통"),
                &format!("{percent}%"),
            ));
            panel.push(bar(&[done, 0, 0, total - done], self.width));
            if self.width >= 48 && done < total {
                task = format!("{}번째 메일 · {task}", done + 1);
            }
        } else {
            panel.push(self.clip("대조할 메일 수 확인 중"));
        }
        if self.height >= 18 {
            panel.push(String::new());
        }
        let frames = ["●··", "·●·", "··●", "·●·"];
        let frame = frames
            [(elapsed.as_millis() / PREVIEW_REFRESH.as_millis() % frames.len() as u128) as usize];
        let task = format!("{} {task}", style(frame).cyan().bold());
        let wait = match waiting.as_secs() {
            0 => String::new(),
            secs @ 1..=9 => style(format!("응답 대기 {secs}초")).dim().to_string(),
            secs => style(format!("응답 대기 {secs}초")).yellow().to_string(),
        };
        if measure_text_width(&task) + measure_text_width(&wait) + 2 <= self.width {
            panel.push(self.columns(&task, &wait));
        } else {
            panel.push(self.clip(&task));
            if !wait.is_empty() {
                panel.push(self.clip(&wait));
            }
        }
        if self.height >= 14 {
            panel.push(self.rule(false));
        }
        let footer = self.columns(
            "메일 변경 없음",
            &format!("{} 설정 종료", style("Ctrl+C").bold()),
        );
        let room = self.height.saturating_sub(1);
        panel.truncate(room.saturating_sub(1));
        panel.push(footer);
        let mut lines = self.header(completed);
        if lines.len() + panel.len() > room {
            lines.clear();
        }
        lines.extend(panel);
        lines
    }

    fn review_columns(
        &self,
        name: &str,
        in_range: &str,
        excluded: &str,
        planned: &str,
        breakdown: bool,
    ) -> String {
        if breakdown && self.width >= 52 {
            let values =
                [in_range, excluded, planned].map(|s| pad_str(s, 11, Alignment::Right, None));
            self.columns(name, &values.join("  "))
        } else {
            self.columns(name, planned)
        }
    }

    fn review(
        &self,
        lines: &mut Vec<String>,
        counts: &[ReviewRow<'_>],
        config: &Config,
        focus: usize,
        field: &ReviewField,
        offset: &mut usize,
    ) -> usize {
        let total: usize = counts.iter().map(|r| r.planned).sum();
        let in_range: usize = counts.iter().map(|r| r.in_range).sum();
        let retries: usize = counts.iter().map(|r| r.retries).sum();
        let outside: usize = counts.iter().map(|r| r.continuing_outside).sum();
        let completed: usize = counts.iter().map(|r| r.completed).sum();
        let held: usize = counts.iter().map(|r| r.held).sum();
        let discarded: usize = counts.iter().map(|r| r.discarded).sum();
        let linking: usize = counts.iter().map(|r| r.linking).sum();
        let excluded = in_range + outside - total;
        let trash_count = config.trash.approved_count();
        let sum = self.columns(
            " 이번에 처리할 메일 합계",
            &format!("{}통 ", total + trash_count),
        );
        lines.push(style(sum).black().on_cyan().bold().to_string());
        let compact = self.height < 18 && completed + held > 0;
        let mut breakdown = Vec::new();
        if compact {
            breakdown.extend([
                format!("대상 {in_range}통"),
                format!("완료 {completed}통"),
                format!("제외 {held}통"),
            ]);
        } else {
            breakdown.push(format!("범위 대상 {in_range}통"));
        }
        if completed + held == 0 {
            breakdown.push(format!("이력 제외 {excluded}통"));
        } else if !compact {
            breakdown.push(format!("이미 완료 {completed}통"));
            if discarded > 0 {
                breakdown.push(format!("스팸·휴지통 자동 제외 {discarded}통"));
            }
            if held > discarded || discarded == 0 {
                breakdown.push(format!("자동 제외 {}통", held - discarded));
            }
        }
        if completed + held > 0 && excluded > completed + held {
            breakdown.push(format!("기타 이력 {}통", excluded - completed - held));
        }
        if outside > 0 {
            breakdown.push(format!("범위 밖 연결 마무리 {outside}통 포함"));
        }
        if trash_count > 0 {
            breakdown = vec![
                format!("Gmail 가져오기·연결 {total}통"),
                format!("기존 휴지통 처리 {trash_count}통"),
            ];
        }
        lines.extend(self.wrap(breakdown, if compact { " · " } else { "  ·  " }));
        if linking > 0 && self.height >= 18 {
            lines.push(self.clip(&format!("기존 Gmail 메일과 연결 마무리 {linking}통 포함")));
        }
        if retries > 0 {
            let retry_summary = if self.width < 48 {
                format!("미확정 {retries}통 · 없으면 1회 재전송")
            } else {
                format!("미확정 {retries}통 포함 · Gmail에서 찾지 못하면 1회 재전송")
            };
            lines.extend(
                self.wrap(retry_summary.split_whitespace(), " ")
                    .into_iter()
                    .map(|line| style(line).yellow().to_string()),
            );
        }
        if self.height >= 22 {
            lines.push(String::new());
        }
        if self.height >= 18 {
            lines.push(
                style(self.review_columns(
                    "메일함",
                    "범위 대상",
                    "이력 제외",
                    if trash_count > 0 {
                        "Gmail 연동"
                    } else {
                        "처리 예정"
                    },
                    excluded > 0,
                ))
                .dim()
                .to_string(),
            );
        }
        let buttons = self.actions(
            focus
                .checked_sub(1)
                .filter(|_| matches!(field, ReviewField::Buttons)),
        );
        let read_option = config.can_sync_existing_read();
        let keys = match field {
            ReviewField::Label(LabelField {
                error: Some(error), ..
            }) => {
                let mut keys = vec![style(self.clip(error)).yellow().bold().to_string()];
                keys.extend(self.hints(&["Enter 다시 적용", "Esc 되돌리기"]));
                keys
            }
            ReviewField::Label(field) if field.cursor.is_none() => self.hints(&[
                "입력 새 이름",
                "←→ 커서",
                "Enter 옵션",
                "↓ 버튼",
                "Esc 복귀",
            ]),
            ReviewField::Label(_) => {
                self.hints(&["←→ 커서", "Enter/↓ 적용", "Esc 되돌리기", "빈칸 끄기"])
            }
            ReviewField::ExistingRead => {
                self.hints(&["← 끄기", "→ 켜기", "↓ 라벨", "Esc 버튼", "Q 취소"])
            }
            ReviewField::Trash => self.hints(&["Enter 휴지통 설정", "↓ 다음 항목", "Esc 버튼"]),
            ReviewField::Buttons => self.hints(&["←→ 버튼", "Enter 결정", "Esc 뒤로", "Q 취소"]),
        };
        let note = if retries > 0 {
            "Gmail 검색에 누락된 메일은 중복될 수 있습니다."
        } else if trash_count > 0 {
            "시작하면 미리보기에서 선택한 네이버 원본에도 적용합니다."
        } else if held > 0 {
            "기존 휴지통 메일을 처리하려면 Gmail 휴지통에서 미리보기를 선택하세요."
        } else if excluded > 0 {
            "이미 처리한 메일은 다시 가져오지 않습니다."
        } else {
            "시작 후에는 새 메일도 계속 받습니다."
        };
        let show_note = self.height >= 18;
        let show_rule = self.height >= 18 || !read_option;
        // Leave room below the table for the settings, buttons, hints and cursor.
        let space = self
            .height
            .saturating_sub(
                lines.len()
                    + buttons.len()
                    + keys.len()
                    + 3
                    + usize::from(show_rule)
                    + usize::from(show_note)
                    + usize::from(read_option),
            )
            .max(1);
        let page_size = if counts.len() > space {
            space.saturating_sub(1).max(1)
        } else {
            space
        };
        *offset = (*offset).min(counts.len().saturating_sub(page_size));
        for row in counts.iter().skip(*offset).take(page_size) {
            lines.push(self.review_columns(
                row.name,
                &format!("{}통", row.in_range),
                &format!("{}통", row.in_range + row.continuing_outside - row.planned),
                &format!("{}통", row.planned),
                excluded > 0,
            ));
        }
        if page_size < counts.len() {
            lines.push(
                style(self.clip(&format!(
                    "{}–{} / {}개   [ 이전   ] 다음",
                    *offset + 1,
                    *offset + page_size,
                    counts.len()
                )))
                .dim()
                .to_string(),
            );
        } else if self.height >= 22 && counts.len() < space {
            lines.push(String::new());
        }
        if show_note {
            lines.push(style(self.clip(note)).dim().to_string());
        }
        if show_rule {
            lines.push(self.rule(false));
        }
        let trash_focus = matches!(field, ReviewField::Trash);
        let cursor = if trash_focus { "›" } else { " " };
        let value = config.trash.policy.short_label();
        let key = if trash_focus { "[Enter]" } else { "[T 설정]" };
        let scope = config.trash.approved.as_ref().map_or_else(
            || key.to_string(),
            |targets| {
                if self.width >= 48 {
                    format!("기존 {}통 적용  {key}", targets.len())
                } else {
                    format!("기존 {}통 적용", targets.len())
                }
            },
        );
        let trash_line = self.columns(&format!("{cursor} Gmail 휴지통   {value}"), &scope);
        lines.push(self.focus(trash_line, trash_focus));
        if read_option {
            let focused = matches!(field, ReviewField::ExistingRead);
            let cursor = if focused { "›" } else { " " };
            let name = if self.width >= 62 {
                "Gmail에서 이미 읽은 메일도 네이버에서 읽음으로 표시"
            } else {
                "Gmail 읽음 → 네이버"
            };
            let value = if config.sync_existing_read {
                "켜짐"
            } else {
                "꺼짐"
            };
            let row = self.columns(&format!("{cursor} {name}"), &format!("{value} [Space]"));
            lines.push(self.focus(row, focused));
        }
        if let ReviewField::Label(field) = field {
            let prefix = "› Gmail 라벨   ";
            let room = self.width.saturating_sub(measure_text_width(prefix));
            lines.push(self.clip(&format!("{prefix}{}", field.display(room))));
        } else {
            let value = config.copy_label().unwrap_or("끄기");
            lines.push(self.columns(&format!("  Gmail 라벨   {value}"), "[↑ 편집]"));
        }
        lines.extend(buttons);
        lines.extend(keys);
        page_size
    }
}

/// Replace only the lines drawn by this wizard. The shell and its scrollback stay available.
pub(crate) struct Screen<'a, W: Write> {
    out: &'a mut W,
    drawn: usize,
    cursor_visible: bool,
    preview: Option<((usize, usize), Vec<String>)>,
}

impl<'a, W: Write> Screen<'a, W> {
    pub(crate) fn new(out: &'a mut W) -> Self {
        Self {
            out,
            drawn: 0,
            cursor_visible: true,
            preview: None,
        }
    }

    fn show(&mut self, layout: &Layout, lines: &[String], cursor_visible: bool) -> Result<()> {
        self.preview = None;
        let up = self.drawn.min(layout.height.saturating_sub(1));
        let mut frame = if up > 0 {
            format!("\r\x1b[{up}A\x1b[J")
        } else {
            String::new()
        };
        if self.cursor_visible != cursor_visible {
            frame.push_str(if cursor_visible {
                "\x1b[?25h"
            } else {
                "\x1b[?25l"
            });
            self.cursor_visible = cursor_visible;
        }
        for line in lines {
            frame.push_str("  ");
            frame.push_str(line);
            frame.push('\n');
        }
        self.out.write_all(frame.as_bytes())?;
        self.out.flush()?;
        self.drawn = lines.len();
        Ok(())
    }

    pub(crate) fn status(&mut self, completed: &[&str], message: &str) -> Result<()> {
        let layout = Layout::terminal();
        let mut lines = layout.header(completed);
        lines.push(layout.clip(message));
        self.show(&layout, &lines, true)
    }

    pub(crate) fn preview_progress(
        &mut self,
        completed: &[&str],
        progress: PreviewProgress,
        elapsed: Duration,
        waiting: Duration,
    ) -> Result<()> {
        let layout = Layout::terminal();
        let lines = layout.preview_lines(completed, progress, elapsed, waiting);
        let size = (layout.width, layout.height);
        if let Some((previous_size, previous)) = &self.preview
            && *previous_size == size
            && previous.len() == lines.len()
            && lines.len() < layout.height
        {
            // Keep the count and bar on screen while only the clock and activity change.
            let mut edits = String::new();
            for (index, (old, line)) in previous.iter().zip(&lines).enumerate() {
                if old != line {
                    let up = lines.len() - index;
                    edits.push_str(&format!("\x1b[{up}A\r  {line}\x1b[K\r\x1b[{up}B"));
                }
            }
            if !edits.is_empty() {
                self.out.write_all(edits.as_bytes())?;
                self.out.flush()?;
            }
        } else {
            self.show(&layout, &lines, false)?;
        }
        self.preview = Some((size, lines));
        Ok(())
    }

    pub(crate) fn clear(&mut self) -> Result<()> {
        self.show(&Layout::terminal(), &[], true)
    }

    pub(crate) fn line(
        &mut self,
        read: &mut impl FnMut() -> io::Result<Key>,
        completed: &[&str],
        prompt: &str,
        hint: &str,
        initial: &str,
        cancel_word: bool,
    ) -> Result<Option<String>> {
        let layout = Layout::terminal();
        let mut lines = layout.header(completed);
        lines.extend(
            layout
                .wrap(prompt.split_whitespace(), " ")
                .into_iter()
                .map(|line| style(line).bold().to_string()),
        );
        lines.extend(layout.wrap(hint.split_whitespace(), " "));
        lines.extend(layout.hints(&["Esc 뒤로", "Ctrl+C 취소"]));
        lines.push(layout.rule(false));
        self.show(&layout, &lines, true)?;
        let mut text = initial.to_owned();
        loop {
            write!(
                self.out,
                "\r\x1b[K  › {}",
                truncate_str(&text, layout.width.saturating_sub(2), "…")
            )?;
            self.out.flush()?;
            let key = next_key(read);
            if key.is_err() || matches!(key, Ok(Key::Enter | Key::Escape)) {
                self.out.write_all(b"\r\x1b[K")?;
                self.out.flush()?;
            }
            match key? {
                Key::Escape => return Ok(None),
                Key::Enter => {
                    let value = text.trim();
                    if cancel_word && (value.eq_ignore_ascii_case("q") || value == "취소") {
                        return Err(Error("onboarding-cancelled"));
                    }
                    return Ok(Some(value.to_owned()));
                }
                Key::Backspace => {
                    text.pop();
                }
                Key::Char(c) if !c.is_control() => text.push(c),
                _ => (),
            }
        }
    }

    pub(crate) fn pick(
        &mut self,
        read: &mut impl FnMut() -> io::Result<Key>,
        completed: &[&str],
        page: &mut Page<'_>,
        mut focus: usize,
        mut notice: &str,
    ) -> Result<Choice> {
        let count = match page {
            Page::Resume(_) => 3,
            Page::Folders { counts, .. } => counts.len(),
            Page::Range { .. } => RANGES.len() + 1,
            Page::Review { .. } => ACTIONS.len() + 1,
            Page::Label { .. } => LABEL_OPTIONS.len(),
            Page::TrashOptions { options, .. } => options.len(),
        };
        if focus >= count {
            return Err(Error("onboarding-no-options"));
        }
        let last = count - 1;
        let mut offset: usize = 0;
        let mut review_field = ReviewField::Buttons;
        let initial_notice = notice;
        loop {
            let layout = Layout::terminal();
            let mut lines = if matches!(page, Page::Resume(_)) {
                layout.brand()
            } else {
                layout.header(completed)
            };
            if !notice.is_empty() {
                lines.push(style(layout.clip(notice)).yellow().bold().to_string());
            }
            let mut page_size = 1;
            match page {
                Page::Resume(saved) => {
                    page_size = layout.resume(&mut lines, saved, focus, &mut offset)
                }
                Page::Folders { counts, checks } => {
                    let selected = checks.iter().filter(|v| **v).count();
                    lines.extend(layout.wrap(folder_totals(counts, checks), "  ·  "));
                    lines.push(layout.columns(&format!("선택 {selected}/{count}개"), "안 읽음"));
                    layout.options(
                        &mut lines,
                        count,
                        focus,
                        &[
                            "↑↓ 이동",
                            "← 해제",
                            "→ 선택",
                            "Space 전환",
                            "Enter 다음",
                            "Esc/Q 취소",
                        ],
                        |i| {
                            let (name, unread) = counts[i];
                            let mark = if checks[i] { "✓ 선택" } else { "· 해제" };
                            (format!("{mark}   {}. {name}", i + 1), format!("{unread}통"))
                        },
                    );
                }
                Page::Range { initial, preset } => {
                    if layout.height >= 18 {
                        lines.extend(
                            layout
                                .wrap(
                                    "처음 한 번 적용합니다. 재시작하면 저장한 이력에서 이어갑니다."
                                        .split_whitespace(),
                                    " ",
                                )
                                .into_iter()
                                .map(|line| style(line).dim().to_string()),
                        );
                        lines.push(String::new());
                    }
                    layout.options(
                        &mut lines,
                        count,
                        focus,
                        &["↑↓ 이동", "Enter 선택", "Esc 뒤로", "Q 취소"],
                        |i| {
                            if i == RANGES.len() {
                                return ("‹ 이전 단계".into(), "메일함 선택".into());
                            }
                            let default = if i == *initial {
                                if i < 2 || layout.width < 48 {
                                    "기본값".to_owned()
                                } else {
                                    format!("기본 {preset}")
                                }
                            } else {
                                String::new()
                            };
                            (format!("{}. {}", i + 1, RANGES[i]), default)
                        },
                    );
                }
                Page::Review { counts, config } => {
                    page_size = layout.review(
                        &mut lines,
                        counts,
                        config,
                        focus,
                        &review_field,
                        &mut offset,
                    );
                }
                Page::Label { planned } => {
                    lines.push(
                        style(layout.columns("Gmail 라벨", &format!("가져올 메일 {planned}통")))
                            .bold()
                            .to_string(),
                    );
                    layout.options(
                        &mut lines,
                        count,
                        focus,
                        &["↑↓ 이동", "Enter 선택", "Esc 뒤로", "Q 취소"],
                        |i| {
                            let value = if i == 0 {
                                crate::config::DEFAULT_GMAIL_LABEL
                            } else {
                                ""
                            };
                            (format!("{}. {}", i + 1, LABEL_OPTIONS[i]), value.to_owned())
                        },
                    );
                }
                Page::TrashOptions {
                    title,
                    description,
                    options,
                } => {
                    lines.push(style(layout.clip(title)).bold().to_string());
                    lines.extend(layout.wrap(description.split_whitespace(), " "));
                    layout.options(
                        &mut lines,
                        count,
                        focus,
                        &["↑↓ 이동", "Enter 선택", "Esc 뒤로", "Q 취소"],
                        |i| (options[i].to_string(), String::new()),
                    );
                }
            }
            self.show(&layout, &lines, false)?;
            notice = initial_notice;
            let key = next_key(read)?;
            if let (Page::Review { config, .. }, ReviewField::Label(field)) =
                (&mut *page, &mut review_field)
            {
                match key {
                    Key::Escape => review_field = ReviewField::Buttons,
                    Key::Enter if field.cursor.is_none() => return Ok(Choice::Focused(0)),
                    Key::Enter | Key::ArrowDown | Key::ArrowUp => {
                        if field.cursor.is_some() {
                            let name = field.text.trim();
                            if config.validate_label(name).is_err() {
                                field.error =
                                    Some(invalid_label_hint(config.gmail_transport, name));
                                continue;
                            }
                            config.gmail_label_override = Some(name.to_owned());
                        }
                        if key == Key::Enter {
                            focus = 1; // Applying a name returns to Cancel.
                        }
                        review_field = if key == Key::ArrowUp {
                            if config.can_sync_existing_read() {
                                ReviewField::ExistingRead
                            } else {
                                ReviewField::Trash
                            }
                        } else {
                            ReviewField::Buttons
                        };
                    }
                    other => field.edit(other),
                }
                continue;
            }
            if let Page::Review { config, .. } = &mut *page
                && matches!(review_field, ReviewField::ExistingRead)
            {
                match key {
                    Key::ArrowLeft => config.sync_existing_read = false,
                    Key::ArrowUp => review_field = ReviewField::Trash,
                    Key::ArrowRight => config.sync_existing_read = true,
                    Key::Enter | Key::Char(' ') => {
                        config.sync_existing_read = !config.sync_existing_read
                    }
                    Key::ArrowDown => {
                        review_field =
                            ReviewField::Label(LabelField::new(config.copy_label().unwrap_or("")))
                    }
                    Key::Escape => review_field = ReviewField::Buttons,
                    Key::Char('q' | 'Q') => return Err(Error("onboarding-cancelled")),
                    _ => (),
                }
                continue;
            }
            if let Page::Review { config, .. } = &*page
                && matches!(review_field, ReviewField::Trash)
            {
                match key {
                    Key::Enter | Key::Char(' ' | 't' | 'T') => return Ok(Choice::Focused(4)),
                    Key::ArrowDown if config.can_sync_existing_read() => {
                        review_field = ReviewField::ExistingRead
                    }
                    Key::ArrowDown => {
                        review_field =
                            ReviewField::Label(LabelField::new(config.copy_label().unwrap_or("")))
                    }
                    Key::Escape => review_field = ReviewField::Buttons,
                    Key::Char('q' | 'Q') => return Err(Error("onboarding-cancelled")),
                    _ => (),
                }
                continue;
            }
            match key {
                Key::Escape => return Ok(Choice::Back),
                Key::Char('q' | 'Q') => return Err(Error("onboarding-cancelled")),
                Key::ArrowUp => match page {
                    Page::Review { config, .. } => {
                        review_field =
                            ReviewField::Label(LabelField::new(config.copy_label().unwrap_or("")));
                    }
                    _ => focus = focus.saturating_sub(1),
                },
                Key::ArrowDown => focus = (focus + 1).min(last),
                Key::ArrowLeft => match page {
                    Page::Folders { checks, .. } => checks[focus] = false,
                    Page::Review { .. } => focus = focus.saturating_sub(1).max(1),
                    _ => focus = focus.saturating_sub(1),
                },
                Key::ArrowRight => match page {
                    Page::Folders { checks, .. } => checks[focus] = true,
                    _ => focus = (focus + 1).min(last),
                },
                Key::Char(' ') => match page {
                    Page::Folders { checks, .. } => checks[focus] = !checks[focus],
                    Page::Review { config, .. } if config.can_sync_existing_read() => {
                        config.sync_existing_read = !config.sync_existing_read;
                    }
                    _ => (),
                },
                Key::Char('l' | 'L') if matches!(page, Page::Review { .. }) => {
                    return Ok(Choice::Focused(0));
                }
                Key::Char('t' | 'T') if matches!(page, Page::Review { .. }) => {
                    return Ok(Choice::Focused(4));
                }
                Key::PageDown | Key::Char(']')
                    if matches!(page, Page::Review { .. } | Page::Resume(_)) =>
                {
                    offset = offset.saturating_add(page_size)
                }
                Key::PageUp | Key::Char('[')
                    if matches!(page, Page::Review { .. } | Page::Resume(_)) =>
                {
                    offset = offset.saturating_sub(page_size)
                }
                Key::Enter => {
                    if matches!(page, Page::Folders { checks, .. } if !checks.contains(&true)) {
                        notice = "메일함을 한 곳 이상 선택하세요.";
                    } else {
                        return Ok(Choice::Focused(focus));
                    }
                }
                Key::Char(c) if !c.is_control() && !c.is_whitespace() => {
                    let prompt = match page {
                        Page::Resume(_) => continue,
                        Page::Folders { counts, checks } => {
                            format!("직접 입력 · {}", folder_totals(counts, checks).join(" · "))
                        }
                        Page::Review { counts, .. } => format!(
                            "직접 입력 · 가져올 메일 {}통",
                            counts.iter().map(|r| r.planned).sum::<usize>()
                        ),
                        Page::Label { planned } => format!("직접 입력 · 가져올 메일 {planned}통"),
                        Page::Range { .. } => "직접 입력".to_owned(),
                        Page::TrashOptions { .. } => "휴지통 설정 번호".to_owned(),
                    };
                    if let Some(text) = self.line(
                        read,
                        completed,
                        &prompt,
                        "Enter 확인   Q 취소",
                        &c.to_string(),
                        true,
                    )? {
                        return Ok(Choice::Typed(text));
                    }
                }
                _ => (),
            }
        }
    }
}

impl<W: Write> Drop for Screen<'_, W> {
    fn drop(&mut self) {
        if !self.cursor_visible {
            let _ = self.out.write_all(b"\x1b[?25h");
            let _ = self.out.flush();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn application_cursor_arrows_and_f4_consume_the_whole_key() {
        for (code, expected) in [
            ('A', Key::ArrowUp),
            ('B', Key::ArrowDown),
            ('C', Key::ArrowRight),
            ('D', Key::ArrowLeft),
            ('S', Key::Unknown),
        ] {
            let mut keys = [Key::UnknownEscSeq(vec!['O']), Key::Char(code)].into_iter();
            assert_eq!(next_key(&mut || Ok(keys.next().unwrap())), Ok(expected));
            assert!(keys.next().is_none());
        }
    }

    #[test]
    fn each_step_has_its_own_divider_and_only_completed_choices_have_summaries() {
        let layout = Layout {
            width: 72,
            height: 24,
        };
        let results = ["5개 선택", "현재 안 읽은 메일"];
        for active in 0..STEPS.len() {
            let header = layout.header(&results[..active]);
            for (i, step) in STEPS.iter().enumerate() {
                let title = header.iter().position(|line| line.contains(step));
                if i > active {
                    assert!(title.is_none());
                    continue;
                }
                let title = title.unwrap();
                assert_eq!(header[title - 1], layout.rule(i == active));
                if i < active {
                    assert!(header[title].contains(results[i]));
                }
            }
        }
    }

    #[test]
    fn saved_settings_page_preserves_long_names_and_keeps_actions_visible_on_a_small_terminal() {
        let layout = Layout {
            width: 34,
            height: 13,
        };
        let long_name = "연동할메일".repeat(10);
        let saved = ResumeOverview {
            settings: vec![
                ("네이버 메일함", long_name.clone()),
                ("Gmail 라벨", "Personal".into()),
            ],
            counts: QueueProgress {
                held: 2,
                ..Default::default()
            },
            reasons: [("Gmail 스팸함 또는 휴지통에서 같은 메일 ID 발견".into(), 2)].into(),
        };
        let mut offset = 0;
        let mut all = String::new();
        loop {
            let mut frame = layout.brand();
            let size = layout.resume(&mut frame, &saved, 1, &mut offset);
            assert!(
                frame.len() < layout.height
                    && frame.iter().all(|l| measure_text_width(l) <= layout.width)
            );
            let text = frame.join("\n");
            assert!(text.contains("› 설정 다시 선택") && text.contains("Esc/Q"));
            let marker = frame.iter().position(|l| l.contains("[ 이전")).unwrap();
            all.push_str(&frame[1..marker].join("").replace(' ', ""));
            let current = offset;
            offset += size;
            let mut next = layout.brand();
            layout.resume(&mut next, &saved, 1, &mut offset);
            if current == offset {
                break;
            }
        }
        assert!(
            all.contains(&long_name) && all.contains("Personal") && all.contains("같은메일ID발견")
        );
    }

    #[test]
    fn trash_preview_shows_activity_before_a_total_and_keeps_the_completed_count_during_waits() {
        let completed = ["5개 선택", "현재 안 읽은 메일"];
        for (width, height) in [(76, 24), (35, 15), (30, 10)] {
            let layout = Layout { width, height };
            let seconds = Duration::from_secs;
            let prep =
                layout.preview_lines(&completed, PreviewProgress::START, seconds(0), seconds(0));
            assert!(prep.iter().any(|l| l.contains("대조할 메일 수 확인 중")));
            assert!(!prep.iter().any(|l| l.contains('%')));
            let progress = PreviewProgress {
                task: "네이버 원문 조회",
                counts: Some((2, 131)),
            };
            let a = layout.preview_lines(&completed, progress, seconds(11), seconds(1));
            let b = layout.preview_lines(
                &completed,
                progress,
                Duration::from_millis(12_250),
                seconds(2),
            );
            for frame in [&a, &b] {
                let text = frame.join("\n");
                assert!(text.contains("대조 완료 2/131통") && text.contains("1%"));
                assert!(text.contains("네이버 원문 조회") && text.contains("Ctrl+C"));
                assert!(
                    frame.len() < height && frame.iter().all(|l| measure_text_width(l) <= width)
                );
            }
            assert_eq!(
                a.iter().find(|l| l.contains('░')),
                b.iter().find(|l| l.contains('░'))
            );
            assert!(a.iter().any(|l| l.contains("●··")));
            assert!(b.iter().any(|l| l.contains("·●·")));
            assert!(a.iter().any(|l| l.contains("응답 대기 1초")));
            assert!(b.iter().any(|l| l.contains("응답 대기 2초")));
        }
    }

    #[test]
    fn key_hints_wrap_by_visible_cells_even_in_color() {
        let layout = Layout {
            width: 20,
            height: 24,
        };
        let groups = ["\x1b[1mEnter\x1b[0m 선택", "\x1b[1mQ\x1b[0m 취소"];
        assert_eq!(layout.wrap(groups, "   "), [groups.join("   ")]);
    }

    #[test]
    fn label_cursor_edits_multibyte_names_and_scrolls_to_the_caret() {
        let mut field = LabelField::new("메일함");
        field.edit(Key::ArrowRight);
        field.edit(Key::ArrowLeft);
        field.edit(Key::Backspace);
        field.edit(Key::Char('일'));
        assert_eq!(field.text, "메일함");
        assert_eq!(console::strip_ansi_codes(&field.display(3)), "일│");
        field.edit(Key::Home);
        field.edit(Key::Del);
        assert_eq!(field.text, "일함");
        assert_eq!(console::strip_ansi_codes(&field.display(4)), "│일");
    }

    #[test]
    fn narrow_review_keeps_the_total_and_buttons_visible_on_every_page() {
        let layout = Layout {
            width: 35,
            height: 15,
        };
        let mut config: Config = toml::from_str(include_str!("../config.example.toml")).unwrap();
        config.initial_import = crate::config::InitialImport::Unread;
        let counts = [
            ("받은메일함", 14, 12),
            ("한글 이름이 화면보다 훨씬 긴 개인 메일함입니다", 7, 7),
            ("프로모션", 3, 3),
            ("SNS", 2, 2),
            ("카페", 0, 0),
        ]
        .map(|(name, in_range, planned)| ReviewRow {
            name,
            in_range,
            planned,
            retries: usize::from(name == "받은메일함"),
            completed: 0,
            held: 0,
            discarded: 0,
            linking: 0,
            continuing_outside: 0,
        });
        let mut offset = 0;
        let mut seen = Vec::new();
        loop {
            let mut lines = layout.header(&["5개 · 안 읽음 198통", "최근 26통"]);
            assert!(
                lines
                    .iter()
                    .any(|line| line.contains("메일함") && line.contains("198통"))
            );
            let size = layout.review(
                &mut lines,
                &counts,
                &config,
                1,
                &ReviewField::Buttons,
                &mut offset,
            );
            assert!(lines.len() < layout.height);
            assert!(
                lines
                    .iter()
                    .all(|line| measure_text_width(line) <= layout.width)
            );
            assert!(
                lines
                    .iter()
                    .any(|line| line.contains("합계") && line.contains("24통"))
            );
            assert!(lines.iter().any(|line| line.contains("› 취소")));
            assert!(
                lines
                    .iter()
                    .any(|line| line.contains("Gmail 읽음 → 네이버")
                        && line.contains("꺼짐 [Space]"))
            );
            assert!(lines.iter().any(|line| line.contains("범위 대상 26통")));
            assert!(lines.iter().any(|line| line.contains("이력 제외 2통")));
            assert!(lines.iter().any(|line| line.contains("] 다음")));
            for (index, row) in counts.iter().enumerate().skip(offset).take(size) {
                assert!(lines.contains(&layout.columns(row.name, &format!("{}통", row.planned))));
                seen.push(index);
            }
            if offset + size >= counts.len() {
                break;
            }
            offset += size;
        }
        assert!((0..counts.len()).all(|i| seen.contains(&i)));
        let mut field = LabelField::new("INBOX");
        field.edit(Key::End);
        field.error = Some(invalid_label_hint(GmailTransport::Imap, &field.text));
        let mut lines = layout.header(&["5개 · 안 읽음 198통", "최근 26통"]);
        layout.review(
            &mut lines,
            &counts,
            &config,
            1,
            &ReviewField::Label(field),
            &mut offset,
        );
        assert!(lines.len() < layout.height);
        assert!(lines.iter().any(|line| line.contains("예약된 이름")));
        assert!(
            lines
                .iter()
                .any(|line| line.contains("합계") && line.contains("24통"))
        );
        assert!(lines.iter().any(|line| line.contains("되돌리기")));

        let mut resumed = counts;
        resumed[0].in_range = 200;
        resumed[0].planned = 186;
        resumed[0].completed = 12;
        resumed[0].held = 2;
        resumed[0].discarded = 2;
        resumed[0].linking = 3;
        resumed[0].retries = 4;
        let mut lines = layout.header(&["5개 · 안 읽음 212통", "현재 안 읽은 메일"]);
        layout.review(
            &mut lines,
            &resumed,
            &config,
            1,
            &ReviewField::Buttons,
            &mut 0,
        );
        assert!(lines.len() < layout.height);
        assert!(
            lines
                .iter()
                .any(|line| line.contains("완료 12통") && line.contains("제외 2통"))
        );
        assert!(lines.iter().any(|line| line.contains("› 취소")));
    }
}

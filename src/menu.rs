use crate::{
    config::{Config, GmailTransport},
    error::{Error, Result},
    state::QueueHistory,
    trash::PreviewProgress,
};
use console::{Alignment, Key, Term, measure_text_width, pad_str, style, truncate_str};
use std::{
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

const CONVERSATION_READ: &str =
    "Gmail에서 한 대화를 열면 네이버 원본도 여러 통이 함께 읽음으로 바뀔 수 있습니다.";
const STEPS: [&str; 3] = ["메일함 선택", "가져올 범위", "시작 확인"];
const RANGES: [&str; 5] = [
    "새 메일부터",
    "현재 안 읽은 메일 전부",
    "최근 N통",
    "최근 N일",
    "지정 날짜부터",
];
const ACTIONS: [&str; 4] = ["취소", "이 설정으로 시작", "이전 단계", "통수 상세"];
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
    pub queued: usize,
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
    pub folders: Vec<String>,
    pub auto_folders: bool,
    pub range: String,
    pub label: Option<String>,
    pub existing_read: Option<bool>,
    pub trash: Option<crate::trash::Policy>,
    pub history: QueueHistory,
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

    fn step_title(&self, stage: usize) -> String {
        self.clip(&format!(
            "{}   {}",
            style(format!("{}/3", stage + 1)).cyan().bold(),
            style(STEPS[stage]).bold()
        ))
    }

    fn header(&self, completed: &[&str]) -> Vec<String> {
        let mut lines = self.brand();
        if self.height >= 14 {
            lines.push(self.rule(true));
        }
        lines.push(self.step_title(completed.len()));
        if !completed.is_empty() {
            let choices = ["메일함", "범위"]
                .into_iter()
                .zip(completed)
                .map(|(key, value)| format!("{key} {}", value.trim_end_matches(" (한국 시간)")));
            lines.extend(
                self.wrap(choices, "    ")
                    .into_iter()
                    .map(|s| style(s).dim().to_string()),
            );
        }
        if self.height >= 18 {
            lines.push(String::new());
        }
        lines
    }

    /// Spend spare rows between groups; never drop information to make space.
    pub(crate) fn sections(&self, groups: Vec<Vec<String>>, room: usize) -> Vec<String> {
        let mut spare = room.saturating_sub(groups.iter().map(Vec::len).sum());
        let mut lines = Vec::new();
        for group in groups.into_iter().filter(|group| !group.is_empty()) {
            if !lines.is_empty() && spare > 0 {
                lines.push(String::new());
                spare -= 1;
            }
            lines.extend(group);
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
                format!("{} {action}", style(key).cyan().bold())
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
        let compact = self.width < 54;
        let names = if compact {
            ["취소", "시작", "이전", "상세"]
        } else {
            ACTIONS
        };
        let buttons = names.iter().enumerate().map(|(i, name)| {
            let active = Some(i) == focus;
            let text = if active {
                format!(" › {name} ")
            } else {
                format!("   {name} ")
            };
            if i == 1 && !active {
                style(text).cyan().bold().to_string()
            } else {
                self.focus(text, active)
            }
        });
        self.wrap(buttons, if compact { " " } else { "   " })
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
        let room = self.height.saturating_sub(lines.len() + keys.len() + 2);
        let gap = usize::from(self.height >= 18 && room > count.min(4) * 2);
        if room >= count.min(4) + 2 && lines.last().is_some_and(|s| !s.is_empty()) {
            lines.push(String::new());
        }
        let remaining = self.height.saturating_sub(lines.len() + keys.len() + 2);
        let visible = ((remaining + gap) / (1 + gap)).max(1);
        let first = (focus + 1).saturating_sub(visible);
        // Keep each value close to its option, even in a wide terminal.
        let list = Layout {
            width: self.width.min(56),
            height: self.height,
        };
        for i in first..(first + visible).min(count) {
            if i > first && gap > 0 {
                lines.push(String::new());
            }
            let cursor = if i == focus { "›" } else { " " };
            let (label, value) = row(i);
            let row = list.columns(&format!("{cursor} {label}"), &value);
            lines.push(self.focus(row, i == focus));
        }
        if lines.len() + keys.len() + 2 < self.height {
            lines.push(String::new());
        }
        lines.push(self.rule(false));
        lines.extend(keys);
    }

    fn saved_field(&self, lines: &mut Vec<String>, name: &str, mut value: &str) {
        let indent = if self.width >= 48 { 24 } else { 2 };
        let mut prefix = if self.width >= 48 {
            pad_str(name, indent, Alignment::Left, None).into_owned()
        } else {
            lines.push(self.clip(name));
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

    fn resume_paragraphs(&self, saved: &ResumeOverview) -> [Vec<String>; 2] {
        let history = &saved.history;
        let counts = history.counts;
        let linked = counts.completed - history.trash_done - history.files_saved;
        let mut previous = vec![style("지난번 처리 결과").bold().to_string()];
        if linked > 0 {
            previous.push(format!(
                "네이버 메일 {}을 Gmail과 연결했습니다.",
                style(format!("{linked}통")).bold()
            ));
        }
        if history.files_saved > 0 {
            previous.push(format!(
                "Gmail에 원문 파일로 저장한 {}통은 네이버에 읽음이나 휴지통 이동을 반영하지 않습니다.",
                history.files_saved
            ));
        }
        if history.trash_done > 0 {
            previous.push(format!(
                "Gmail 휴지통 설정에 따라 네이버 원본 {}통을 처리했습니다.",
                history.trash_done
            ));
        }
        if counts.held > 0 {
            previous.push(format!(
                "{}은 건너뛰었습니다. 이어서 시작해도 자동으로 다시 가져오지 않습니다.",
                style(format!("{}통", counts.held)).bold()
            ));
            for (reason, n) in counts.exclusion_reasons(&history.reasons) {
                previous.push(format!("{n}통 · {reason}"));
            }
        }
        let naver = counts.naver.outside_exclusions(&history.reasons);
        for (label, count) in naver.rows() {
            previous.push(format!("{label} {count}통"));
        }
        if counts.waiting == 0 && counts.retrying == 0 && counts.naver.rows().next().is_none() {
            previous.push("지난번 작업에서 이어서 처리할 메일은 없습니다.".into());
        }
        if counts.waiting > 0 {
            previous.push(format!(
                "지난번 작업에서 {}통이 처리를 기다리고 있습니다.",
                counts.waiting
            ));
        }
        if counts.unconfirmed > 0 {
            previous.push(format!(
                "{}통은 Gmail에 도착했는지만 확인합니다. 자동으로 다시 보내지 않습니다.",
                counts.unconfirmed
            ));
        }
        if counts.retrying > counts.unconfirmed {
            previous.push(format!(
                "지난번에 처리를 마치지 못한 {}통은 다시 확인합니다.",
                counts.retrying - counts.unconfirmed
            ));
        }

        let mut plan = vec![
            style("이어서 시작하면").bold().to_string(),
            format!(
                "네이버 메일함 {}곳에서 지난 확인 이후 도착한 메일을 Gmail로 가져옵니다.",
                saved.folders.len()
            ),
        ];
        let names = saved.folders.join(", ");
        if !names.is_empty() && measure_text_width(&names) + 2 <= self.width {
            plan.push(format!("({names})"));
        }
        plan.push(match &saved.label {
            Some(label) => format!(
                "가져온 메일에는 Gmail에서 {} 라벨을 붙입니다.",
                style(format!("‘{label}’")).bold()
            ),
            None => "가져온 메일은 별도 라벨 없이 Gmail 받은편지함에 표시합니다.".into(),
        });
        plan.push(saved.trash.unwrap_or_default().description().into());
        if saved.trash.is_none() {
            plan.push("↳ 저장된 휴지통 설정이 없어 기본값을 사용합니다.".into());
        }
        [previous, plan]
    }

    fn resume(
        &self,
        lines: &mut Vec<String>,
        saved: &ResumeOverview,
        focus: usize,
        page: &mut usize,
    ) -> usize {
        if self.height >= 16 {
            lines.push(self.rule(true));
        }
        let hints = [
            "↑↓ 이동",
            if saved.history.counts.held > 0 {
                "→ 설정·제외 사유"
            } else {
                "→ 설정 상세"
            },
            ["Enter 바로 시작", "Enter 설정 열기", "Enter 닫기"][focus],
            "Esc/Q 취소",
        ];
        // Keep the three actions and keys on screen while longer explanations can be paged.
        let room = self
            .height
            .saturating_sub(lines.len() + self.hints(&hints).len() + 6)
            .max(1);
        let mut pages = Vec::new();
        let mut body = Vec::new();
        for (section, paragraphs) in self.resume_paragraphs(saved).into_iter().enumerate() {
            for (index, paragraph) in paragraphs.into_iter().enumerate() {
                let wrapped = self.wrap(paragraph.split_whitespace(), " ");
                let section_break = section > 0 && index == 0;
                if !body.is_empty()
                    && body.len() + usize::from(section_break) + wrapped.len() > room
                {
                    pages.push(std::mem::take(&mut body));
                } else if section_break && !body.is_empty() {
                    body.push(String::new());
                }
                for line in wrapped {
                    if body.len() == room {
                        pages.push(std::mem::take(&mut body));
                    }
                    body.push(line);
                }
            }
        }
        pages.push(body);
        *page = (*page).min(pages.len() - 1);
        let title = style("연동 재개").cyan().bold().to_string();
        if pages.len() > 1 {
            let nav = format!("설명 {}/{}  [이전 ]다음", *page + 1, pages.len());
            lines.push(self.columns(&title, &nav));
        } else {
            lines.push(title);
        }
        if pages[*page].len() < room {
            lines.push(String::new());
        }
        lines.extend_from_slice(&pages[*page]);
        self.options(lines, 3, focus, &hints, |i| {
            (
                ["이어서 시작", "설정 다시 선택", "취소"][i].into(),
                String::new(),
            )
        });
        pages.len()
    }

    fn resume_details(&self, saved: &ResumeOverview) -> Vec<String> {
        let mut folders = format!("{}개 · {}", saved.folders.len(), saved.folders.join(" · "));
        if saved.auto_folders {
            folders.push_str(" (스마트 메일함 자동 확인)");
        }
        let mut fields = vec![
            ("네이버 메일함", folders.as_str()),
            ("첫 가져오기 범위", &saved.range),
            ("Gmail 라벨", saved.label.as_deref().unwrap_or("사용 안 함")),
        ];
        if let Some(read) = saved.existing_read {
            fields.push((
                "이미 읽은 Gmail 메일",
                if read {
                    "연결할 때 네이버에도 읽음 표시"
                } else {
                    "연결할 때 네이버 읽음 상태 유지"
                },
            ));
        }
        let trash_field = if saved.trash.is_some() {
            "Gmail 휴지통 (저장됨)"
        } else {
            "Gmail 휴지통 (기본값)"
        };
        fields.push((trash_field, saved.trash.unwrap_or_default().description()));
        let mut lines = Vec::new();
        for (name, value) in fields {
            self.saved_field(&mut lines, name, value);
            lines.push(String::new());
        }
        let mut counts = saved.history.counts;
        counts.naver = counts.naver.outside_exclusions(&saved.history.reasons);
        lines.push(
            style(format!("지난 처리 결과 · {}", counts.total_label()))
                .bold()
                .to_string(),
        );
        lines.extend(self.wrap(counts.to_string().split(" · "), " · "));
        if counts.held > 0 {
            lines.push(String::new());
            lines.extend(self.wrap(
                "자동 제외된 메일은 재개해도 다시 가져오지 않습니다.".split_whitespace(),
                " ",
            ));
            for (reason, n) in counts.exclusion_reasons(&saved.history.reasons) {
                lines.extend(self.wrap(format!("{n}통 · {reason}").split_whitespace(), " "));
            }
        }
        lines
    }

    fn detail_page(&self, title: &str, body: &[String], page: &mut usize) -> (Vec<String>, usize) {
        let mut lines = self.brand();
        if self.height >= 16 {
            lines.push(self.rule(true));
        }
        let back = self.hints(&["←/Esc 돌아가기"]);
        let keys = if body.len() + lines.len() + back.len() + 3 <= self.height {
            back
        } else {
            self.hints(&["↑↓ 넘기기", "←/Esc 돌아가기"])
        };
        let space = self
            .height
            .saturating_sub(lines.len() + keys.len() + 3)
            .max(1);
        let pages = body.len().div_ceil(space).max(1);
        *page = (*page).min(pages - 1);
        let counter = if pages > 1 {
            format!("{} / {pages}", *page + 1)
        } else {
            String::new()
        };
        lines.push(self.columns(&style(title).cyan().bold().to_string(), &counter));
        lines.extend_from_slice(&body[*page * space..((*page + 1) * space).min(body.len())]);
        if lines.len() + keys.len() + 2 < self.height {
            lines.push(String::new());
        }
        lines.push(self.rule(false));
        lines.extend(keys);
        (lines, pages)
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

    fn review_details(&self, counts: &[ReviewRow<'_>], config: &Config) -> Vec<String> {
        let total: usize = counts.iter().map(|r| r.planned).sum();
        let in_range: usize = counts.iter().map(|r| r.in_range).sum();
        let retries: usize = counts.iter().map(|r| r.retries).sum();
        let outside: usize = counts.iter().map(|r| r.continuing_outside).sum();
        let completed: usize = counts.iter().map(|r| r.completed).sum();
        let held: usize = counts.iter().map(|r| r.held).sum();
        let discarded: usize = counts.iter().map(|r| r.discarded).sum();
        let linking: usize = counts.iter().map(|r| r.linking).sum();
        let queued: usize = counts.iter().map(|r| r.queued).sum();
        let excluded = in_range + outside - total;
        let trash_count = config.trash.approved_count();
        let mut lines = vec![
            style(format!("처리 예정 합계 {}통", total + trash_count))
                .bold()
                .to_string(),
        ];
        let mut breakdown = vec![format!("범위 대상 {in_range}통")];
        if completed + held == 0 {
            breakdown.push(format!("이력 제외 {excluded}통"));
        } else {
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
        if queued > 0 {
            breakdown.push(format!("기존 처리 대기 {queued}통 포함"));
        }
        if trash_count > 0 {
            lines.extend(self.wrap(
                [
                    format!("Gmail 가져오기·연결 {total}통"),
                    format!("기존 휴지통 처리 {trash_count}통"),
                ],
                "  ·  ",
            ));
        }
        lines.extend(self.wrap(breakdown, "  ·  "));
        if linking > 0 {
            lines.extend(self.wrap(
                format!("기존 Gmail 메일과 연결 마무리 {linking}통 포함").split_whitespace(),
                " ",
            ));
        }
        if retries > 0 {
            lines.extend(
                self.wrap(
                    format!(
                        "Gmail 도착 확인이 남은 {retries}통 포함 · Gmail에서 찾지 못하면 1회 재전송"
                    )
                    .split_whitespace(),
                    " ",
                ),
            );
        }
        lines.push(String::new());
        lines.push(
            style(self.review_columns(
                "메일함",
                "범위 대상",
                "이력 제외",
                "처리 예정",
                excluded > 0,
            ))
            .bold()
            .to_string(),
        );
        for row in counts {
            if self.height >= 18 {
                lines.push(String::new());
            }
            lines.push(self.review_columns(
                row.name,
                &format!("{}통", row.in_range),
                &format!("{}통", row.in_range + row.continuing_outside - row.planned),
                &format!("{}통", row.planned),
                excluded > 0,
            ));
            if self.width < 52 && excluded > 0 {
                lines.extend(self.wrap(
                    [
                        format!("범위 {}통", row.in_range),
                        format!(
                            "이력 제외 {}통",
                            row.in_range + row.continuing_outside - row.planned
                        ),
                    ],
                    "   ",
                ));
            }
        }
        lines.push(String::new());
        lines.extend(self.wrap(CONVERSATION_READ.split_whitespace(), " "));
        lines
    }

    fn review(
        &self,
        lines: &mut Vec<String>,
        counts: &[ReviewRow<'_>],
        config: &Config,
        focus: usize,
        field: &ReviewField,
    ) {
        let import: usize = counts.iter().map(|r| r.planned).sum();
        let retries: usize = counts.iter().map(|r| r.retries).sum();
        let trash = config.trash.approved_count();
        let mut impact = self.wrap(
            [
                style("이번에 처리할 메일 합계").bold().to_string(),
                style(format!(" {}통 ", import + trash))
                    .black()
                    .on_cyan()
                    .bold()
                    .to_string(),
            ],
            "  ",
        );
        if trash > 0 {
            let action = if config.trash.policy == crate::trash::Policy::Move {
                "휴지통 이동"
            } else {
                "읽음 표시"
            };
            impact.extend(self.wrap(
                [
                    format!("Gmail 가져오기·연결 {import}통"),
                    format!("네이버 원본 {trash}통 {action}"),
                ],
                "  ·  ",
            ));
        }
        if retries > 0 {
            impact.extend(
                self.wrap(
                    [
                        format!("Gmail 도착 확인이 남은 {retries}통 포함"),
                        "Gmail에 없으면 1회 재전송".into(),
                        "중복 가능".into(),
                    ],
                    " · ",
                )
                .into_iter()
                .map(|s| style(s).yellow().to_string()),
            );
        }

        let keys = match field {
            ReviewField::Label(LabelField {
                error: Some(error), ..
            }) => {
                let mut keys = vec![style(self.clip(error)).yellow().bold().to_string()];
                keys.extend(self.hints(&["Enter 다시 적용", "Esc 되돌리기"]));
                keys
            }
            ReviewField::Label(value) if value.cursor.is_none() => {
                self.hints(&["입력 새 이름", "Enter 라벨 옵션", "Esc 복귀"])
            }
            ReviewField::Label(_) => self.hints(&["Enter 적용", "Esc 되돌리기", "빈칸 끄기"]),
            ReviewField::ExistingRead => self.hints(&["← 끄기", "→ 켜기", "↓ 라벨", "Esc 복귀"]),
            ReviewField::Trash => self.hints(&["Enter 휴지통 설정", "↓ 다음 항목", "Esc 복귀"]),
            ReviewField::Buttons => {
                self.hints(&["↑ 설정 편집", "←→ 버튼", "Enter 결정", "Esc 뒤로"])
            }
        };
        let compact = self.width < 48;
        let indent = if compact { 13 } else { 22 };
        let row = |name: &str, value: &str, focused| {
            let marker = if focused { "› " } else { "  " };
            let label = pad_str(name, indent, Alignment::Left, None);
            self.focus(self.clip(&format!("{marker}{label}  {value}")), focused)
        };
        let mut settings = vec![row(
            if compact {
                "Gmail 휴지통"
            } else {
                "Gmail 휴지통의 메일"
            },
            config.trash.policy.short_label(),
            matches!(field, ReviewField::Trash),
        )];
        if config.can_sync_existing_read() {
            let read = match (config.sync_existing_read, compact) {
                (true, false) => "네이버에도 읽음 표시",
                (false, false) => "네이버 읽음 상태 유지",
                (true, true) => "네이버 반영 켬",
                (false, true) => "네이버 반영 끔",
            };
            settings.push(row(
                if compact {
                    "기존 읽음"
                } else {
                    "이미 읽은 Gmail 메일"
                },
                read,
                matches!(field, ReviewField::ExistingRead),
            ));
        }
        let width = self.width.saturating_sub(indent + 4);
        settings.push(match field {
            ReviewField::Label(field) => {
                let label = pad_str("Gmail 라벨", indent, Alignment::Left, None);
                self.clip(&format!("› {label}  {}", field.display(width)))
            }
            _ => row(
                "Gmail 라벨",
                config.copy_label().unwrap_or("사용 안 함"),
                false,
            ),
        });
        let mut buttons = self.actions(
            focus
                .checked_sub(1)
                .filter(|_| matches!(field, ReviewField::Buttons)),
        );
        let room = self.height.saturating_sub(1 + lines.len());
        if self.height >= 20
            && room >= impact.len() + settings.len() + buttons.len() + keys.len() + 5
        {
            buttons.insert(0, self.rule(false));
        }
        let spacious = room >= impact.len() + settings.len() * 2 + buttons.len() + keys.len() + 4;
        let mut options = Vec::new();
        if self.height >= 18 {
            options.push(style("연동 설정").bold().to_string());
            if spacious {
                options.push(String::new());
            }
        }
        for (i, setting) in settings.into_iter().enumerate() {
            if i > 0 && spacious {
                options.push(String::new());
            }
            options.push(setting);
        }
        let hint = self.wrap(CONVERSATION_READ.split_whitespace(), " ");
        if room >= impact.len() + options.len() + hint.len() + buttons.len() + keys.len() + 3 {
            options.extend(hint.into_iter().map(|line| style(line).dim().to_string()));
        }
        lines.extend(self.sections(vec![impact, options, buttons, keys], room));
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

    fn details(
        &mut self,
        read: &mut impl FnMut() -> io::Result<Key>,
        origin: &Page<'_>,
    ) -> Result<()> {
        let mut page = 0;
        loop {
            let layout = Layout::terminal();
            let (title, body) = match origin {
                Page::Resume(saved) => ("저장된 설정과 처리 기록", layout.resume_details(saved)),
                Page::Review { counts, config } => {
                    ("메일함별 예상 통수", layout.review_details(counts, config))
                }
                _ => return Ok(()),
            };
            let (lines, pages) = layout.detail_page(title, &body, &mut page);
            self.show(&layout, &lines, false)?;
            match next_key(read)? {
                Key::ArrowDown | Key::PageDown | Key::Char(']') => page = (page + 1).min(pages - 1),
                Key::ArrowUp | Key::PageUp | Key::Char('[') => page = page.saturating_sub(1),
                Key::ArrowLeft | Key::Escape | Key::Enter => return Ok(()),
                Key::Char('Q' | 'q') => return Err(Error("onboarding-cancelled")),
                _ => (),
            }
        }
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
        if layout.height >= 18 {
            lines.push(String::new());
        }
        lines.extend(layout.wrap(hint.split_whitespace(), " "));
        if layout.height >= 18 {
            lines.push(String::new());
        }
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
        let mut review_field = ReviewField::Buttons;
        let mut resume_page = 0;
        let initial_notice = notice;
        loop {
            let layout = Layout::terminal();
            let mut lines = if matches!(page, Page::Resume(_)) {
                layout.brand()
            } else {
                layout.header(completed)
            };
            let header_len = lines.len();
            let mut resume_pages = 1;
            if !notice.is_empty() {
                lines.extend(
                    layout
                        .wrap(notice.split_whitespace(), " ")
                        .into_iter()
                        .map(|s| style(s).yellow().bold().to_string()),
                );
            }
            match page {
                Page::Resume(saved) => {
                    resume_pages = layout.resume(&mut lines, saved, focus, &mut resume_page);
                }
                Page::Folders { counts, checks } => {
                    let selected = checks.iter().filter(|v| **v).count();
                    lines.extend(layout.wrap(folder_totals(counts, checks), "  ·  "));
                    if layout.height >= 18 {
                        lines.push(String::new());
                    }
                    let list = Layout {
                        width: layout.width.min(56),
                        height: layout.height,
                    };
                    lines.push(
                        list.columns(&format!("메일함  {selected}/{count}개 선택"), "안 읽음"),
                    );
                    layout.options(
                        &mut lines,
                        count,
                        focus,
                        &["↑↓ 이동", "←→ 해제/선택", "Enter 다음", "Esc/Q 취소"],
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
                                .wrap("처음 가져올 메일에만 적용합니다.".split_whitespace(), " ")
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
                    layout.review(&mut lines, counts, config, focus, &review_field);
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
                    lines.extend(
                        layout
                            .wrap(title.split_whitespace(), " ")
                            .into_iter()
                            .map(|s| style(s).bold().to_string()),
                    );
                    if layout.height >= 18 {
                        lines.push(String::new());
                    }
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
            if lines.len() >= layout.height && !matches!(page, Page::Resume(_)) {
                // On a short screen give notices, the effect on mail and the controls priority.
                lines.splice(..header_len, [layout.step_title(completed.len())]);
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
                Key::ArrowRight if matches!(page, Page::Resume(_)) => self.details(read, page)?,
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
                Key::PageDown | Key::Char(']') if resume_pages > 1 => {
                    resume_page = (resume_page + 1).min(resume_pages - 1);
                }
                Key::PageUp | Key::Char('[') if resume_pages > 1 => {
                    resume_page = resume_page.saturating_sub(1);
                }
                Key::PageDown | Key::PageUp | Key::Char(']' | '[')
                    if matches!(page, Page::Review { .. } | Page::Resume(_)) =>
                {
                    self.details(read, page)?
                }
                Key::Enter if matches!(page, Page::Review { .. }) && focus == last => {
                    self.details(read, page)?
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
    fn each_step_heads_its_screen_and_keeps_previous_choices_together() {
        let layout = Layout {
            width: 72,
            height: 24,
        };
        let results = ["5개 선택", "현재 안 읽은 메일"];
        for (stage, step) in STEPS.iter().enumerate() {
            let header = layout.header(&results[..stage]);
            let title = header
                .iter()
                .position(|s| s.contains(&format!("{}/3", stage + 1)))
                .unwrap();
            assert!(header[title].contains(step));
            assert_eq!(header[title - 1], layout.rule(true));
            for (i, result) in results.iter().enumerate() {
                assert_eq!(header.iter().any(|s| s.contains(result)), i < stage);
            }
        }
    }

    #[test]
    fn resume_explains_past_results_and_future_actions_at_both_terminal_sizes() {
        let long_name = "연동할메일".repeat(10);
        let mut saved = ResumeOverview {
            folders: vec![long_name.clone()],
            auto_folders: false,
            range: "최근 3일".into(),
            label: Some("Personal".into()),
            existing_read: Some(true),
            trash: None,
            history: QueueHistory {
                counts: crate::state::QueueProgress {
                    completed: 76,
                    held: 131,
                    ..Default::default()
                },
                reasons: [(
                    "Gmail 스팸함이나 휴지통에 있던 메일과 중복될 수 있어 가져오지 않았습니다."
                        .into(),
                    131,
                )]
                .into(),
                ..Default::default()
            },
        };
        for (width, height) in [(34, 13), (76, 24)] {
            let layout = Layout { width, height };
            let mut summary = String::new();
            for i in 0.. {
                let mut frame = layout.brand();
                let mut current = i;
                let pages = layout.resume(&mut frame, &saved, 1, &mut current);
                assert!(
                    frame.len() < height && frame.iter().all(|l| measure_text_width(l) <= width),
                    "{frame:?}"
                );
                assert!(frame.iter().any(|l| l.contains("› 설정 다시 선택")));
                assert!(frame.iter().any(|l| l.contains("연동 재개")));
                summary.push_str(&console::strip_ansi_codes(&frame.join(" ")));
                summary.push(' ');
                if i + 1 == pages {
                    assert_eq!(pages == 1, width == 76);
                    break;
                }
            }
            let summary = summary.split_whitespace().collect::<Vec<_>>().join(" ");
            for phrase in [
                "76통을 Gmail과 연결했습니다",
                "131통은 건너뛰었습니다",
                "자동으로 다시 가져오지 않습니다",
                "중복될 수 있어",
                "이어서 처리할 메일은 없습니다",
                "지난 확인 이후 도착한 메일",
                "‘Personal’ 라벨을 붙입니다",
                "읽음 상태는 그대로입니다",
                "저장된 휴지통 설정이 없어",
            ] {
                assert!(summary.contains(phrase), "{phrase}: {summary}");
            }
            assert!(!summary.contains(&long_name));
            let detail = layout.resume_details(&saved);
            let mut combined = String::new();
            for i in 0.. {
                let mut current = i;
                let (page, n) =
                    layout.detail_page("저장된 설정과 처리 기록", &detail, &mut current);
                assert!(page.len() < height && page.iter().all(|l| measure_text_width(l) <= width));
                assert!(!page.iter().any(|s| s.contains("Enter 바로 시작")));
                combined.push_str(
                    &page
                        .iter()
                        .skip_while(|s| !s.contains("저장된 설정과 처리 기록"))
                        .skip(1)
                        .take_while(|s| !s.contains('─'))
                        .cloned()
                        .collect::<String>()
                        .replace(' ', ""),
                );
                if i + 1 == n {
                    break;
                }
            }
            assert!(
                combined.contains(&long_name)
                    && combined.contains("Personal")
                    && combined.contains("중복될수있어"),
                "{combined}"
            );
        }
        saved.history.counts.retrying = 1;
        saved.history.trash_done = 2;
        saved.history.reasons = [("첫 번째 사유".into(), 100), ("다른 사유".into(), 31)].into();
        let layout = Layout {
            width: 76,
            height: 24,
        };
        let mut frame = layout.brand();
        layout.resume(&mut frame, &saved, 0, &mut 0);
        assert!(
            frame
                .join(" ")
                .contains("마치지 못한 1통은 다시 확인합니다")
                && frame.join(" ").contains("74통을 Gmail과 연결했습니다")
                && frame.join(" ").contains("네이버 원본 2통을 처리했습니다")
                && frame.join(" ").contains("100통 · 첫 번째 사유")
                && frame.join(" ").contains("31통 · 다른 사유")
                && !frame.join(" ").contains("이어서 처리할 메일은 없습니다")
        );
        saved.history.counts.unconfirmed = 1;
        saved.history.files_saved = 2;
        let [previous, _] = layout.resume_paragraphs(&saved);
        let text = previous.join("\n");
        assert!(text.contains("72통을 Gmail과 연결했습니다"));
        assert!(text.contains("원문 파일로 저장한 2통"));
        assert!(text.contains("1통은 Gmail에 도착했는지만 확인합니다"));
        assert!(!text.contains("마치지 못한 1통"));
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
            queued: 0,
        });
        let mut lines = layout.header(&["5개 · 안 읽음 198통", "최근 26통"]);
        layout.review(&mut lines, &counts, &config, 1, &ReviewField::Buttons);
        assert!(lines.len() < layout.height, "{lines:?}");
        assert!(lines.iter().all(|s| measure_text_width(s) <= layout.width));
        let summary = lines.join("\n");
        for value in [
            "198통",
            "합계",
            "24통",
            "› 취소",
            "네이버 반영 끔",
            "중복 가능",
            "상세",
        ] {
            assert!(summary.contains(value), "{value}: {summary}");
        }
        assert!(!summary.contains("프로모션"));
        let detail = layout.review_details(&counts, &config);
        for row in &counts {
            assert!(detail.contains(&layout.columns(row.name, &format!("{}통", row.planned))));
        }
        let all = detail.join("\n");
        assert!(all.contains("처리 예정 합계 24통"));
        assert!(all.contains("Gmail에서 한 대화"));
        let wide = Layout {
            width: 76,
            height: 24,
        };
        let mut overview = wide.header(&["5개", "현재 안 읽은 메일"]);
        wide.review(&mut overview, &counts, &config, 1, &ReviewField::Buttons);
        assert!(overview.len() < wide.height && overview.join(" ").contains("Gmail에서 한 대화"));
        assert!(all.contains("범위 대상 26통") && all.contains("이력 제외 2통"));
        let mut field = LabelField::new("INBOX");
        field.edit(Key::End);
        field.error = Some(invalid_label_hint(GmailTransport::Imap, &field.text));
        let mut lines = layout.header(&["5개 · 안 읽음 198통", "최근 26통"]);
        layout.review(&mut lines, &counts, &config, 1, &ReviewField::Label(field));
        assert!(lines.len() < layout.height, "{lines:?}");
        assert!(
            lines.iter().any(|l| l.contains("예약된 이름"))
                && lines.iter().any(|l| l.contains("되돌리기"))
        );
    }
}

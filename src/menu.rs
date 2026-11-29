use crate::error::{Error, Result};
use console::{Alignment, Key, Term, measure_text_width, pad_str, style, truncate_str};
use std::io::{self, Write};

pub(crate) enum Choice {
    Focused(usize),
    Typed(String),
    Back,
}

fn next_key(read: &mut impl FnMut() -> io::Result<Key>) -> Result<Key> {
    let mut read_or_cancel = || match read() {
        Ok(Key::CtrlC | Key::Char('\x04')) => Err(Error("onboarding-cancelled")),
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Err(Error("onboarding-cancelled")),
        result => Ok(result?),
    };
    let key = read_or_cancel()?;
    // In application cursor mode, console returns the SS3 prefix and its final byte separately.
    if matches!(&key, Key::UnknownEscSeq(seq) if seq == &['O']) {
        return Ok(match read_or_cancel()? {
            Key::Char('A') => Key::ArrowUp,
            Key::Char('B') => Key::ArrowDown,
            Key::Char('C') => Key::ArrowRight,
            Key::Char('D') => Key::ArrowLeft,
            _ => Key::Unknown,
        });
    }
    Ok(key)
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
}

pub(crate) enum Page<'a> {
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
        label: &'a str,
    },
    Label {
        planned: usize,
    },
}

struct Layout {
    width: usize,
    height: usize,
}

impl Layout {
    fn terminal() -> Self {
        let (rows, cols) = Term::stdout().size_checked().unwrap_or((24, 80));
        Self {
            width: usize::from(cols).saturating_sub(3).min(76),
            height: usize::from(rows),
        }
    }

    fn clip(&self, text: &str) -> String {
        truncate_str(text, self.width, "…").into_owned()
    }

    fn columns(&self, label: &str, value: &str) -> String {
        let value = truncate_str(value, self.width, "");
        let remaining = self.width.saturating_sub(measure_text_width(&value));
        if remaining < 3 {
            return format!("{}{value}", " ".repeat(remaining));
        }
        let label = truncate_str(label, remaining.saturating_sub(2), "…");
        let gap = remaining.saturating_sub(measure_text_width(&label));
        format!("{label}{}{value}", " ".repeat(gap))
    }

    fn rule(&self, active: bool) -> String {
        if active {
            style("━".repeat(self.width)).cyan().to_string()
        } else {
            style("─".repeat(self.width)).dim().to_string()
        }
    }

    fn header(&self, completed: &[&str]) -> Vec<String> {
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
                    style(brand).black().on_cyan().bold(),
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
        lines.push(self.rule(true));
        lines.push(self.clip(&format!(
            "{}  {}",
            style(format!("{}/3", stage + 1)).cyan().bold(),
            style(STEPS[stage]).bold()
        )));
        if self.height >= 22 {
            lines.push(String::new());
        }
        lines
    }

    fn wrap(&self, groups: impl IntoIterator<Item = impl AsRef<str>>, gap: &str) -> Vec<String> {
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

    fn hints(&self, groups: &[&str]) -> Vec<String> {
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
        label: &str,
        focus: usize,
        offset: &mut usize,
    ) -> usize {
        let total: usize = counts.iter().map(|r| r.planned).sum();
        let in_range: usize = counts.iter().map(|r| r.in_range).sum();
        let retries: usize = counts.iter().map(|r| r.retries).sum();
        let excluded = in_range - total;
        let sum = self.columns(" 처음 가져올 메일 합계", &format!("{total}통 "));
        lines.push(style(sum).black().on_cyan().bold().to_string());
        lines.extend(self.wrap(
            [
                format!("범위 대상 {in_range}통"),
                format!("이력 제외 {excluded}통"),
            ],
            "  ·  ",
        ));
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
                    "가져올 메일",
                    excluded > 0,
                ))
                .dim()
                .to_string(),
            );
        }
        let buttons = self.actions(focus.checked_sub(1));
        let keys = self.hints(&["방향키 이동", "Enter 결정", "Esc 뒤로", "Q 취소"]);
        let note = if retries > 0 {
            "Gmail 검색에 누락된 메일은 중복될 수 있습니다."
        } else if excluded > 0 {
            "이력 제외에는 전송 완료·삭제·보류 기록이 포함됩니다."
        } else {
            "시작 후에는 새 메일도 계속 받습니다."
        };
        let show_note = self.height >= 18;
        // Reserve the note if visible, rule, label selector, buttons, key hints, and cursor.
        let space = self
            .height
            .saturating_sub(lines.len() + buttons.len() + keys.len() + 3 + usize::from(show_note))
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
                &format!("{}통", row.in_range - row.planned),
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
        lines.push(self.rule(false));
        let cursor = if focus == 0 { "›" } else { " " };
        let value = if label.is_empty() { "끄기" } else { label };
        let setting = self.columns(&format!("{cursor} Gmail 라벨   {value}"), "[L 변경]");
        lines.push(self.focus(setting, focus == 0));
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
}

impl<'a, W: Write> Screen<'a, W> {
    pub(crate) fn new(out: &'a mut W) -> Self {
        Self {
            out,
            drawn: 0,
            cursor_visible: true,
        }
    }

    fn show(&mut self, layout: &Layout, lines: &[String], cursor_visible: bool) -> Result<()> {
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
            Page::Folders { counts, .. } => counts.len(),
            Page::Range { .. } => RANGES.len() + 1,
            Page::Review { .. } => ACTIONS.len() + 1,
            Page::Label { .. } => LABEL_OPTIONS.len(),
        };
        if focus >= count {
            return Err(Error("onboarding-no-options"));
        }
        let last = count - 1;
        let mut offset: usize = 0;
        let initial_notice = notice;
        loop {
            let layout = Layout::terminal();
            let mut lines = layout.header(completed);
            if !notice.is_empty() {
                lines.push(style(layout.clip(notice)).yellow().bold().to_string());
            }
            let mut page_size = 1;
            match page {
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
                Page::Review { counts, label } => {
                    page_size = layout.review(&mut lines, counts, label, focus, &mut offset);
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
            }
            self.show(&layout, &lines, false)?;
            notice = initial_notice;
            match next_key(read)? {
                Key::Escape => return Ok(Choice::Back),
                Key::Char('q' | 'Q') => return Err(Error("onboarding-cancelled")),
                Key::ArrowUp => focus = focus.saturating_sub(1),
                Key::ArrowDown => focus = (focus + 1).min(last),
                Key::ArrowLeft => match page {
                    Page::Folders { checks, .. } => checks[focus] = false,
                    _ => focus = focus.saturating_sub(1),
                },
                Key::ArrowRight => match page {
                    Page::Folders { checks, .. } => checks[focus] = true,
                    _ => focus = (focus + 1).min(last),
                },
                Key::Char(' ') => {
                    if let Page::Folders { checks, .. } = page {
                        checks[focus] = !checks[focus];
                    }
                }
                Key::Char('l' | 'L') if matches!(page, Page::Review { .. }) => {
                    return Ok(Choice::Focused(0));
                }
                Key::PageDown | Key::Char(']') if matches!(page, Page::Review { .. }) => {
                    offset = offset.saturating_add(page_size)
                }
                Key::PageUp | Key::Char('[') if matches!(page, Page::Review { .. }) => {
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
                        Page::Folders { counts, checks } => {
                            format!("직접 입력 · {}", folder_totals(counts, checks).join(" · "))
                        }
                        Page::Review { counts, .. } => format!(
                            "직접 입력 · 가져올 메일 {}통",
                            counts.iter().map(|r| r.planned).sum::<usize>()
                        ),
                        Page::Label { planned } => format!("직접 입력 · 가져올 메일 {planned}통"),
                        Page::Range { .. } => "직접 입력".to_owned(),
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
    fn key_hints_wrap_by_visible_cells_even_in_color() {
        let layout = Layout {
            width: 20,
            height: 24,
        };
        let groups = ["\x1b[1mEnter\x1b[0m 선택", "\x1b[1mQ\x1b[0m 취소"];
        assert_eq!(layout.wrap(groups, "   "), [groups.join("   ")]);
    }

    #[test]
    fn narrow_review_keeps_the_total_and_buttons_visible_on_every_page() {
        let layout = Layout {
            width: 35,
            height: 15,
        };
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
            let size = layout.review(&mut lines, &counts, "PostNaru", 1, &mut offset);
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
    }
}

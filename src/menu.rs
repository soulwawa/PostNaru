use crate::error::{Error, Result};
use console::{Key, Term, measure_text_width, truncate_str};
use std::io::{self, Write};

pub(crate) enum Choice {
    Focused(usize),
    Typed(String),
}

fn next_key(read: &mut impl FnMut() -> io::Result<Key>) -> Result<Key> {
    let mut read_or_cancel = || match read() {
        Ok(Key::CtrlC | Key::Escape | Key::Char('\x04')) => Err(Error("onboarding-cancelled")),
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

pub(crate) fn line(
    read: &mut impl FnMut() -> io::Result<Key>,
    out: &mut impl Write,
    prompt: &str,
    initial: &str,
) -> Result<String> {
    write!(out, "{prompt} > {initial}")?;
    let mut text = initial.to_owned();
    loop {
        out.flush()?;
        match next_key(read)? {
            Key::Enter => {
                writeln!(out)?;
                let value = text.trim();
                if value.eq_ignore_ascii_case("q") || value == "취소" {
                    return Err(Error("onboarding-cancelled"));
                }
                return Ok(value.to_owned());
            }
            Key::Backspace => {
                if let Some(c) = text.pop() {
                    let width = measure_text_width(c.encode_utf8(&mut [0; 4]));
                    if width > 0 {
                        write!(out, "\x1b[{width}D\x1b[K")?;
                    }
                }
            }
            Key::Char(c) if !c.is_control() => {
                text.push(c);
                write!(out, "{c}")?;
            }
            _ => (),
        }
    }
}

pub(crate) fn pick(
    read: &mut impl FnMut() -> io::Result<Key>,
    out: &mut impl Write,
    labels: &[impl AsRef<str>],
    mut focus: usize,
    mut checks: Option<&mut [bool]>,
) -> Result<Choice> {
    let mut drawn = 0;
    let mut hint = "";
    loop {
        let (height, width) = Term::stdout().size();
        let rows = usize::from(if height == 0 { 24 } else { height })
            .saturating_sub(5)
            .max(1)
            .min(labels.len());
        let width = usize::from(if width == 0 { 80 } else { width }).saturating_sub(1);
        let first = (focus + 1).saturating_sub(rows);
        if drawn > 0 {
            write!(out, "\r\x1b[{drawn}A\x1b[J")?;
        }
        for (i, label) in labels.iter().enumerate().skip(first).take(rows) {
            let cursor = if i == focus { "›" } else { " " };
            let label = label.as_ref();
            let row = match &checks {
                Some(items) => {
                    let mark = if items[i] { "x" } else { " " };
                    format!("{cursor} {}. [{mark}] {label}", i + 1)
                }
                None => format!("{cursor} {label}"),
            };
            writeln!(out, "{}", truncate_str(&row, width, ""))?;
        }
        drawn = rows;
        write!(out, "{}", truncate_str(hint, width, ""))?;
        out.flush()?;
        hint = "";
        match next_key(read)? {
            Key::Char('q' | 'Q') => return Err(Error("onboarding-cancelled")),
            Key::ArrowUp => focus = focus.saturating_sub(1),
            Key::ArrowDown => focus = (focus + 1).min(labels.len() - 1),
            Key::ArrowLeft => match &mut checks {
                Some(items) => items[focus] = false,
                None => focus = focus.saturating_sub(1),
            },
            Key::ArrowRight => match &mut checks {
                Some(items) => items[focus] = true,
                None => focus = (focus + 1).min(labels.len() - 1),
            },
            Key::Char(' ') => {
                if let Some(items) = &mut checks {
                    items[focus] = !items[focus];
                }
            }
            Key::Enter => {
                if checks.as_ref().is_some_and(|items| !items.contains(&true)) {
                    hint = "메일함을 한 곳 이상 선택하세요.";
                } else {
                    writeln!(out)?;
                    return Ok(Choice::Focused(focus));
                }
            }
            Key::Char(c) if !c.is_control() && !c.is_whitespace() => {
                write!(out, "\r\x1b[K")?;
                return Ok(Choice::Typed(line(read, out, "직접 입력", &c.to_string())?));
            }
            _ => (),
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
}

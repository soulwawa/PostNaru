use crate::{
    config::{Config, DEFAULT_GMAIL_LABEL, GmailTransport, InitialImport},
    engine,
    error::{Error, Result},
    menu::{Choice, Page, Screen},
    now,
    source::Source,
    state::State,
};
use console::Key;
use std::{
    collections::BTreeSet,
    io::{self, Write},
};

fn choose_folders(
    read: &mut impl FnMut() -> io::Result<Key>,
    screen: &mut Screen<'_, impl Write>,
    config: &Config,
    available: &[(String, usize)],
    selected: &[String],
) -> Result<Vec<String>> {
    let counts: Vec<_> = available
        .iter()
        .map(|(name, count)| (config.display_folder(name), *count))
        .collect();
    let mut checks: Vec<_> = available
        .iter()
        .map(|(name, _)| selected.contains(name))
        .collect();
    let mut notice = "";
    loop {
        match screen.pick(
            read,
            &[],
            &mut Page::Folders {
                counts: &counts,
                checks: &mut checks,
            },
            0,
            notice,
        )? {
            Choice::Focused(_) => (),
            Choice::Typed(value) if value == "전체" => checks.fill(true),
            Choice::Typed(value) => {
                let numbers: Option<BTreeSet<usize>> = value
                    .split(',')
                    .map(|part| {
                        part.trim()
                            .parse()
                            .ok()
                            .filter(|i| (1..=available.len()).contains(i))
                    })
                    .collect();
                let Some(numbers) = numbers else {
                    notice = "목록에 있는 번호를 입력하세요. 여러 개는 1,3처럼 입력합니다.";
                    continue;
                };
                for (i, checked) in checks.iter_mut().enumerate() {
                    *checked = numbers.contains(&(i + 1));
                }
            }
        }
        return Ok(available
            .iter()
            .zip(&checks)
            .filter(|(_, checked)| **checked)
            .map(|((name, _), _)| name.clone())
            .collect());
    }
}

fn choose_range(
    read: &mut impl FnMut() -> io::Result<Key>,
    screen: &mut Screen<'_, impl Write>,
    folders: &str,
    default: InitialImport,
) -> Result<InitialImport> {
    let initial = match default {
        InitialImport::NewOnly => 0,
        InitialImport::Unread => 1,
        InitialImport::Count(_) => 2,
        InitialImport::Days(_) => 3,
        InitialImport::Since(_) => 4,
    };
    let preset = default.description()?;
    let completed = [folders];
    let mut page = Page::Range {
        initial,
        preset: &preset,
    };
    let mut notice = "";
    loop {
        let index = match screen.pick(read, &completed, &mut page, initial, notice)? {
            Choice::Focused(i) => i,
            Choice::Typed(value) => match value.as_str() {
                "1" => 0,
                "2" => 1,
                "3" => 2,
                "4" => 3,
                "5" => 4,
                _ => {
                    notice = "1부터 5까지의 번호를 선택하세요.";
                    continue;
                }
            },
        };
        let (key, prompt) = match index {
            0 => return Ok(InitialImport::NewOnly),
            1 => return Ok(InitialImport::Unread),
            2 => ("count", "선택한 메일함을 합쳐 최근 몇 통을 가져올까요?"),
            3 => ("days", "최근 며칠 동안의 메일을 가져올까요?"),
            _ => ("since", "시작 날짜를 YYYY-MM-DD로 입력하세요 (한국 시간)"),
        };
        let enter = if index == initial {
            preset.as_str()
        } else {
            "범위 다시 선택"
        };
        let mut hint = format!("Enter {enter}   Q 취소");
        loop {
            let arg = screen.line(read, &completed, prompt, &hint, "", true)?;
            if arg.is_empty() {
                if index == initial {
                    return Ok(default);
                }
                notice = "";
                break;
            }
            if let Ok(mode) = format!("{key}:{arg}").parse() {
                return Ok(mode);
            }
            hint = if key == "since" {
                "유효한 날짜를 YYYY-MM-DD 형식으로 입력하세요."
            } else {
                "1 이상의 정수를 입력하세요."
            }
            .into();
        }
    }
}

fn choose_label(
    read: &mut impl FnMut() -> io::Result<Key>,
    screen: &mut Screen<'_, impl Write>,
    completed: &[&str],
    config: &mut Config,
) -> Result<()> {
    let initial = match config.copy_label() {
        Some(DEFAULT_GMAIL_LABEL) => 0,
        Some(_) => 1,
        None => 2,
    };
    let mut notice = "";
    loop {
        let choice = match screen.pick(read, completed, &mut Page::Label, initial, notice)? {
            Choice::Focused(i) => Some(i),
            Choice::Typed(s) => s.parse::<usize>().ok().and_then(|n| n.checked_sub(1)),
        };
        let label = match choice {
            Some(0) => DEFAULT_GMAIL_LABEL.to_owned(),
            Some(1) => {
                let (mut hint, invalid) = match config.gmail_transport {
                    GmailTransport::Imap => (
                        "영문·숫자·-·_ 최대 100자 · Enter 적용 · 빈칸으로 돌아가기",
                        "1~100자의 영문·숫자·하이픈·밑줄을 쓰세요. INBOX는 예약된 이름입니다.",
                    ),
                    GmailTransport::Api => (
                        "최대 100바이트 · Enter 적용 · 빈칸으로 돌아가기",
                        "제어 문자 없이 100바이트 이내로 입력하세요.",
                    ),
                };
                loop {
                    let name =
                        screen.line(read, completed, "새 Gmail 라벨 이름", hint, "", false)?;
                    if name.is_empty() {
                        return Ok(());
                    }
                    if config.validate_label(&name).is_ok() {
                        break name;
                    }
                    hint = invalid;
                }
            }
            Some(2) => String::new(),
            Some(3) => return Ok(()),
            _ => {
                notice = "1부터 4까지의 번호를 선택하세요.";
                continue;
            }
        };
        config.gmail_label_override = Some(label);
        return Ok(());
    }
}

fn confirm_start(
    read: &mut impl FnMut() -> io::Result<Key>,
    screen: &mut Screen<'_, impl Write>,
    completed: &[&str],
    counts: &[(&str, usize)],
    config: &mut Config,
    repeated: bool,
    mut notice: &str,
) -> Result<bool> {
    loop {
        let label = config.copy_label().unwrap_or("");
        match screen.pick(
            read,
            completed,
            &mut Page::Review {
                counts,
                label,
                repeated,
            },
            1,
            notice,
        )? {
            Choice::Focused(0) => choose_label(read, screen, completed, config)?,
            Choice::Focused(2) => return Ok(true),
            Choice::Focused(3) => return Ok(false),
            Choice::Focused(_) => return Err(Error("onboarding-cancelled")),
            Choice::Typed(value) => match value.to_ascii_lowercase().as_str() {
                "s" | "시작" => return Ok(true),
                "r" | "다시 선택" => return Ok(false),
                "" => return Err(Error("onboarding-cancelled")),
                _ => notice = "시작하려면 ‘이 설정으로 시작’을 고르고 Enter를 누르세요.",
            },
        }
    }
}

/// The caller holds the activation lock. Only explicit confirmation may open the activation DB.
pub async fn first_start<S: Source>(
    source: &mut S,
    config: &Config,
    read: &mut impl FnMut() -> io::Result<Key>,
    out: &mut impl Write,
) -> Result<()> {
    let mut screen = Screen::new(out);
    let history = State::setup_history(&config.state_dir, config)?;
    screen.status(&[], "네이버 메일함을 확인하고 있습니다…")?;
    let names = engine::selected_folders(source, config).await?;
    let mut selected = config.clone();
    selected.folders.clone_from(&names);
    // The operator chooses individual mailboxes, including when all current ones are chosen.
    selected.smart_folders = false;
    loop {
        screen.status(&[], "네이버 메일함의 안 읽은 통수를 확인하고 있습니다…")?;
        let mut available = Vec::new();
        for name in &names {
            available.push((name.clone(), source.unread_count(name).await?));
        }
        selected.folders =
            choose_folders(read, &mut screen, config, &available, &selected.folders)?;
        let folders = format!("{}개 선택", selected.folders.len());
        selected.initial_import =
            choose_range(read, &mut screen, &folders, selected.initial_import)?;
        let range = selected.initial_import.description()?;
        let completed = [folders.as_str(), range.as_str()];
        let mut notice = "";
        loop {
            screen.status(&completed, "예상 통수를 계산하고 있습니다…")?;
            let preview = if selected.initial_import == InitialImport::NewOnly {
                engine::boundaries(source, &selected).await?
            } else {
                engine::preview_with_history(source, &selected, now(), history.as_ref()).await?
            };
            let counts: Vec<_> = preview
                .iter()
                .map(|row| (config.display_folder(&row.name), row.selected))
                .collect();
            if !confirm_start(
                read,
                &mut screen,
                &completed,
                &counts,
                &mut selected,
                history.is_some(),
                notice,
            )? {
                break;
            }
            screen.status(&completed, "선택한 범위와 최신 메일함을 확인하고 있습니다…")?;
            let state = State::for_activation(&config.state_dir, config)?;
            match engine::activate_with_preview(&state, source, &selected, now(), Some(&preview))
                .await
            {
                Err(Error("initial-preview-changed")) => {
                    notice = "메일함이 바뀌었습니다. 새 예상 통수를 확인해 주세요.";
                }
                result => return result,
            }
        }
    }
}

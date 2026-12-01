use crate::{
    config::{Config, DEFAULT_GMAIL_LABEL, GmailTransport, InitialImport},
    engine,
    error::{Error, Result},
    menu::{Choice, Page, ReviewRow, Screen, invalid_label_hint},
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
    focus: &mut usize,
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
            *focus,
            notice,
        )? {
            Choice::Back => return Err(Error("onboarding-cancelled")),
            Choice::Focused(i) => *focus = i,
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
) -> Result<Option<InitialImport>> {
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
    let mut focus = initial;
    loop {
        let index = match screen.pick(read, &completed, &mut page, focus, notice)? {
            Choice::Back | Choice::Focused(5) => return Ok(None),
            Choice::Focused(i) => i,
            Choice::Typed(value) => match value.as_str() {
                "1" => 0,
                "2" => 1,
                "3" => 2,
                "4" => 3,
                "5" => 4,
                "이전" | "뒤로" => return Ok(None),
                _ => {
                    notice = "1부터 5까지의 번호를 선택하세요.";
                    continue;
                }
            },
        };
        focus = index;
        let (key, prompt) = match index {
            0 => return Ok(Some(InitialImport::NewOnly)),
            1 => return Ok(Some(InitialImport::Unread)),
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
            let Some(arg) = screen.line(read, &completed, prompt, &hint, "", true)? else {
                notice = "";
                break;
            };
            if arg.is_empty() {
                if index == initial {
                    return Ok(Some(default));
                }
                notice = "";
                break;
            }
            if let Ok(mode) = format!("{key}:{arg}").parse() {
                return Ok(Some(mode));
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
    planned: usize,
) -> Result<()> {
    let initial = match config.copy_label() {
        Some(DEFAULT_GMAIL_LABEL) => 0,
        Some(_) => 1,
        None => 2,
    };
    let mut notice = "";
    let mut focus = initial;
    'options: loop {
        let choice =
            match screen.pick(read, completed, &mut Page::Label { planned }, focus, notice)? {
                Choice::Back => return Ok(()),
                Choice::Focused(i) => Some(i),
                Choice::Typed(s) => s.parse::<usize>().ok().and_then(|n| n.checked_sub(1)),
            };
        let label = match choice {
            Some(0) => DEFAULT_GMAIL_LABEL.to_owned(),
            Some(1) => {
                focus = 1;
                let prompt = format!("새 Gmail 라벨 이름 · 가져올 메일 {planned}통");
                let mut hint = match config.gmail_transport {
                    GmailTransport::Imap => {
                        "영문·숫자·-·_ 최대 100자 · Enter 적용 · 빈칸으로 돌아가기"
                    }
                    GmailTransport::Api => "최대 100바이트 · Enter 적용 · 빈칸으로 돌아가기",
                };
                loop {
                    let name = screen.line(read, completed, &prompt, hint, "", false)?;
                    match name {
                        None => continue 'options,
                        Some(s) if s.is_empty() => continue 'options,
                        Some(s) if config.validate_label(&s).is_ok() => break s,
                        Some(s) => hint = invalid_label_hint(config.gmail_transport, &s),
                    }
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

enum ReviewAction {
    Start,
    BackToRange,
    BackToFolders,
}

fn confirm_start(
    read: &mut impl FnMut() -> io::Result<Key>,
    screen: &mut Screen<'_, impl Write>,
    completed: &[&str],
    counts: &[ReviewRow<'_>],
    config: &mut Config,
    mut notice: &str,
) -> Result<ReviewAction> {
    loop {
        match screen.pick(
            read,
            completed,
            &mut Page::Review { counts, config },
            1,
            notice,
        )? {
            Choice::Focused(0) => choose_label(
                read,
                screen,
                completed,
                config,
                counts.iter().map(|r| r.planned).sum(),
            )?,
            Choice::Focused(2) => return Ok(ReviewAction::Start),
            Choice::Back | Choice::Focused(3) => return Ok(ReviewAction::BackToRange),
            Choice::Focused(_) => return Err(Error("onboarding-cancelled")),
            Choice::Typed(value) => match value.to_ascii_lowercase().as_str() {
                "s" | "시작" => return Ok(ReviewAction::Start),
                "r" | "다시 선택" => return Ok(ReviewAction::BackToFolders),
                "" => return Err(Error("onboarding-cancelled")),
                _ => notice = "시작하려면 ‘이 설정으로 시작’을 고르고 Enter를 누르세요.",
            },
        }
    }
}

/// The caller holds the instance lock while the operator decides whether to edit.
pub fn choose_reconfigure(
    state: &State,
    config: &Config,
    read: &mut impl FnMut() -> io::Result<Key>,
    out: &mut impl Write,
) -> Result<bool> {
    let folders = state
        .confirmed_folders()?
        .unwrap_or_else(|| config.folders.clone());
    let progress = state.queue_progress(&folders)?.to_string();
    let mut screen = Screen::new(out);
    let choice = screen.pick(
        read,
        &[],
        &mut Page::Resume {
            progress: &progress,
        },
        0,
        "",
    )?;
    screen.clear()?;
    match choice {
        Choice::Focused(0) => Ok(false),
        Choice::Focused(1) => Ok(true),
        _ => Err(Error("onboarding-cancelled")),
    }
}

pub async fn first_start<S: Source>(
    source: &mut S,
    config: &Config,
    read: &mut impl FnMut() -> io::Result<Key>,
    out: &mut impl Write,
) -> Result<()> {
    let history = State::setup_history(&config.state_dir, config)?;
    configure(source, config, history.as_ref(), read, out).await
}

/// Only the final, explicit confirmation opens a writer and replaces the saved plan.
pub async fn configure<S: Source>(
    source: &mut S,
    config: &Config,
    history: Option<&State>,
    read: &mut impl FnMut() -> io::Result<Key>,
    out: &mut impl Write,
) -> Result<()> {
    let mut screen = Screen::new(out);
    screen.status(&[], "네이버 메일함을 확인하고 있습니다…")?;
    let mut names = engine::selected_folders(source, config).await?;
    let mut selected = config.clone();
    selected.folders.clone_from(&names);
    // An explicit reset still uses receipts for the preview. Only an active edit loads old choices.
    let saved_settings = match history {
        Some(state) if state.get("active")?.as_deref() == Some("1") => Some(state),
        _ => None,
    };
    if let Some(state) = saved_settings {
        selected.sync_existing_read = state.sync_existing_read()?;
        selected.gmail_label_override = Some(state.copy_label(config)?);
        if let Some(saved) = state.get("onboarding_import")? {
            selected.initial_import =
                serde_json::from_str(&saved).map_err(|_| Error("state-corrupt"))?;
        }
        if let Some(saved) = state.confirmed_folders()? {
            for name in &saved {
                if !names.contains(name) {
                    match source.snapshot(name).await {
                        Ok(_) => names.push(name.clone()),
                        Err(Error("imap-rejected")) => (),
                        Err(e) => return Err(e),
                    }
                }
            }
            selected.folders = saved;
        }
    }
    // The operator chooses individual mailboxes, including when all current ones are chosen.
    selected.smart_folders = false;
    let mut folder_focus = 0;
    'folders: loop {
        screen.status(&[], "네이버 메일함의 안 읽은 통수를 확인하고 있습니다…")?;
        let mut available = Vec::new();
        for name in &names {
            available.push((name.clone(), source.unread_count(name).await?));
        }
        selected.folders = choose_folders(
            read,
            &mut screen,
            config,
            &available,
            &selected.folders,
            &mut folder_focus,
        )?;
        let folder_count = selected.folders.len();
        let summary = |unread: usize| format!("{folder_count}개 · 안 읽음 {unread}통");
        let mut folders = summary(
            available
                .iter()
                .filter(|(name, _)| selected.folders.contains(name))
                .map(|(_, unread)| unread)
                .sum(),
        );
        'range: loop {
            let Some(mode) = choose_range(read, &mut screen, &folders, selected.initial_import)?
            else {
                continue 'folders;
            };
            selected.initial_import = mode;
            let range = mode.description()?;
            let mut notice = "";
            loop {
                screen.status(&[&folders, &range], "예상 통수를 계산하고 있습니다…")?;
                let preview = if mode == InitialImport::NewOnly {
                    engine::boundaries(source, &selected, history).await?
                } else {
                    let preview =
                        engine::preview_with_history(source, &selected, now(), history).await?;
                    folders = summary(preview.iter().map(|row| row.unread).sum());
                    preview
                };
                let counts: Vec<_> = preview
                    .iter()
                    .map(|row| ReviewRow {
                        name: config.display_folder(&row.name),
                        in_range: row.in_range,
                        planned: row.selected,
                        retries: row.retry_uids.len(),
                        completed: row.completed,
                        held: row.held,
                        discarded: row.discarded,
                        linking: row.linking,
                        continuing_outside: row.continuing_outside,
                    })
                    .collect();
                let completed = [folders.as_str(), range.as_str()];
                match confirm_start(
                    read,
                    &mut screen,
                    &completed,
                    &counts,
                    &mut selected,
                    notice,
                )? {
                    ReviewAction::BackToRange => continue 'range,
                    ReviewAction::BackToFolders => continue 'folders,
                    ReviewAction::Start => (),
                }
                let planned: usize = counts.iter().map(|row| row.planned).sum();
                screen.status(
                    &completed,
                    &format!("처리할 메일 {planned}통과 선택한 설정을 다시 확인하고 있습니다…"),
                )?;
                let state = if saved_settings.is_some() {
                    State::open(&config.state_dir, config, false)?
                } else {
                    State::for_activation(&config.state_dir, config)?
                };
                match engine::activate_with_preview(
                    &state,
                    source,
                    &selected,
                    now(),
                    Some(&preview),
                )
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
}

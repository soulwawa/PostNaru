use crate::{
    config::{Config, DEFAULT_GMAIL_LABEL, GmailTransport, InitialImport},
    engine,
    error::{Error, Result},
    gmail::Destination,
    menu::{Choice, PREVIEW_REFRESH, Page, ResumeOverview, ReviewRow, Screen, invalid_label_hint},
    now,
    source::Source,
    state::State,
    trash::{self, Policy, PreviewProgress},
};
use console::Key;
use std::{
    cell::Cell,
    collections::BTreeSet,
    io::{self, Write},
};
use tokio::time::{self, Instant, MissedTickBehavior};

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

fn trash_choice(
    read: &mut impl FnMut() -> io::Result<Key>,
    screen: &mut Screen<'_, impl Write>,
    completed: &[&str],
    title: &str,
    description: &str,
    options: &[&str],
    initial: usize,
) -> Result<Option<usize>> {
    let mut notice = "";
    loop {
        match screen.pick(
            read,
            completed,
            &mut Page::TrashOptions {
                title,
                description,
                options,
            },
            initial,
            notice,
        )? {
            Choice::Back => return Ok(None),
            Choice::Focused(i) => return Ok(Some(i)),
            Choice::Typed(text) => {
                if let Some(i) = text
                    .parse::<usize>()
                    .ok()
                    .and_then(|i| i.checked_sub(1))
                    .filter(|i| *i < options.len())
                {
                    return Ok(Some(i));
                }
                notice = "목록에 있는 번호를 선택하세요.";
            }
        }
    }
}

async fn choose_trash<S: Source, D: Destination>(
    source: &mut S,
    dest: &mut D,
    selected: &mut Config,
    history: Option<&State>,
    read: &mut impl FnMut() -> io::Result<Key>,
    screen: &mut Screen<'_, impl Write>,
    completed: &[&str],
) -> Result<()> {
    const FUTURE_ONLY: &str = "앞으로 휴지통으로 옮길 메일만";
    let mut draft = selected.clone();
    draft.trash.approved = None;
    let labels = Policy::ALL.map(Policy::label);
    loop {
        let initial = Policy::ALL
            .iter()
            .position(|p| *p == draft.trash.policy)
            .unwrap_or(0);
        let Some(i) = trash_choice(
            read,
            screen,
            completed,
            "Gmail 휴지통으로 옮긴 메일",
            "네이버 원본을 어떻게 처리할까요? 마지막에 ‘이 설정으로 시작’을 누르면 선택이 저장됩니다.",
            &labels,
            initial,
        )?
        else {
            return Ok(());
        };
        draft.trash.policy = Policy::ALL[i];
        if draft.trash.policy == Policy::Keep {
            break;
        }
        let mut hint = if draft.trash.policy == Policy::Move {
            "네이버 원본을 휴지통으로 옮깁니다. 이후에는 네이버의 휴지통 보관 기간이 적용됩니다."
                .to_owned()
        } else {
            "원본은 네이버의 원래 메일함에 둡니다.".to_owned()
        };
        loop {
            match trash_choice(
                read,
                screen,
                completed,
                "Gmail 휴지통 적용 범위",
                &hint,
                &[FUTURE_ONLY, "기존 휴지통 메일도 미리보기"],
                0,
            )? {
                None => break,
                Some(0) => {
                    selected.trash = draft.trash;
                    return Ok(());
                }
                _ => (),
            }
            let started = Instant::now();
            let latest = Cell::new((PreviewProgress::START, started));
            let result = {
                let scan = trash::preview(source, dest, &draft, history, |progress| {
                    latest.set((progress, Instant::now()));
                });
                tokio::pin!(scan);
                let mut tick = time::interval(PREVIEW_REFRESH);
                tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
                loop {
                    tokio::select! {
                        biased;
                        result = &mut scan => break result,
                        _ = tick.tick() => {
                            let (progress, since) = latest.get();
                            screen.preview_progress(completed, progress, started.elapsed(), since.elapsed())?;
                        }
                    }
                }
            };
            let (last, _) = latest.get();
            let targets = match result {
                Ok(targets) => targets,
                Err(e) if !e.fatal() => {
                    let count = last
                        .counts
                        .map(|(done, total)| format!(" · {done}/{total}통 대조 완료"))
                        .unwrap_or_default();
                    hint = format!(
                        "{} 중 미리보기 중단{count}. {}",
                        last.task,
                        e.progress_message()
                    );
                    continue;
                }
                Err(e) => return Err(e),
            };
            let n = targets.len();
            let title = format!("기존 메일 변경 예상 · {n}통");
            let checked = last.counts.map_or(0, |(done, _)| done);
            let action = if draft.trash.policy == Policy::Move {
                "휴지통으로 옮깁니다"
            } else {
                "읽음으로 표시합니다"
            };
            let description = if n == 0 {
                format!("{checked}통을 대조했습니다. 선택한 조건으로 바뀔 네이버 메일이 없습니다.")
            } else {
                format!("{checked}통을 대조했습니다. 시작을 확정하면 네이버 원본 {n}통을 {action}.")
            };
            if n == 0 {
                if trash_choice(
                    read,
                    screen,
                    completed,
                    &title,
                    &description,
                    &[FUTURE_ONLY, "범위 다시 선택"],
                    0,
                )? == Some(0)
                {
                    selected.trash = draft.trash;
                    return Ok(());
                }
                continue;
            }
            let apply = format!("기존 {n}통에도 적용");
            match trash_choice(
                read,
                screen,
                completed,
                &title,
                &description,
                &[FUTURE_ONLY, &apply],
                0,
            )? {
                Some(1) => draft.trash.approved = Some(targets),
                Some(0) => (),
                _ => continue,
            }
            selected.trash = draft.trash;
            return Ok(());
        }
    }
    selected.trash = draft.trash;
    Ok(())
}

enum ReviewAction {
    Start,
    BackToRange,
    BackToFolders,
    Trash,
}

fn confirm_start(
    read: &mut impl FnMut() -> io::Result<Key>,
    screen: &mut Screen<'_, impl Write>,
    completed: &[&str],
    counts: &[ReviewRow<'_>],
    config: &mut Config,
    dropped: usize,
    mut notice: &str,
) -> Result<ReviewAction> {
    loop {
        let warning = if dropped > 0 {
            format!(
                "시작하면 새 범위에서 빠진 기존 대기 메일 {dropped}통은 가져오지 않습니다. {notice}"
            )
        } else {
            notice.to_owned()
        };
        match screen.pick(
            read,
            completed,
            &mut Page::Review { counts, config },
            1,
            warning.trim_end(),
        )? {
            Choice::Focused(0) => choose_label(
                read,
                screen,
                completed,
                config,
                counts.iter().map(|r| r.planned).sum(),
            )?,
            Choice::Focused(2) => return Ok(ReviewAction::Start),
            Choice::Focused(4) => return Ok(ReviewAction::Trash),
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
    let confirmed = state.confirmed_folders()?;
    let auto = confirmed.is_none()
        && config.smart_folders
        && state.get("smart_folders")?.as_deref() == Some("1");
    let folders = match confirmed {
        Some(names) => names,
        None => engine::known_folders(state, config)?,
    };
    let range = match state.saved_import()? {
        Some(InitialImport::Unread) => "설정 당시 안 읽은 메일".into(),
        Some(range) => range.description()?,
        None => "저장된 기록 없음".into(),
    };
    let label = state.copy_label(config)?;
    let saved = ResumeOverview {
        folders: folders
            .iter()
            .map(|name| config.display_folder(name).into())
            .collect(),
        auto_folders: auto,
        range,
        label: (!label.is_empty()).then_some(label),
        existing_read: (config.gmail_transport == GmailTransport::Imap)
            .then(|| state.sync_existing_read())
            .transpose()?,
        trash: Policy::saved_choice(state)?,
        history: state.queue_history(&folders)?,
    };
    let mut screen = Screen::new(out);
    let choice = screen.pick(read, &[], &mut Page::Resume(&saved), 0, "")?;
    screen.clear()?;
    match choice {
        Choice::Focused(0) => Ok(false),
        Choice::Focused(1) => Ok(true),
        _ => Err(Error("onboarding-cancelled")),
    }
}

pub async fn first_start<S: Source, D: Destination>(
    source: &mut S,
    dest: &mut D,
    config: &Config,
    read: &mut impl FnMut() -> io::Result<Key>,
    out: &mut impl Write,
) -> Result<()> {
    let history = State::setup_history(&config.state_dir, config)?;
    configure(source, dest, config, history.as_ref(), read, out).await
}

/// Only the final, explicit confirmation opens a writer and replaces the saved plan.
pub async fn configure<S: Source, D: Destination>(
    source: &mut S,
    dest: &mut D,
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
        selected.trash.policy = Policy::saved(state)?;
        selected.sync_existing_read = state.sync_existing_read()?;
        selected.gmail_label_override = Some(state.copy_label(config)?);
        if let Some(saved) = state.saved_import()? {
            selected.initial_import = saved;
        }
        if let Some(saved) = state.confirmed_folders()? {
            for name in &saved {
                if !names.contains(name) {
                    match source.incoming_snapshot(name).await {
                        Ok(_) => names.push(name.clone()),
                        // A former selection may have disappeared or become a special folder.
                        // Keep the editor usable without accepting it as a receiving folder.
                        Err(Error(
                            "imap-rejected"
                            | "naver-folder-unavailable"
                            | "naver-folder-not-receiving",
                        )) => (),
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
            selected.trash.approved = None;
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
                        planned: row
                            .selected
                            .saturating_sub(selected.trash.redirected_from_import(&row.name)),
                        retries: row.retry_uids.len(),
                        completed: row.completed,
                        held: row.held,
                        discarded: row.discarded,
                        linking: row.linking,
                        queued: row.queued,
                        continuing_outside: row.continuing_outside,
                    })
                    .collect();
                let completed = [folders.as_str(), range.as_str()];
                let pending = history.map_or(Ok(0), |state| state.pending_count(None))?;
                let retained = preview.iter().map(|row| row.queued).sum();
                match confirm_start(
                    read,
                    &mut screen,
                    &completed,
                    &counts,
                    &mut selected,
                    pending.saturating_sub(retained),
                    notice,
                )? {
                    ReviewAction::BackToRange => continue 'range,
                    ReviewAction::BackToFolders => continue 'folders,
                    ReviewAction::Start => (),
                    ReviewAction::Trash => {
                        choose_trash(
                            source,
                            dest,
                            &mut selected,
                            history,
                            read,
                            &mut screen,
                            &completed,
                        )
                        .await?;
                        notice = "";
                        continue;
                    }
                }
                let planned = counts.iter().map(|row| row.planned).sum::<usize>()
                    + selected.trash.approved_count();
                screen.status(
                    &completed,
                    &format!("처리할 메일 {planned}통과 선택한 설정을 다시 확인하고 있습니다…"),
                )?;
                let baseline = if selected.trash.policy == Policy::Keep {
                    Default::default()
                } else {
                    dest.trash_ids(None).await?
                };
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
                    &baseline,
                )
                .await
                {
                    Err(Error("initial-preview-changed")) => {
                        selected.trash.approved = None;
                        notice = "메일함이 바뀌었습니다. 통수가 같아도 대상 메일이 달라질 수 있습니다. 다시 확인해 주세요.";
                    }
                    Err(Error("trash-preview-changed")) => {
                        selected.trash.approved = None;
                        notice =
                            "휴지통 대상이 바뀌었습니다. 기존 메일에 적용하려면 다시 미리보세요.";
                    }
                    result => return result,
                }
            }
        }
    }
}

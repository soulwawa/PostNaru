use crate::{
    config::{Config, InitialImport},
    engine,
    error::{Error, Result},
    menu::{self, Choice},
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
    out: &mut impl Write,
    config: &Config,
    available: &[(String, usize)],
    selected: &[String],
) -> Result<Vec<String>> {
    let labels: Vec<_> = available
        .iter()
        .map(|(name, unread)| format!("{} · 안 읽음 {unread}통", config.display_folder(name)))
        .collect();
    let mut checks: Vec<_> = available
        .iter()
        .map(|(name, _)| selected.contains(name))
        .collect();
    writeln!(out, "\n연동할 네이버 메일함")?;
    writeln!(
        out,
        "↑↓ 이동 · ← 해제 · → 선택 · Space 전환 · Enter 다음 · Q 취소"
    )?;
    loop {
        match menu::pick(read, out, &labels, 0, Some(&mut checks))? {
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
                    writeln!(
                        out,
                        "목록에 있는 번호를 입력하세요. 여러 개는 1,3처럼 입력합니다."
                    )?;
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
    out: &mut impl Write,
    default: InitialImport,
) -> Result<InitialImport> {
    let initial = match default {
        InitialImport::NewOnly => 0,
        InitialImport::Unread => 1,
        InitialImport::Count(_) => 2,
        InitialImport::Days(_) => 3,
        InitialImport::Since(_) => 4,
    };
    let labels = [
        "1. 새 메일부터",
        "2. 현재 안 읽은 메일 전부",
        "3. 최근 N통",
        "4. 최근 N일",
        "5. 지정 날짜부터",
    ];
    loop {
        writeln!(
            out,
            "\n처음 가져올 범위 (기본값 {})",
            default.description()?
        )?;
        writeln!(out, "↑↓ 이동 · Enter 선택 · Q 취소")?;
        let index = match menu::pick(read, out, &labels, initial, None)? {
            Choice::Focused(i) => i,
            Choice::Typed(value) => match value.as_str() {
                "1" => 0,
                "2" => 1,
                "3" => 2,
                "4" => 3,
                "5" => 4,
                _ => {
                    writeln!(out, "1부터 5까지의 번호를 선택하세요.")?;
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
            default.description()?
        } else {
            "범위 다시 선택".into()
        };
        loop {
            let arg = menu::line(read, out, &format!("{prompt} (Enter {enter} · Q 취소)"), "")?;
            if arg.is_empty() {
                if index == initial {
                    return Ok(default);
                }
                break;
            }
            if let Ok(mode) = format!("{key}:{arg}").parse() {
                return Ok(mode);
            }
            writeln!(
                out,
                "통수와 일수는 1 이상의 정수, 날짜는 유효한 YYYY-MM-DD 형식으로 입력하세요."
            )?;
        }
    }
}

fn confirm_start(read: &mut impl FnMut() -> io::Result<Key>, out: &mut impl Write) -> Result<bool> {
    let actions = ["취소", "이 설정으로 시작", "다시 선택"];
    writeln!(
        out,
        "↑↓ 또는 ←→ 이동 · Enter 결정 · S 시작 · R 다시 선택 · Q 취소"
    )?;
    loop {
        match menu::pick(read, out, &actions, 0, None)? {
            Choice::Focused(1) => return Ok(true),
            Choice::Focused(2) => return Ok(false),
            Choice::Focused(_) => return Err(Error("onboarding-cancelled")),
            Choice::Typed(value) => match value.to_ascii_lowercase().as_str() {
                "s" | "시작" => return Ok(true),
                "r" | "다시 선택" => return Ok(false),
                "" => return Err(Error("onboarding-cancelled")),
                _ => writeln!(
                    out,
                    "시작하려면 ‘이 설정으로 시작’을 고르고 Enter를 누르세요."
                )?,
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
    let names = engine::selected_folders(source, config).await?;
    let mut selected = config.clone();
    selected.folders.clone_from(&names);
    // The operator chooses individual mailboxes, including when all current ones are chosen.
    selected.smart_folders = false;
    loop {
        writeln!(out, "네이버 메일함의 안 읽은 통수를 확인하고 있습니다.")?;
        out.flush()?;
        let mut available = Vec::new();
        for name in &names {
            available.push((name.clone(), source.unread_count(name).await?));
        }
        selected.folders = choose_folders(read, out, config, &available, &selected.folders)?;
        selected.initial_import = choose_range(read, out, selected.initial_import)?;
        loop {
            writeln!(out, "선택한 메일함의 예상 통수를 계산하고 있습니다.")?;
            out.flush()?;
            let preview = if selected.initial_import == InitialImport::NewOnly {
                engine::boundaries(source, &selected).await?
            } else {
                engine::preview(source, &selected, now()).await?
            };
            writeln!(
                out,
                "\n최초 가져오기 미리보기 · {}",
                selected.initial_import.description()?
            )?;
            for row in &preview {
                writeln!(
                    out,
                    "  {} · {}통",
                    config.display_folder(&row.name),
                    row.selected
                )?;
            }
            let total: usize = preview.iter().map(|r| r.selected).sum();
            writeln!(out, "처음 가져올 메일 합계 {total}통")?;
            writeln!(
                out,
                "시작하면 선택한 메일함에 새로 도착하는 메일도 계속 받습니다."
            )?;
            if !confirm_start(read, out)? {
                break;
            }
            writeln!(out, "현재 메일함에서 시작 범위를 다시 확인하고 있습니다.")?;
            out.flush()?;
            let state = State::for_activation(&config.state_dir, config)?;
            match engine::activate_with_preview(&state, source, &selected, now(), Some(&preview))
                .await
            {
                Err(Error("initial-preview-changed")) => {
                    writeln!(
                        out,
                        "확인하는 동안 메일함이 바뀌었습니다. 새 예상 통수를 확인해 주세요."
                    )?;
                }
                result => return result,
            }
        }
    }
}

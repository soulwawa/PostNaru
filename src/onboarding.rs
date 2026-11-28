use crate::{
    config::{Config, InitialImport},
    engine,
    error::{Error, Result},
    now,
    source::Source,
    state::State,
};
use std::{
    collections::BTreeSet,
    io::{BufRead, Write},
};

fn answer(input: &mut impl BufRead, out: &mut impl Write, prompt: &str) -> Result<String> {
    write!(out, "{prompt} > ")?;
    out.flush()?;
    let mut line = String::new();
    if input.read_line(&mut line)? == 0 {
        return Err(Error("onboarding-cancelled"));
    }
    let value = line.trim();
    if value.eq_ignore_ascii_case("q") || value == "취소" {
        return Err(Error("onboarding-cancelled"));
    }
    Ok(value.to_owned())
}

fn choose_folders(
    input: &mut impl BufRead,
    out: &mut impl Write,
    config: &Config,
    available: &[(String, usize)],
    selected: &[String],
) -> Result<Vec<String>> {
    writeln!(out, "\n연동할 네이버 메일함")?;
    for (i, (name, unread)) in available.iter().enumerate() {
        let mark = if selected.contains(name) { "x" } else { " " };
        writeln!(
            out,
            "  {}. [{mark}] {} · 안 읽음 {unread}통",
            i + 1,
            config.display_folder(name),
        )?;
    }
    loop {
        let value = answer(
            input,
            out,
            "메일함 번호를 입력하세요 (예 1,3 · 전체 · Enter 표시된 선택 · Q 취소)",
        )?;
        if value.is_empty() {
            return Ok(selected.to_vec());
        }
        if value == "전체" {
            return Ok(available.iter().map(|(name, _)| name.clone()).collect());
        }
        let numbers: Option<BTreeSet<usize>> = value
            .split(',')
            .map(|part| {
                part.trim()
                    .parse()
                    .ok()
                    .filter(|i| (1..=available.len()).contains(i))
            })
            .collect();
        if let Some(numbers) = numbers {
            return Ok(available
                .iter()
                .enumerate()
                .filter(|(i, _)| numbers.contains(&(i + 1)))
                .map(|(_, (name, _))| name.clone())
                .collect());
        }
        writeln!(
            out,
            "목록에 있는 번호를 입력하세요. 여러 개는 1,3처럼 입력합니다."
        )?;
    }
}

fn choose_range(
    input: &mut impl BufRead,
    out: &mut impl Write,
    default: InitialImport,
) -> Result<InitialImport> {
    loop {
        writeln!(
            out,
            "\n처음 가져올 범위\n  1. 새 메일부터\n  2. 현재 안 읽은 메일 전부\n  3. 최근 N통\n  4. 최근 N일\n  5. 지정 날짜부터"
        )?;
        let value = answer(
            input,
            out,
            &format!("범위 번호 (Enter {} · Q 취소)", default.description()?),
        )?;
        let (key, prompt) = match value.as_str() {
            "" => return Ok(default),
            "1" => return Ok(InitialImport::NewOnly),
            "2" => return Ok(InitialImport::Unread),
            "3" => ("count", "선택한 메일함을 합쳐 최근 몇 통을 가져올까요?"),
            "4" => ("days", "최근 며칠 동안의 메일을 가져올까요?"),
            "5" => ("since", "시작 날짜를 YYYY-MM-DD로 입력하세요 (한국 시간)"),
            _ => {
                writeln!(out, "1부터 5까지의 번호를 선택하세요.")?;
                continue;
            }
        };
        loop {
            let arg = answer(
                input,
                out,
                &format!("{prompt} (Enter 범위 다시 선택 · Q 취소)"),
            )?;
            if arg.is_empty() {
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

fn confirm_start(input: &mut impl BufRead, out: &mut impl Write) -> Result<bool> {
    loop {
        let value = answer(
            input,
            out,
            "[S] 이 설정으로 시작 · [R] 다시 선택 · [Enter/Q] 취소",
        )?;
        match value.to_ascii_lowercase().as_str() {
            "s" | "시작" => return Ok(true),
            "r" | "다시 선택" => return Ok(false),
            "" => return Err(Error("onboarding-cancelled")),
            _ => writeln!(out, "시작하려면 S 또는 시작을 입력하고 Enter를 누르세요.")?,
        }
    }
}

/// The caller holds the activation lock. Only explicit confirmation may open the activation DB.
pub async fn first_start<S: Source>(
    source: &mut S,
    config: &Config,
    input: &mut impl BufRead,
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
        selected.folders = choose_folders(input, out, config, &available, &selected.folders)?;
        selected.initial_import = choose_range(input, out, selected.initial_import)?;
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
            if !confirm_start(input, out)? {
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

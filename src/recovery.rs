//! Explicit single-message recovery. The wizard never writes to either mailbox.
//! The next sync reuses the existing intent, reconciliation and label paths.
use crate::{
    config::{Config, GmailTransport},
    engine,
    error::{Error, Result, exclusion_reason},
    hash,
    skipped::{screen_text, subject},
    source::{Mail, Source},
    state::{Job, State},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use rusqlite::params;
use std::io::{BufRead, Write};

pub(crate) fn file_candidate(code: &str) -> bool {
    matches!(
        code,
        "ambiguous-arrival" | "reserved-header-present" | "non-crlf-mime"
    )
}

// A reserved operation header or malformed MIME must never become a tracking
// header. Keep the entire source byte-for-byte inside an inert attachment.
pub(crate) fn envelope(operation: &str, mail: &Mail, max: usize) -> Result<Vec<u8>> {
    let id = uuid::Uuid::parse_str(operation).map_err(|_| Error("state-corrupt"))?;
    let date = chrono::DateTime::from_timestamp(mail.internal_date, 0)
        .ok_or(Error("imap-missing-date"))?
        .to_rfc2822();
    let title = STANDARD.encode("[PostNaru] 네이버 메일 원문 복구");
    let mut out = format!(
        "From: PostNaru <recovery@postnaru.invalid>\r\nDate: {date}\r\n\
         Message-ID: <{id}@postnaru.invalid>\r\nSubject: =?UTF-8?B?{title}?=\r\n\
         MIME-Version: 1.0\r\nContent-Type: application/octet-stream; name=\"original.eml\"\r\n\
         Content-Disposition: attachment; filename=\"original.eml\"\r\n\
         Content-Transfer-Encoding: base64\r\n\r\n"
    )
    .into_bytes();
    let bytes = mail.raw.len().div_ceil(3) * 4 + mail.raw.len().div_ceil(57) * 2;
    if out.len() + bytes > max {
        return Err(Error("recovery-file-too-large"));
    }
    out.reserve(bytes);
    let mut line = [0; 76];
    for chunk in mail.raw.chunks(57) {
        let n = STANDARD
            .encode_slice(chunk, &mut line)
            .map_err(|_| Error("state-corrupt"))?;
        out.extend_from_slice(&line[..n]);
        out.extend_from_slice(b"\r\n");
    }
    Ok(out)
}

pub(crate) fn file_key(job: &Job) -> String {
    format!("recovery-file:{}", job.operation)
}

/// The database always retains Naver's original hash for UID reuse checks.
/// Only the Gmail comparison uses the hash of the approved envelope.
pub(crate) fn destination_job(state: &State, job: &Job) -> Result<Job> {
    let mut target = job.clone();
    if let Some(digest) = state.get(&file_key(job))? {
        target.digest = digest;
    }
    Ok(target)
}

fn prompt(input: &mut impl BufRead, out: &mut impl Write, hint: &str) -> Result<String> {
    write!(out, "{hint}  › ")?;
    out.flush()?;
    let mut line = String::new();
    input.read_line(&mut line)?;
    Ok(line.trim().to_owned())
}

fn received_at(seconds: i64) -> Option<String> {
    let zone = chrono::FixedOffset::east_opt(9 * 3600)?;
    let date = chrono::DateTime::from_timestamp(seconds, 0)?.with_timezone(&zone);
    Some(date.format("%Y-%m-%d %H:%M:%S").to_string())
}

pub async fn choose(
    state: &State,
    config: &Config,
    source: &mut impl Source,
    input: &mut impl BufRead,
    out: &mut impl Write,
) -> Result<()> {
    if config.gmail_transport != GmailTransport::Imap {
        return Err(Error("recovery-imap-only"));
    }
    let (folders, _) = engine::active_folders(state, source, config).await?;
    let jobs = state.jobs(
        "gmail_id IS NULL AND stage IN ('in_flight','marker_only','held')
         AND EXISTS (SELECT 1 FROM folders f WHERE f.name=copies.folder AND f.epoch=copies.epoch AND NOT f.blocked)",
        i64::MAX,
    )?;
    let mut choices = Vec::new();
    for job in jobs.into_iter().filter(|j| folders.contains(&j.folder)) {
        let code: String = state.db.query_row(
            "SELECT coalesce(error,'') FROM copies WHERE id=?",
            [job.id],
            |r| r.get(0),
        )?;
        let file = state.get(&file_key(&job))?.is_some();
        let reason = if job.stage == "held" {
            if !file_candidate(&code) {
                continue;
            }
            exclusion_reason(Some(&code))
        } else {
            if job.digest.is_empty() || job.internal_date.is_none() {
                continue;
            }
            "Gmail 도착 여부 미확인"
        };
        let attachment = file || job.stage == "held";
        choices.push((job, attachment, reason));
    }
    if choices.is_empty() {
        writeln!(out, "현재 선택한 메일함에 복구할 수 있는 메일이 없습니다.")?;
        return Ok(());
    }
    writeln!(
        out,
        "\n  PostNaru   메일 한 통 복구\n  ──────────────────────────────────────────────\n  받은 시각은 한국 시간입니다.\n"
    )?;
    for (i, (job, _, reason)) in choices.iter().enumerate() {
        let folder = screen_text(config.display_folder(&job.folder));
        let date = job.internal_date.and_then(received_at);
        writeln!(
            out,
            "  {}. {folder} · {}\n     {reason}",
            i + 1,
            date.as_deref().unwrap_or("받은 시각 확인 필요")
        )?;
    }
    let number = prompt(
        input,
        out,
        "\n제목을 확인할 메일 번호를 입력하세요. Enter 취소",
    )?;
    if number.is_empty() {
        return Ok(());
    }
    let (job, file, _) = number
        .parse::<usize>()
        .ok()
        .and_then(|n| n.checked_sub(1))
        .and_then(|i| choices.get(i))
        .ok_or(Error("recovery-invalid-choice"))?;
    let folder = state.folder(&job.folder)?.ok_or(Error("state-corrupt"))?;
    let snapshot = source.incoming_snapshot(&job.folder).await?;
    if snapshot.next_uid <= job.uid
        || crate::uidnext::verify(state, source, &folder, snapshot)
            .await?
            .is_some()
    {
        return Err(Error("uidnext-regressed"));
    }
    let mail = source
        .fetch(&job.folder, job.epoch, job.uid)
        .await?
        .ok_or(Error("source-missing"))?;
    let digest = hash(&mail.raw);
    if (!job.digest.is_empty() && job.digest != digest)
        || job
            .internal_date
            .is_some_and(|date| date != mail.internal_date)
    {
        return Err(Error("source-content-changed"));
    }
    let name = subject(&mail.raw).unwrap_or_else(|| "(제목을 확인할 수 없음)".into());
    let date = received_at(mail.internal_date).ok_or(Error("imap-missing-date"))?;
    writeln!(
        out,
        "\n  제목       {name}\n  받은 시각  {date} (한국 시간)\n"
    )?;
    let attachment = if *file {
        let file_hash = hash(&envelope(&job.operation, &mail, config.max_message_bytes)?);
        if state
            .get(&file_key(job))?
            .is_some_and(|saved| saved != file_hash)
        {
            return Err(Error("source-content-changed"));
        }
        if job.digest.is_empty() {
            writeln!(
                out,
                "이전 기록에 원문 정보가 없습니다. 지금 표시된 네이버 메일을 확인하세요."
            )?;
        }
        writeln!(
            out,
            "원문을 original.eml로 첨부해 Gmail에 저장합니다.\n이 복구 메일을 읽거나 휴지통으로 옮겨도 네이버 원본은 바뀌지 않습니다."
        )?;
        Some(file_hash)
    } else {
        writeln!(
            out,
            "Gmail에서 같은 메일을 찾으면 기존 메일을 연결합니다.\n찾지 못한 경우에만 한 번 다시 보냅니다. 검색에서 누락된 메일은 중복될 수 있습니다."
        )?;
        None
    };
    writeln!(out, "선택한 한 통만 다음 연동에서 처리합니다.")?;
    if prompt(input, out, "진행하려면 ‘복구’를 입력하세요. Enter 취소")? != "복구"
    {
        writeln!(out, "복구를 취소했습니다.")?;
        return Ok(());
    }
    let tx = state.db.unchecked_transaction()?;
    let n = tx.execute(
        "UPDATE copies SET stage='retry_requested',digest=?,internal_date=?,initial_seen=CASE WHEN stage='held' THEN ? ELSE initial_seen END,attempts=0,retry_at=0,error=NULL
         WHERE id=? AND operation=? AND stage=? AND gmail_id IS NULL AND digest=? AND internal_date IS ?",
        params![digest,mail.internal_date,mail.seen,job.id,job.operation,job.stage,job.digest,job.internal_date],
    )?;
    if n != 1 {
        return Err(Error("initial-preview-changed"));
    }
    if let Some(file_hash) = attachment {
        state.set(&file_key(job), &file_hash)?;
    }
    tx.commit()?;
    writeln!(
        out,
        "복구할 메일 한 통을 저장했습니다. ./scripts/start.sh에서 ‘이어서 시작’을 선택하세요."
    )?;
    Ok(())
}

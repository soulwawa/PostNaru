use crate::{
    config::{Config, GmailTransport},
    engine,
    error::Result,
    gmail::MAX_TRACE_BYTES,
    gmail_imap::GmailImap,
    hash,
    source::{Mail, Naver, Source},
    state::{Job, State},
};
use mailparse::MailHeaderMap;

/// Private to the interactive terminal. Never serialize these values into status or logs.
#[derive(Clone, Default)]
pub(crate) struct MailDetail {
    pub subject: Option<String>,
    pub gmail: Option<&'static str>,
    pub naver: Option<String>,
}

pub(crate) fn screen_text(value: &str) -> String {
    let plain = console::strip_ansi_codes(value);
    let mut chars = plain
        .chars()
        .map(|ch| {
            if ch.is_control() || matches!(ch, '\u{061c}' | '\u{200e}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}') {
                ' '
            } else {
                ch
            }
        });
    let mut text: String = chars.by_ref().take(512).collect();
    if chars.next().is_some() {
        text.push('…');
    }
    text.trim().to_owned()
}

pub(crate) fn subject(raw: &[u8]) -> Option<String> {
    // A malformed message must not make the terminal parse a whole attachment as headers.
    let prefix = &raw[..raw.len().min(MAX_TRACE_BYTES)];
    let end = prefix
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|i| i + 4)
        .into_iter()
        .chain(prefix.windows(2).position(|w| w == b"\n\n").map(|i| i + 2))
        .min()?;
    let (headers, _) = mailparse::parse_headers(&prefix[..end]).ok()?;
    match headers.get_all_headers("Subject").as_slice() {
        [] => Some("(제목 없음)".into()),
        [header] => {
            let text = screen_text(&header.get_value());
            Some(if text.is_empty() {
                "(제목 없음)".into()
            } else {
                text
            })
        }
        _ => None,
    }
}

async fn naver_mail<S: Source>(source: &mut S, job: &Job, name: &str) -> Option<(String, Mail)> {
    let date = job.internal_date?;
    let matches = |mail: &Mail| mail.internal_date == date && hash(&mail.raw) == job.digest;
    if job.digest.is_empty() {
        return None;
    }
    if let Ok(Some(mail)) = source.fetch(&job.folder, job.epoch, job.uid).await
        && matches(&mail)
    {
        return Some((screen_text(name), mail));
    }
    source
        .trashed_receipt(job.uid, &job.digest, date)
        .await
        .ok()
        .flatten()
        .filter(matches)
        .map(|mail| ("휴지통".to_owned(), mail))
}

pub(crate) async fn load(config: &Config, token: String, index: usize) -> Result<MailDetail> {
    let mut source = Naver::new(config)?;
    let job = {
        let state = State::open(&config.state_dir, config, true)?;
        let (folders, _) = engine::active_folders(&state, &mut source, config).await?;
        state.skip_notice_job(&folders, &token, index)?
    };
    let Some(job) = job else {
        return Ok(MailDetail::default());
    };
    let original = naver_mail(&mut source, &job, config.display_folder(&job.folder)).await;
    let raw = original.as_ref().map(|(_, mail)| mail.raw.as_slice());
    let mut detail = MailDetail {
        subject: raw.and_then(subject),
        naver: original.as_ref().map(|(name, _)| name.clone()),
        gmail: None,
    };
    if config.gmail_transport == GmailTransport::Imap
        && let Ok(gmail) = GmailImap::new(config)
        && let Ok(Some((folder, message))) =
            gmail.notice_message(raw, job.gmail_id.as_deref()).await
    {
        detail.gmail = Some(folder);
        if detail.subject.is_none() {
            detail.subject = subject(&message);
        }
    }
    Ok(detail)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mail_subject_is_decoded_for_the_terminal_and_never_taken_from_the_body() {
        let shipping =
            "Subject: =?UTF-8?Q?=EB=B0=B0=EC=86=A1?=\r\n =?UTF-8?B?IOyViOuCtA==?=\r\n\r\n";
        assert_eq!(subject(shipping.as_bytes()).as_deref(), Some("배송 안내"));
        assert_eq!(
            subject(b"From: shop@example.invalid\r\n\r\nSubject: body").as_deref(),
            Some("(제목 없음)")
        );
        assert_eq!(subject(b"Subject: A\r\nSubject: B\r\n\r\n"), None);
        let control = screen_text("\x1b[31m배송\x1b[0m\n안내\u{202e}");
        assert_eq!(control, "배송 안내");
        assert!(screen_text(&"가".repeat(2000)).ends_with('…'));
    }
}

use crate::{
    config::{Config, app_password, valid_imap_label},
    error::{Error, Result},
    gmail::{
        Destination, MAX_TRACE_BYTES, Message, OriginalLocation, has_operation,
        original_message_id, owned,
    },
    hash,
    source::{Mail, advertises, checked_command, connect, imap_error, search_uids, timed},
    state::Job,
};
use async_imap::{
    Session,
    imap_proto::{AttributeValue, MailboxDatum, MessageSection, Response, SectionPath},
    types::NameAttribute,
};
use chrono::{DateTime, Datelike, Utc};
use std::{
    collections::{HashMap, HashSet},
    fmt::Debug,
};
use tokio::io::{AsyncRead, AsyncWrite};

type GmailSession = Session<tokio_native_tls::TlsStream<tokio::net::TcpStream>>;

// Balanced binary OR keeps even 64 full-width IDs below 2.5 KiB per command.
const FLAG_BATCH: usize = 64;

pub struct GmailImap {
    session: Option<Box<GmailSession>>,
    account: String,
    password: String,
    label: Option<String>,
    max_bytes: usize,
}

impl GmailImap {
    pub fn new(config: &Config) -> Result<Self> {
        config.validate()?;
        let value = app_password(
            config.gmail_password_file.as_deref(),
            "GMAIL_APP_PASSWORD",
            "gmail-app-password-missing",
        )?;
        let password = value.replace([' ', '\u{00a0}', '\u{202f}'], "");
        if password.len() != 16 || !password.bytes().all(|c| c.is_ascii_alphanumeric()) {
            return Err(Error("gmail-app-password-invalid"));
        }
        Ok(Self {
            session: None,
            account: config.gmail_account.clone(),
            password,
            label: config.copy_label().map(str::to_owned),
            max_bytes: config.max_message_bytes + 128,
        })
    }

    fn read_limit(&self) -> usize {
        self.max_bytes + MAX_TRACE_BYTES
    }

    /// A monitor lookup may inspect any mailbox, but cannot reserve, label or import a message.
    pub(crate) async fn notice_message(
        &self,
        source: Option<&[u8]>,
        reserved_id: Option<&str>,
    ) -> Result<Option<(&'static str, Vec<u8>)>> {
        let item = if let Some(id) = reserved_id {
            timed(async { lookup(&mut self.connect().await?, id, true, self.read_limit()).await })
                .await?
        } else if let Some(raw) = source
            && let Some(id) = original_message_id(raw)
        {
            timed(async { original_item(&mut self.connect().await?, raw, id, None).await }).await?
        } else {
            None
        };
        Ok(item.and_then(|item| {
            if item.message.deleted
                || (reserved_id.is_some()
                    && source.is_some_and(|raw| !item.message.matches_source(raw)))
            {
                return None;
            }
            let folder = item.mailbox();
            item.message.raw.map(|raw| (folder, raw))
        }))
    }

    async fn connect(&self) -> Result<GmailSession> {
        gmail_session(|| connect("imap.gmail.com", &self.account, &self.password)).await
    }

    // Only return a session to the next operation after a complete successful response.
    // Errors, timeouts and cancellation drop it. Never replay a possibly dispatched write.
    async fn with_session<T>(
        &mut self,
        run: impl AsyncFnOnce(&mut GmailSession) -> Result<T>,
    ) -> Result<T> {
        timed(async {
            let mut session = match self.session.take() {
                Some(active) => active,
                None => Box::new(self.connect().await?),
            };
            let result = run(&mut session).await?;
            self.session = Some(session);
            Ok(result)
        })
        .await
    }
}

async fn gmail_session<S, F>(mut login: impl FnMut() -> F) -> Result<Session<S>>
where
    S: AsyncRead + AsyncWrite + Unpin + Debug + Send,
    F: Future<Output = Result<Session<S>>>,
{
    let mut session = login().await?;
    if require_gmail(&mut session).await.is_err() {
        // Only the read-only handshake is repeated. No mailbox command has run.
        drop(session);
        session = login().await?;
        require_gmail(&mut session).await?;
    }
    Ok(session)
}

async fn require_gmail<S: AsyncRead + AsyncWrite + Unpin + Debug + Send>(
    s: &mut Session<S>,
) -> Result<()> {
    match advertises(s, "X-GM-EXT-1").await {
        Ok(true) => Ok(()),
        Ok(false) => Err(Error("gmail-imap-extension-missing")),
        Err(_) => Err(Error("gmail-imap-capability-unconfirmed")),
    }
}

async fn folders<S: AsyncRead + AsyncWrite + Unpin + Debug + Send>(
    s: &mut Session<S>,
) -> Result<Vec<(String, NameAttribute<'static>)>> {
    let mut special = [
        (NameAttribute::All, None),
        (NameAttribute::Junk, None),
        (NameAttribute::Trash, None),
    ];
    checked_command(s, r#"LIST "" *"#, |row| {
        if let Response::MailboxData(MailboxDatum::List(entry)) = row {
            for (kind, name) in &mut special {
                if entry.name_attributes.contains(kind) {
                    if name.is_some() || entry.name_attributes.contains(&NameAttribute::NoSelect) {
                        return Err(Error("gmail-imap-special-folders-missing"));
                    }
                    *name = Some(entry.name.to_string());
                }
            }
        }
        Ok(())
    })
    .await?;
    special
        .into_iter()
        .map(|(kind, name)| {
            name.map(|n| (n, kind))
                .ok_or(Error("gmail-imap-special-folders-missing"))
        })
        .collect()
}

async fn ensure_label<S: AsyncRead + AsyncWrite + Unpin + Debug + Send>(
    s: &mut Session<S>,
    label: &str,
) -> Result<String> {
    if !user_label_exists(s, label).await? {
        s.create(label).await.map_err(imap_error)?;
    }
    Ok(label.into())
}

async fn open_trash<S: AsyncRead + AsyncWrite + Unpin + Debug + Send>(
    s: &mut Session<S>,
) -> Result<()> {
    let name = folders(s)
        .await?
        .into_iter()
        .find(|(_, kind)| *kind == NameAttribute::Trash)
        .ok_or(Error("gmail-imap-special-folders-missing"))?
        .0;
    s.examine(&name).await.map_err(imap_error)?;
    Ok(())
}

async fn trash_ids<S: AsyncRead + AsyncWrite + Unpin + Debug + Send>(
    s: &mut Session<S>,
    message_id: Option<&str>,
) -> Result<HashSet<String>> {
    let criteria = match message_id {
        Some(id) if id.len() > 998 || id.chars().any(char::is_control) => {
            return Err(Error("invalid-message-id"));
        }
        Some(id) => format!(
            "HEADER Message-ID \"{}\"",
            id.replace('\\', "\\\\").replace('"', "\\\"")
        ),
        None => "ALL".into(),
    };
    if message_id.is_some() {
        // A discarded copy is ambiguous when the same Message-ID is still in All Mail or Spam.
        for (name, kind) in folders(s).await? {
            s.examine(&name).await.map_err(imap_error)?;
            if kind == NameAttribute::Trash {
                break;
            }
            if !search_uids(s, &criteria, usize::MAX).await?.is_empty() {
                return Ok(HashSet::new());
            }
        }
    } else {
        open_trash(s).await?;
    }
    let uids = search_uids(s, &criteria, usize::MAX).await?;
    let mut ids = HashSet::new();
    for batch in uids.chunks(200) {
        let wanted = batch
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(",");
        let mut missing: HashSet<_> = batch.iter().copied().collect();
        checked_command(s, &format!("UID FETCH {wanted} (UID X-GM-MSGID)"), |row| {
            if let Response::Fetch(_, attrs) = row {
                let uid = attrs.iter().find_map(|a| {
                    if let AttributeValue::Uid(n) = a {
                        Some(*n)
                    } else {
                        None
                    }
                });
                let id = attrs.iter().find_map(|a| {
                    if let AttributeValue::GmailMsgId(n) = a {
                        Some(*n)
                    } else {
                        None
                    }
                });
                if let (Some(uid), Some(id)) = (uid, id)
                    && missing.remove(&uid)
                    && (id == 0 || !ids.insert(format!("{id:x}")))
                {
                    return Err(Error("gmail-id-mismatch"));
                }
            }
            Ok(())
        })
        .await?;
        if !missing.is_empty() {
            return Err(Error("reconciliation-incomplete"));
        }
    }
    Ok(ids)
}

async fn user_label_exists<S: AsyncRead + AsyncWrite + Unpin + Debug + Send>(
    s: &mut Session<S>,
    label: &str,
) -> Result<bool> {
    if !valid_imap_label(label) {
        return Err(Error("gmail-imap-label-invalid"));
    }
    let mut listed = false;
    let mut exists = false;
    checked_command(s, r#"LIST "" *"#, |row| {
        if let Response::MailboxData(MailboxDatum::List(entry)) = row {
            listed = true;
            if entry.name == label {
                if entry.name_attributes.iter().any(|a| {
                    matches!(
                        a,
                        NameAttribute::NoSelect
                            | NameAttribute::All
                            | NameAttribute::Junk
                            | NameAttribute::Trash
                            | NameAttribute::Drafts
                            | NameAttribute::Sent
                            | NameAttribute::Flagged
                    )
                }) {
                    return Err(Error("label-not-user-label"));
                }
                exists = true;
            }
        }
        Ok(())
    })
    .await?;
    if !listed {
        return Err(Error("reconciliation-incomplete"));
    }
    Ok(exists)
}

fn operation(value: &str) -> Result<()> {
    if value.is_empty()
        || value.len() > 64
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Err(Error("invalid-operation"));
    }
    Ok(())
}

fn id_number(id: &str) -> Result<u64> {
    let number = u64::from_str_radix(id, 16).map_err(|_| Error("invalid-message-id"))?;
    if number == 0 || format!("{number:x}") != id {
        return Err(Error("invalid-message-id"));
    }
    Ok(number)
}

struct Fetched {
    message: Message,
    labels: Vec<String>,
}

impl Fetched {
    fn mailbox(&self) -> &'static str {
        if self.message.trash {
            "휴지통"
        } else if self.message.spam {
            "스팸함"
        } else if self
            .labels
            .iter()
            .any(|l| l.eq_ignore_ascii_case(r"\Inbox"))
        {
            "받은편지함"
        } else if self.message.sent {
            "보낸편지함"
        } else {
            "전체보관함"
        }
    }
}

fn parse_fields(
    attrs: &[AttributeValue<'_>],
    wanted: impl Fn(u32) -> bool,
    expected_size: Option<(usize, usize)>,
    in_trash: bool,
) -> Result<Option<(u32, Fetched, Option<usize>)>> {
    let (mut response_uid, mut number, mut flags, mut labels, mut size, mut body) =
        (None, None, None, None, None, None);
    for attr in attrs {
        match attr {
            AttributeValue::Uid(value) => response_uid = Some(*value),
            AttributeValue::GmailMsgId(value) => number = Some(*value),
            AttributeValue::Flags(value) => flags = Some(value),
            AttributeValue::GmailLabels(value) => labels = Some(value),
            AttributeValue::Rfc822Size(value) => size = Some(*value as usize),
            AttributeValue::BodySection {
                section: None,
                index: None,
                data: Some(value),
            }
            | AttributeValue::Rfc822(Some(value)) => body = Some(value.as_ref()),
            _ => (),
        }
    }
    if number.is_none() && size.is_none() && body.is_none() {
        return Ok(None);
    }
    let Some(uid) = response_uid.filter(|uid| wanted(*uid)) else {
        return Ok(None);
    };
    let number = number
        .filter(|n| *n != 0)
        .ok_or(Error("gmail-imap-id-missing"))?;
    let flags = flags.ok_or(Error("imap-missing-flags"))?;
    // imap-proto keeps the escaped backslash in Gmail's quoted system labels.
    let labels: Vec<String> = labels
        .ok_or(Error("gmail-imap-labels-missing"))?
        .iter()
        .map(|l| {
            let value = l.as_ref();
            if value.starts_with(r"\\") {
                &value[1..]
            } else {
                value
            }
            .to_owned()
        })
        .collect();
    let sent = labels.iter().any(|l| l.eq_ignore_ascii_case(r"\Sent"));
    let raw = if let Some((expected, max)) = expected_size {
        let bytes = body.ok_or(Error("imap-missing-body"))?;
        // Gmail Sent can advertise a smaller RFC822.SIZE than the complete BODY[] literal.
        if bytes.len() > max {
            return Err(Error("message-too-large"));
        }
        if bytes.len() < expected || (bytes.len() != expected && !sent) {
            return Err(Error("incomplete-destination-body"));
        }
        Some(bytes.to_vec())
    } else {
        None
    };
    Ok(Some((
        uid,
        Fetched {
            message: Message {
                id: format!("{number:x}"),
                sent,
                missing_label: false,
                seen: flags.iter().any(|f| f.eq_ignore_ascii_case("\\Seen")),
                spam: labels
                    .iter()
                    .any(|l| l.eq_ignore_ascii_case(r"\Spam") || l.eq_ignore_ascii_case(r"\Junk")),
                deleted: flags.iter().any(|f| f.eq_ignore_ascii_case("\\Deleted")),
                trash: in_trash || labels.iter().any(|l| l.eq_ignore_ascii_case("\\Trash")),
                raw,
            },
            labels,
        },
        size,
    )))
}

// Keep only a complete response to our FETCH. Unsolicited flag updates may interleave.
async fn fetch_fields<S: AsyncRead + AsyncWrite + Unpin + Debug + Send>(
    s: &mut Session<S>,
    uid: u32,
    expected_size: Option<(usize, usize)>,
    in_trash: bool,
) -> Result<Option<(Fetched, Option<usize>)>> {
    let field = if expected_size.is_some() {
        "BODY.PEEK[]"
    } else {
        "RFC822.SIZE"
    };
    let command = format!("UID FETCH {uid} (UID X-GM-MSGID FLAGS X-GM-LABELS {field})");
    let mut result = None;
    checked_command(s, &command, |row| {
        let Response::Fetch(_, attrs) = row else {
            return Ok(());
        };
        if let Some((_, fetched, size)) =
            parse_fields(attrs, |n| n == uid, expected_size, in_trash)?
            && result.replace((fetched, size)).is_some()
        {
            return Err(Error("gmail-imap-ambiguous-uid"));
        }
        Ok(())
    })
    .await?;
    Ok(result)
}

async fn fetch_uid<S: AsyncRead + AsyncWrite + Unpin + Debug + Send>(
    s: &mut Session<S>,
    uid: u32,
    raw: bool,
    max: usize,
    in_trash: bool,
) -> Result<Option<Fetched>> {
    let Some((metadata, size)) = fetch_fields(s, uid, None, in_trash).await? else {
        return Ok(None);
    };
    if !raw {
        return Ok(Some(metadata));
    }
    let size = size.ok_or(Error("imap-missing-size"))?;
    if size > max {
        return Err(Error("message-too-large"));
    }
    let (fetched, _) = fetch_fields(s, uid, Some((size, max)), in_trash)
        .await?
        .ok_or(Error("copy-verification-missing"))?;
    if fetched.message.id != metadata.message.id {
        return Err(Error("gmail-id-mismatch"));
    }
    Ok(Some(fetched))
}

async fn lookup<S: AsyncRead + AsyncWrite + Unpin + Debug + Send>(
    s: &mut Session<S>,
    id: &str,
    raw: bool,
    max: usize,
) -> Result<Option<Fetched>> {
    let number = id_number(id)?;
    for (folder, kind) in folders(s).await? {
        s.examine(&folder).await.map_err(imap_error)?;
        let uids = search_uids(s, &format!("X-GM-MSGID {number}"), 2).await?;
        if uids.len() > 1 || uids.contains(&0) {
            return Err(Error("gmail-imap-ambiguous-uid"));
        }
        if let Some(uid) = uids.into_iter().next()
            && let Some(mut fetched) =
                fetch_uid(s, uid, raw, max, kind == NameAttribute::Trash).await?
        {
            if fetched.message.id != id {
                return Err(Error("gmail-id-mismatch"));
            }
            fetched.message.spam |= kind == NameAttribute::Junk;
            return Ok(Some(fetched));
        }
    }
    Ok(None)
}

fn id_query(ids: &[&str]) -> Result<String> {
    if let [id] = ids {
        return Ok(format!("X-GM-MSGID {}", id_number(id)?));
    }
    if ids.is_empty() || ids.len() > FLAG_BATCH {
        return Err(Error("invalid-message-id"));
    }
    let (left, right) = ids.split_at(ids.len() / 2);
    Ok(format!("OR {} {}", id_query(left)?, id_query(right)?))
}

async fn lookup_flags<S: AsyncRead + AsyncWrite + Unpin + Debug + Send>(
    s: &mut Session<S>,
    ids: &[&str],
) -> Result<HashMap<String, Message>> {
    let mut remaining = ids.to_vec();
    let mut found = HashMap::new();
    for (folder, kind) in folders(s).await? {
        let query = id_query(&remaining)?;
        s.examine(&folder).await.map_err(imap_error)?;
        let uids = search_uids(s, &query, remaining.len()).await?;
        if uids.is_empty() {
            continue;
        }
        let wanted: HashSet<_> = uids.iter().copied().collect();
        if wanted.len() != uids.len() {
            return Err(Error("gmail-imap-ambiguous-uid"));
        }
        let set = uids
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(",");
        let mut received = HashSet::new();
        checked_command(
            s,
            &format!("UID FETCH {set} (UID X-GM-MSGID FLAGS X-GM-LABELS)"),
            |row| {
                let Response::Fetch(_, attrs) = row else {
                    return Ok(());
                };
                if let Some((uid, item, _)) = parse_fields(
                    attrs,
                    |uid| wanted.contains(&uid),
                    None,
                    kind == NameAttribute::Trash,
                )? {
                    let mut message = item.message;
                    message.spam |= kind == NameAttribute::Junk;
                    if !received.insert(uid)
                        || !remaining.contains(&message.id.as_str())
                        || found.insert(message.id.clone(), message).is_some()
                    {
                        return Err(Error("gmail-id-mismatch"));
                    }
                }
                Ok(())
            },
        )
        .await?;
        // A concurrent move, truncated reply or duplicate must not retire a live mapping.
        if received != wanted {
            return Err(Error("reconciliation-incomplete"));
        }
        remaining.retain(|id| !found.contains_key(*id));
        if remaining.is_empty() {
            break;
        }
    }
    Ok(found)
}

fn imap_time(timestamp: i64) -> Option<DateTime<Utc>> {
    DateTime::from_timestamp(timestamp, 0).filter(|date| (1..=9999).contains(&date.year()))
}

async fn append<S: AsyncRead + AsyncWrite + Unpin + Debug + Send>(
    s: &mut Session<S>,
    mail: &Mail,
    label: Option<&str>,
    max: usize,
    phase: &mut &'static str,
    before_write: impl FnOnce() -> Result<()>,
) -> Result<String> {
    let raw = &mail.raw;
    if label.is_some_and(|name| !valid_imap_label(name)) {
        return Err(Error("gmail-imap-label-invalid"));
    }
    if raw.len() > max {
        return Err(Error("message-too-large"));
    }
    let end = raw
        .windows(2)
        .position(|w| w == b"\r\n")
        .ok_or(Error("invalid-operation"))?;
    let op = std::str::from_utf8(&raw[..end])
        .ok()
        .and_then(|l| l.strip_prefix("X-PostNaru-Operation: "))
        .ok_or(Error("invalid-operation"))?;
    operation(op)?;
    let digest = hash(&raw[end + 2..]);
    // async-imap writes this argument verbatim, including the required quotes.
    let received = imap_time(mail.internal_date)
        .ok_or(Error("imap-missing-date"))?
        .format("\"%d-%b-%Y %H:%M:%S %z\"")
        .to_string();
    let before = s.select("INBOX").await.map_err(imap_error)?;
    let (Some(epoch), Some(start)) = (before.uid_validity, before.uid_next) else {
        return Err(Error("imap-missing-uid-metadata"));
    };
    if start == 0 {
        return Err(Error("imap-missing-uid-metadata"));
    }
    before_write()?;
    *phase = "gmail-append-response-timeout";
    s.append(
        "INBOX",
        Some(if mail.seen { "(\\Seen)" } else { "()" }),
        Some(&received),
        raw,
    )
    .await
    .map_err(|e| match e {
        // async-imap 0.12 returns Append before sending the literal if it never
        // receives a continuation. No/Bad are the tagged result of this APPEND.
        // A rejection from a subsequent SELECT, FETCH or STORE is NOT equivalent.
        async_imap::error::Error::Append => Error("gmail-append-not-sent"),
        async_imap::error::Error::No(_) | async_imap::error::Error::Bad(_) => {
            Error("gmail-append-rejected")
        }
        other => imap_error(other),
    })?;
    *phase = "gmail-appended-lookup-timeout";
    let after = s.select("INBOX").await.map_err(imap_error)?;
    if after.uid_validity != Some(epoch) {
        return Err(Error("uidvalidity-changed"));
    }
    let next = after.uid_next.ok_or(Error("imap-missing-uid-metadata"))?;
    // Bound concurrent arrivals and avoid depending on arbitrary-header search indexing.
    if next <= start || next - start > 500 {
        return Err(Error("copy-outcome-unknown"));
    }
    let mut uids = search_uids(s, &format!("UID {start}:{}", next - 1), 500).await?;
    if uids.is_empty() || uids.iter().any(|uid| *uid < start || *uid >= next) {
        return Err(Error("copy-outcome-unknown"));
    }
    uids.sort_unstable();
    let read_limit = max + MAX_TRACE_BYTES;
    let mut matched = None;
    for uid in uids {
        if let Some(fetched) = fetch_uid(s, uid, true, read_limit, false).await?
            && !fetched.message.discarded()
            && fetched
                .message
                .raw
                .as_ref()
                .is_some_and(|b| owned(b, op, &digest))
        {
            if matched.is_some() {
                return Err(Error("copy-outcome-unknown"));
            }
            matched = Some((uid, fetched));
        }
    }
    let (uid, fetched) = matched.ok_or(Error("copy-content-unverified"))?;
    *phase = "gmail-appended-label-timeout";
    add_verified_label(s, uid, fetched, label, read_limit).await
}

async fn add_verified_label<S: AsyncRead + AsyncWrite + Unpin + Debug + Send>(
    s: &mut Session<S>,
    uid: u32,
    fetched: Fetched,
    label: Option<&str>,
    max: usize,
) -> Result<String> {
    let Some(label) = label else {
        return Ok(fetched.message.id);
    };
    if !valid_imap_label(label) {
        return Err(Error("gmail-imap-label-invalid"));
    }
    if fetched.labels.iter().any(|l| l == label) {
        return Ok(fetched.message.id);
    }
    checked_command(
        s,
        &format!("UID STORE {uid} +X-GM-LABELS (\"{label}\")"),
        |_| Ok(()),
    )
    .await?;
    let verified = fetch_uid(s, uid, false, max, false)
        .await?
        .ok_or(Error("copy-verification-missing"))?;
    if verified.message.id != fetched.message.id {
        return Err(Error("gmail-id-mismatch"));
    }
    if verified.message.discarded() || !verified.labels.iter().any(|l| l == label) {
        return Err(Error("copy-label-unverified"));
    }
    Ok(verified.message.id)
}

async fn marked_uids<S: AsyncRead + AsyncWrite + Unpin + Debug + Send>(
    s: &mut Session<S>,
    batch: &[u32],
    operation: &str,
) -> Result<Vec<u32>> {
    let set = batch
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let mut remaining: HashSet<_> = batch.iter().copied().collect();
    let mut marked = Vec::new();
    checked_command(
        s,
        &format!("UID FETCH {set} (UID BODY.PEEK[HEADER.FIELDS (X-PostNaru-Operation)])"),
        |row| {
            if let Response::Fetch(_, attrs) = row {
                let mut uid = None;
                let mut header = None;
                for attr in attrs {
                    match attr {
                        AttributeValue::Uid(value) => uid = Some(*value),
                        AttributeValue::BodySection {
                            section: Some(SectionPath::Full(MessageSection::Header)),
                            data: Some(value),
                            ..
                        } => header = Some(value.as_ref()),
                        _ => (),
                    }
                }
                if let Some(header) = header {
                    let uid = uid
                        .filter(|uid| remaining.remove(uid))
                        .ok_or(Error("reconciliation-incomplete"))?;
                    if has_operation(header, operation) {
                        marked.push(uid);
                    }
                }
            }
            Ok(())
        },
    )
    .await?;
    if !remaining.is_empty() {
        return Err(Error("reconciliation-incomplete"));
    }
    Ok(marked)
}

fn recovery_search(job: &Job) -> Result<String> {
    const DAY: i64 = 86_400;
    let stored_day = |timestamp| {
        imap_time(timestamp)
            .map(|t| t.date_naive())
            .ok_or(Error("state-corrupt"))
    };
    // Older builds used the time of APPEND. Keep looking there even after an upgrade.
    let since = stored_day(job.created.saturating_sub(DAY))?;
    let recent = format!("SINCE {}", since.format("%d-%b-%Y"));
    let Some(received) = job.internal_date else {
        return Ok(recent);
    };
    // SEARCH compares calendar days. Cover adjacent days across time zones without
    // scanning the entire gap between a historical receipt and its import.
    let start = stored_day(received.saturating_sub(DAY))?;
    if start >= since {
        return Ok(recent);
    }
    let end = stored_day(received.saturating_add(2 * DAY))?;
    Ok(format!(
        "OR {recent} (SINCE {} BEFORE {})",
        start.format("%d-%b-%Y"),
        end.format("%d-%b-%Y")
    ))
}

async fn recover<S: AsyncRead + AsyncWrite + Unpin + Debug + Send>(
    s: &mut Session<S>,
    job: &Job,
    label: Option<&str>,
    max: usize,
) -> Result<Vec<Message>> {
    operation(&job.operation)?;
    let mut found = Vec::new();
    let mut ids = HashSet::new();
    let mut candidates = 0;
    let search = recovery_search(job)?;
    for (folder, kind) in folders(s).await? {
        s.examine(&folder).await.map_err(imap_error)?;
        let uids = search_uids(s, &search, 10000 - candidates).await?;
        candidates += uids.len();
        for batch in uids.chunks(100) {
            for uid in marked_uids(s, batch, &job.operation).await? {
                let mut fetched = fetch_uid(s, uid, true, max, kind == NameAttribute::Trash)
                    .await?
                    .ok_or(Error("reconciliation-incomplete"))?;
                if !fetched
                    .message
                    .raw
                    .as_ref()
                    .is_some_and(|b| owned(b, &job.operation, &job.digest))
                {
                    return Err(Error("copy-content-unverified"));
                }
                // Finish the read-only scan before reserving any target for a label write.
                fetched.message.spam |= kind == NameAttribute::Junk;
                fetched.message.missing_label = !fetched.message.discarded()
                    && label.is_some_and(|name| !fetched.labels.iter().any(|l| l == name));
                if ids.insert(fetched.message.id.clone()) {
                    found.push(fetched.message);
                    if found.len() > 1 {
                        return Ok(found);
                    }
                }
            }
        }
    }
    Ok(found)
}

async fn complete_copy_label<S: AsyncRead + AsyncWrite + Unpin + Debug + Send>(
    s: &mut Session<S>,
    job: &Job,
    label: &str,
    max: usize,
) -> Result<()> {
    let id = job.gmail_id.as_deref().ok_or(Error("state-corrupt"))?;
    let number = id_number(id)?;
    if !user_label_exists(s, label).await? {
        // The stable ID and original were verified before reserving this label action.
        return Ok(());
    }
    let all_mail = folders(s)
        .await?
        .into_iter()
        .find(|(_, kind)| *kind == NameAttribute::All)
        .ok_or(Error("gmail-imap-special-folders-missing"))?
        .0;
    let mailbox = s.select(all_mail).await.map_err(imap_error)?;
    if mailbox.uid_validity.is_none() {
        return Err(Error("imap-missing-uid-metadata"));
    }
    let uids = search_uids(s, &format!("X-GM-MSGID {number}"), 2).await?;
    let uid = match uids.as_slice() {
        [] => return Ok(()),
        [uid] => *uid,
        _ => return Err(Error("copy-multiple-matches")),
    };
    let found = fetch_uid(s, uid, true, max, false)
        .await?
        .ok_or(Error("copy-verification-missing"))?;
    if found.message.id != id
        || !found
            .message
            .raw
            .as_deref()
            .is_some_and(|raw| owned(raw, &job.operation, &job.digest))
    {
        return Err(Error("copy-content-unverified"));
    }
    if found.message.discarded() {
        return Ok(());
    }
    add_verified_label(s, uid, found, Some(label), max).await?;
    Ok(())
}

fn verify_original(fetched: &Fetched, source: &[u8]) -> Result<()> {
    if fetched.message.discarded() {
        return Err(Error("existing-mail-in-spam-or-trash"));
    }
    if !fetched.message.matches_source(source) {
        return Err(Error("existing-original-mismatch"));
    }
    Ok(())
}

async fn find_original<S: AsyncRead + AsyncWrite + Unpin + Debug + Send>(
    s: &mut Session<S>,
    source: &[u8],
    message_id: &str,
    location: OriginalLocation,
) -> Result<Option<Message>> {
    Ok(original_item(s, source, message_id, Some(location))
        .await?
        .map(|item| item.message))
}

async fn original_item<S: AsyncRead + AsyncWrite + Unpin + Debug + Send>(
    s: &mut Session<S>,
    source: &[u8],
    message_id: &str,
    link_location: Option<OriginalLocation>,
) -> Result<Option<Fetched>> {
    let escaped = message_id.replace('\\', "\\\\").replace('"', "\\\"");
    let criteria = format!("HEADER Message-ID \"{escaped}\"");
    let mut found = None;
    for (folder, kind) in folders(s).await? {
        s.examine(&folder).await.map_err(imap_error)?;
        let uids = search_uids(s, &criteria, 100).await?;
        let uid = match uids.as_slice() {
            [] => continue,
            [uid] => *uid,
            _ => return Err(Error("existing-multiple-matches")),
        };
        let expected_folder = if link_location == Some(OriginalLocation::SentTrash) {
            NameAttribute::Trash
        } else {
            NameAttribute::All
        };
        if link_location.is_some() && kind != expected_folder {
            return Err(if link_location == Some(OriginalLocation::Historical) {
                Error("existing-mail-in-spam-or-trash")
            } else {
                Error("existing-original-mismatch")
            });
        }
        if found.is_some() {
            return Err(Error("existing-multiple-matches"));
        }
        let mut fetched = fetch_uid(
            s,
            uid,
            true,
            source.len() + MAX_TRACE_BYTES,
            kind == NameAttribute::Trash,
        )
        .await?
        .ok_or(Error("reconciliation-incomplete"))?;
        match link_location {
            None => {
                if fetched.message.deleted || !fetched.message.matches_source(source) {
                    return Err(Error("existing-original-mismatch"));
                }
                fetched.message.spam |= kind == NameAttribute::Junk;
            }
            Some(OriginalLocation::Historical) => verify_original(&fetched, source)?,
            Some(OriginalLocation::SentInbox) => {
                if !fetched.message.sent
                    || !fetched
                        .labels
                        .iter()
                        .any(|l| l.eq_ignore_ascii_case(r"\Inbox"))
                {
                    return Err(Error("existing-original-mismatch"));
                }
                verify_original(&fetched, source)?;
            }
            Some(OriginalLocation::SentTrash) => {
                if !fetched.message.sent
                    || !fetched.message.trash
                    || fetched.message.deleted
                    || !fetched.message.matches_source(source)
                {
                    return Err(Error("existing-original-mismatch"));
                }
            }
        }
        found = Some(fetched);
    }
    Ok(found)
}

async fn label_original<S: AsyncRead + AsyncWrite + Unpin + Debug + Send>(
    s: &mut Session<S>,
    id: &str,
    source: &[u8],
    label: Option<&str>,
    sent_inbox: bool,
) -> Result<()> {
    let number = id_number(id)?;
    let mailboxes = folders(s).await?;
    let all = &mailboxes
        .iter()
        .find(|(_, kind)| *kind == NameAttribute::All)
        .ok_or(Error("gmail-imap-special-folders-missing"))?
        .0;
    let selected = if sent_inbox { "INBOX" } else { all };
    let mailbox = if label.is_some() {
        s.select(selected).await
    } else {
        s.examine(selected).await
    }
    .map_err(imap_error)?;
    if mailbox.uid_validity.is_none() {
        return Err(Error("imap-missing-uid-metadata"));
    }
    let criteria = format!("X-GM-MSGID {number}");
    let uids = search_uids(s, &criteria, 2).await?;
    if uids.is_empty() {
        // The user can move an already reserved original while a label reply is pending.
        for (folder, kind) in &mailboxes {
            if *kind != NameAttribute::All {
                s.examine(folder).await.map_err(imap_error)?;
                match search_uids(s, &criteria, 2).await?.as_slice() {
                    [] => (),
                    [_] => return Err(Error("existing-mail-in-spam-or-trash")),
                    _ => return Err(Error("gmail-imap-ambiguous-uid")),
                }
            }
        }
    }
    let [uid] = uids.as_slice() else {
        return Err(Error("existing-link-unavailable"));
    };
    let max = source.len() + MAX_TRACE_BYTES;
    let fetched = fetch_uid(s, *uid, true, max, false)
        .await?
        .ok_or(Error("existing-link-unavailable"))?;
    if fetched.message.id != id {
        return Err(Error("gmail-id-mismatch"));
    }
    if sent_inbox && !fetched.message.sent {
        return Err(Error("existing-original-mismatch"));
    }
    verify_original(&fetched, source)?;
    if let Some(name) = label
        && !fetched.labels.iter().any(|l| l == name)
    {
        ensure_label(s, name).await?;
        add_verified_label(s, *uid, fetched, Some(name), max).await?;
    }
    Ok(())
}

impl Destination for GmailImap {
    async fn trash_ids(&mut self, message_id: Option<&str>) -> Result<HashSet<String>> {
        self.with_session(async |s| trash_ids(s, message_id).await)
            .await
    }
    async fn trash_message(&mut self, id: &str) -> Result<Option<Message>> {
        let n = id_number(id)?;
        let max = self.read_limit();
        self.with_session(async |s| {
            open_trash(s).await?;
            let uids = search_uids(s, &format!("X-GM-MSGID {n}"), 2).await?;
            match uids.as_slice() {
                [] => Ok(None),
                [uid] => {
                    let mail = fetch_uid(s, *uid, true, max, true).await?;
                    if mail.as_ref().is_some_and(|m| m.message.id != id) {
                        return Err(Error("gmail-id-mismatch"));
                    }
                    Ok(mail.map(|m| m.message))
                }
                _ => Err(Error("gmail-imap-ambiguous-uid")),
            }
        })
        .await
    }
    async fn identity(&mut self) -> Result<String> {
        // A fresh authenticated session starts each cycle, even after a long idle period.
        self.session = None;
        self.with_session(async |s| {
            folders(s).await?;
            s.examine("INBOX").await.map_err(imap_error)?;
            Ok(())
        })
        .await?;
        Ok(self.account.clone())
    }
    async fn label(&mut self, name: &str) -> Result<String> {
        if Some(name) != self.label.as_deref() {
            return Err(Error("gmail-imap-label-mismatch"));
        }
        self.with_session(async |s| ensure_label(s, name).await)
            .await
    }
    async fn insert_with_intent(
        &mut self,
        mail: &Mail,
        label: Option<&str>,
        before_write: impl FnOnce() -> Result<()>,
    ) -> Result<String> {
        if label != self.label.as_deref() {
            return Err(Error("gmail-imap-label-mismatch"));
        }
        let mut phase = "gmail-before-append-timeout";
        let max = self.max_bytes;
        let result = self
            .with_session(async |s| append(s, mail, label, max, &mut phase, before_write).await)
            .await;
        result.map_err(|e| e.timeout_at(phase))
    }
    async fn get(&mut self, id: &str, raw: bool) -> Result<Option<Message>> {
        id_number(id)?;
        let max = self.read_limit();
        Ok(self
            .with_session(async |s| lookup(s, id, raw, max).await)
            .await?
            .map(|item| item.message))
    }
    fn flag_batch_size(&self) -> usize {
        FLAG_BATCH
    }
    async fn flags(&mut self, ids: &[&str]) -> Result<HashMap<String, Message>> {
        self.with_session(async |s| lookup_flags(s, ids).await)
            .await
    }
    async fn reconcile(&mut self, job: &Job, label: Option<&str>) -> Result<Vec<Message>> {
        let max = self.read_limit();
        self.with_session(async |s| recover(s, job, label, max).await)
            .await
    }
    async fn complete_copy_label(&mut self, job: &Job, label: &str) -> Result<()> {
        let max = self.read_limit();
        self.with_session(async |s| complete_copy_label(s, job, label, max).await)
            .await
    }
    async fn find_original(
        &mut self,
        source: &[u8],
        location: OriginalLocation,
    ) -> Result<Option<Message>> {
        let Some(id) = original_message_id(source) else {
            return Ok(None);
        };
        self.with_session(async |s| find_original(s, source, id, location).await)
            .await
    }
    async fn label_original(
        &mut self,
        id: &str,
        source: &[u8],
        label: Option<&str>,
        sent_inbox: bool,
    ) -> Result<()> {
        self.with_session(async |s| label_original(s, id, source, label, sent_inbox).await)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gmail::marked;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, DuplexStream};

    const LIST: &[u8] = b"* LIST (\\All) \"/\" \"[Gmail]/All Mail\"\r\n* LIST (\\Junk) \"/\" \"[Gmail]/Spam\"\r\n* LIST (\\Trash) \"/\" \"[Gmail]/Trash\"\r\n";
    const SELECT: &[u8] = b"* FLAGS (\\Seen \\Deleted)\r\n* 1 EXISTS\r\n* OK [UIDVALIDITY 42] epoch\r\n* OK [UIDNEXT 8] next\r\n";
    const LABEL: &str = "PostNaru-Test";
    const ID: &str = "123456789abcdef0";
    const MIME: &[u8] = include_bytes!("../tests/fixtures/korean-multipart.eml");

    struct Step {
        command: String,
        reply: Vec<u8>,
        literal: Option<Vec<u8>>,
        status: Option<&'static str>,
    }
    fn step(command: impl Into<String>, reply: impl AsRef<[u8]>) -> Step {
        Step {
            command: command.into(),
            reply: reply.as_ref().to_vec(),
            literal: None,
            status: Some("OK"),
        }
    }
    fn delivery(raw: Vec<u8>, seen: bool) -> Mail {
        Mail {
            raw,
            seen,
            internal_date: 1_793_458_807, // 2026-11-01 00:00:07 +0900, unrelated to MIME Date.
        }
    }
    fn append_step(raw: &[u8], seen: bool, lost: bool) -> Step {
        Step {
            command: format!(
                "APPEND \"INBOX\" {} \"31-Oct-2026 15:00:07 +0000\" {{{}}}",
                if seen { "(\\Seen)" } else { "()" },
                raw.len()
            ),
            reply: vec![],
            literal: Some(raw.to_vec()),
            status: (!lost).then_some("OK"),
        }
    }
    fn marker_header(uid: u32, header: &str) -> Step {
        step(
            format!("UID FETCH {uid} (UID BODY.PEEK[HEADER.FIELDS (X-PostNaru-Operation)])"),
            format!(
                "* 1 FETCH (UID {uid} BODY[HEADER.FIELDS (X-PostNaru-Operation)] {{{}}}\r\n{header})\r\n",
                header.len()
            ),
        )
    }
    async fn session(script: Vec<Step>) -> (Session<DuplexStream>, tokio::task::JoinHandle<()>) {
        let (client, server) = tokio::io::duplex(65536);
        let task = tokio::spawn(async move {
            let mut stream = BufReader::new(server);
            stream
                .get_mut()
                .write_all(b"* OK synthetic Gmail IMAP\r\n")
                .await
                .unwrap();
            let mut script = script;
            script.insert(
                0,
                step("LOGIN \"synthetic@gmail.com\" \"fake-password\"", []),
            );
            for next in script {
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                let (tag, command) = line.trim_end().split_once(' ').unwrap();
                assert_eq!(command, next.command);
                if let Some(expected) = next.literal {
                    stream.get_mut().write_all(b"+ continue\r\n").await.unwrap();
                    let mut bytes = vec![0; expected.len() + 2];
                    stream.read_exact(&mut bytes).await.unwrap();
                    assert_eq!(&bytes[..expected.len()], expected);
                    assert_eq!(&bytes[expected.len()..], b"\r\n");
                }
                stream.get_mut().write_all(&next.reply).await.unwrap();
                let Some(status) = next.status else { return };
                stream
                    .get_mut()
                    .write_all(format!("{tag} {status} synthetic reply\r\n").as_bytes())
                    .await
                    .unwrap();
            }
            let mut extra = String::new();
            stream.read_line(&mut extra).await.unwrap();
            assert!(extra.is_empty(), "unexpected command: {extra}");
        });
        let mut client = async_imap::Client::new(client);
        client.read_response().await.unwrap();
        let s = client
            .login("synthetic@gmail.com", "fake-password")
            .await
            .map_err(|(e, _)| e)
            .unwrap();
        (s, task)
    }

    #[tokio::test]
    async fn two_thousand_existing_and_25_new_flags_fit_one_session_and_32_fetches() {
        let ids: Vec<_> = (0..2025).map(|i| format!("{:x}", u64::MAX - i)).collect();
        let ids: Vec<_> = ids.iter().map(String::as_str).collect();
        let mut script = Vec::new();
        for batch in ids.chunks(FLAG_BATCH) {
            let query = id_query(batch).unwrap();
            assert!(query.len() < 2500);
            assert_eq!(query.matches("OR ").count(), batch.len() - 1);
            let uids: Vec<_> = (1..=batch.len()).map(|i| i.to_string()).collect();
            let mut reply = String::new();
            for (uid, id) in uids.iter().zip(batch) {
                let number = id_number(id).unwrap();
                reply += &format!(
                    "* {uid} FETCH (UID {uid} X-GM-MSGID {number} FLAGS () X-GM-LABELS ())\r\n"
                );
            }
            script.extend([
                step(r#"LIST "" *"#, LIST),
                step("EXAMINE \"[Gmail]/All Mail\"", SELECT),
                step(
                    format!("UID SEARCH {query}"),
                    format!("* SEARCH {}\r\n", uids.join(" ")),
                ),
                step(
                    format!(
                        "UID FETCH {} (UID X-GM-MSGID FLAGS X-GM-LABELS)",
                        uids.join(",")
                    ),
                    reply,
                ),
            ]);
        }
        assert_eq!(script.len(), 32 * 4);
        let (mut s, server) = session(script).await;
        for batch in ids.chunks(FLAG_BATCH) {
            let flags = lookup_flags(&mut s, batch).await.unwrap();
            assert_eq!(flags.len(), batch.len());
            assert!(
                batch
                    .iter()
                    .all(|id| !flags[*id].seen && flags[*id].raw.is_none())
            );
        }
        drop(s);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn batches_match_stable_ids_across_folders_and_ignore_unsolicited_flags() {
        let (mut s, server) = session(vec![
            step(r#"LIST "" *"#, LIST),
            step("EXAMINE \"[Gmail]/All Mail\"", SELECT),
            step("UID SEARCH OR OR X-GM-MSGID 10 X-GM-MSGID 11 OR X-GM-MSGID 12 X-GM-MSGID 13", "* SEARCH 1 7\r\n"),
            step("UID FETCH 1,7 (UID X-GM-MSGID FLAGS X-GM-LABELS)",
                "* 1 FETCH (UID 1 FLAGS (\\Seen))\r\n* 7 FETCH (UID 7 X-GM-MSGID 10 FLAGS (\\Seen) X-GM-LABELS ())\r\n* 1 FETCH (UID 1 X-GM-MSGID 13 FLAGS () X-GM-LABELS ())\r\n"),
            step("EXAMINE \"[Gmail]/Spam\"", SELECT),
            step("UID SEARCH OR X-GM-MSGID 11 X-GM-MSGID 12", "* SEARCH 7\r\n"),
            step("UID FETCH 7 (UID X-GM-MSGID FLAGS X-GM-LABELS)", "* 7 FETCH (UID 7 X-GM-MSGID 11 FLAGS (\\Seen) X-GM-LABELS ())\r\n"),
            step("EXAMINE \"[Gmail]/Trash\"", SELECT),
            step("UID SEARCH X-GM-MSGID 12", "* SEARCH 7\r\n"),
            step("UID FETCH 7 (UID X-GM-MSGID FLAGS X-GM-LABELS)", "* 7 FETCH (UID 7 X-GM-MSGID 12 FLAGS () X-GM-LABELS ())\r\n"),
        ]).await;
        let found = lookup_flags(&mut s, &["a", "b", "c", "d"]).await.unwrap();
        assert_eq!(found.len(), 4);
        assert!(found["a"].seen && !found["a"].discarded());
        assert!(found["b"].spam && found["b"].seen);
        assert!(found["c"].trash && !found["c"].seen);
        assert!(!found["d"].seen && !found["d"].discarded());
        drop(s);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn no_partial_batch_can_report_a_read_or_permanent_absence() {
        for (second, status) in [
            ("", Some("OK")),
            (
                "* 2 FETCH (UID 7 X-GM-MSGID 10 FLAGS () X-GM-LABELS ())\r\n",
                Some("OK"),
            ),
            (
                "* 2 FETCH (UID 7 X-GM-MSGID 99 FLAGS () X-GM-LABELS ())\r\n",
                Some("OK"),
            ),
            (
                "* 2 FETCH (UID 7 X-GM-MSGID 11 FLAGS () X-GM-LABELS ())\r\n",
                Some("NO"),
            ),
            (
                "* 2 FETCH (UID 7 X-GM-MSGID 11 FLAGS () X-GM-LABELS ())\r\n",
                None,
            ),
        ] {
            let mut fetch = step(
                "UID FETCH 1,7 (UID X-GM-MSGID FLAGS X-GM-LABELS)",
                format!(
                    "* 1 FETCH (UID 1 X-GM-MSGID 10 FLAGS (\\Seen) X-GM-LABELS ())\r\n{second}"
                ),
            );
            fetch.status = status;
            let (mut s, server) = session(vec![
                step(r#"LIST "" *"#, LIST),
                step("EXAMINE \"[Gmail]/All Mail\"", SELECT),
                step(
                    "UID SEARCH OR X-GM-MSGID 10 X-GM-MSGID 11",
                    "* SEARCH 1 7\r\n",
                ),
                fetch,
            ])
            .await;
            assert!(lookup_flags(&mut s, &["a", "b"]).await.is_err());
            drop(s);
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn sent_full_literal_may_exceed_the_advertised_size_but_not_the_limit() {
        for (labels, advertised, limit, expected_error) in [
            (r"\Sent", 3, 8, None),
            (r#""\\Sent""#, 3, 8, None),
            ("", 3, 8, Some("incomplete-destination-body")),
            (r"\Sent", 6, 8, Some("incomplete-destination-body")),
            (r"\Sent", 3, 4, Some("message-too-large")),
        ] {
            let mut steps = fetches(b"abcde", labels, "", true);
            let meta = String::from_utf8(steps[0].reply.clone()).unwrap();
            steps[0].reply = meta
                .replace("RFC822.SIZE 5", &format!("RFC822.SIZE {advertised}"))
                .into_bytes();
            let (mut s, server) = session(steps).await;
            let result = fetch_uid(&mut s, 7, true, limit, false).await;
            assert_eq!(result.err().map(|e| e.0), expected_error);
            drop(s);
            server.await.unwrap();
        }
    }

    fn fetches(raw: &[u8], labels: &str, flags: &str, body: bool) -> Vec<Step> {
        let number = id_number(ID).unwrap();
        let mut steps = vec![step(
            "UID FETCH 7 (UID X-GM-MSGID FLAGS X-GM-LABELS RFC822.SIZE)",
            format!(
                "* 1 FETCH (UID 7 X-GM-MSGID {number} FLAGS ({flags}) X-GM-LABELS ({labels}) RFC822.SIZE {})\r\n",
                raw.len()
            ),
        )];
        if body {
            let mut reply = format!("* 1 FETCH (UID 7 X-GM-MSGID {number} FLAGS ({flags}) X-GM-LABELS ({labels}) BODY[] {{{}}}\r\n", raw.len()).into_bytes();
            reply.extend_from_slice(raw);
            reply.extend_from_slice(b")\r\n");
            steps.push(step(
                "UID FETCH 7 (UID X-GM-MSGID FLAGS X-GM-LABELS BODY.PEEK[])",
                reply,
            ));
        }
        steps
    }
    fn job() -> Job {
        Job {
            id: 1,
            folder: "INBOX".into(),
            epoch: 0,
            uid: 42,
            operation: "trial-1".into(),
            stage: "in_flight".into(),
            digest: hash(MIME),
            internal_date: Some(1800000000),
            initial_seen: false,
            gmail_id: None,
            last_seen: false,
            created: 1800000000,
            attempts: 0,
        }
    }

    #[tokio::test]
    async fn notice_locates_an_external_senders_mail_only_after_a_unique_content_match() {
        let id = "<parcel-1042@shop.example.invalid>";
        let original = format!(
            "From: shop@example.invalid\r\nMessage-ID: {id}\r\nSubject: 배송 안내\r\n\r\n주문하신 상품을 발송했습니다.\r\n"
        );
        let other_body = format!("{original}다른 주문\r\n");
        for (folder, labels, bytes, expected) in [
            ("Spam", "", &original, Some("스팸함")),
            ("Trash", "", &original, Some("휴지통")),
            ("All Mail", r"\Inbox", &original, Some("받은편지함")),
            ("All Mail", "", &original, Some("전체보관함")),
            ("Trash", "", &other_body, None),
        ] {
            let search = format!("UID SEARCH HEADER Message-ID \"{id}\"");
            let mut script = vec![step("LIST \"\" *", LIST)];
            for name in ["All Mail", "Spam", "Trash"] {
                script.push(step(format!("EXAMINE \"[Gmail]/{name}\""), SELECT));
                if name == folder {
                    script.push(step(&search, b"* SEARCH 7\r\n"));
                    script.extend(fetches(bytes.as_bytes(), labels, "", true));
                } else {
                    script.push(step(&search, b"* SEARCH\r\n"));
                }
            }
            let (mut s, server) = session(script).await;
            let result = original_item(&mut s, original.as_bytes(), id, None).await;
            match expected {
                Some(name) => assert_eq!(result.unwrap().unwrap().mailbox(), name),
                None => assert_eq!(result.err(), Some(Error("existing-original-mismatch"))),
            }
            drop(s);
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn historical_search_checks_all_dates_and_only_the_reserved_id_receives_a_label() {
        let message_id = original_message_id(MIME).unwrap();
        let search = format!("UID SEARCH HEADER Message-ID \"{message_id}\"");
        let existing = [
            b"Delivered-To: old@example.invalid\r\nX-Forwarded-Encrypted: trace\r\n".as_slice(),
            MIME,
        ]
        .concat();
        let mut script = vec![
            step("LIST \"\" *", LIST),
            step("EXAMINE \"[Gmail]/All Mail\"", SELECT),
            step(&search, b"* SEARCH 7\r\n"),
        ];
        script.extend(fetches(&existing, "\\Inbox", "\\Seen", true));
        for box_name in ["Spam", "Trash"] {
            script.push(step(format!("EXAMINE \"[Gmail]/{box_name}\""), SELECT));
            script.push(step(&search, b"* SEARCH\r\n"));
        }
        let stable = format!("UID SEARCH X-GM-MSGID {}", id_number(ID).unwrap());
        for (label, applied) in [(Some(LABEL), false), (Some(LABEL), true), (None, false)] {
            script.extend([
                step("LIST \"\" *", LIST),
                step(
                    if label.is_some() {
                        "SELECT \"[Gmail]/All Mail\""
                    } else {
                        "EXAMINE \"[Gmail]/All Mail\""
                    },
                    SELECT,
                ),
                step(&stable, b"* SEARCH 7\r\n"),
            ]);
            script.extend(fetches(
                &existing,
                if applied { LABEL } else { "\\Inbox" },
                "\\Seen",
                true,
            ));
            if label.is_some() && !applied {
                script.extend([
                    step("LIST \"\" *", LIST),
                    step("CREATE \"PostNaru-Test\"", []),
                    step("UID STORE 7 +X-GM-LABELS (\"PostNaru-Test\")", []),
                ]);
                script.extend(fetches(&existing, "\\Inbox PostNaru-Test", "\\Seen", false));
            }
        }
        let (mut s, task) = session(script).await;
        let found = find_original(&mut s, MIME, message_id, OriginalLocation::Historical)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(found.id, ID);
        assert!(found.seen);
        for label in [Some(LABEL), Some(LABEL), None] {
            label_original(&mut s, ID, MIME, label, false)
                .await
                .unwrap();
        }
        drop(s);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn reserved_original_moved_to_trash_is_held_without_label_or_append() {
        let search = format!("UID SEARCH X-GM-MSGID {}", id_number(ID).unwrap());
        let script = vec![
            step("LIST \"\" *", LIST),
            step("SELECT \"[Gmail]/All Mail\"", SELECT),
            step(&search, b"* SEARCH\r\n"),
            step("EXAMINE \"[Gmail]/Spam\"", SELECT),
            step(&search, b"* SEARCH\r\n"),
            step("EXAMINE \"[Gmail]/Trash\"", SELECT),
            step(&search, b"* SEARCH 8\r\n"),
        ];
        let (mut s, task) = session(script).await;
        assert_eq!(
            label_original(&mut s, ID, MIME, Some(LABEL), false).await,
            Err(Error("existing-mail-in-spam-or-trash"))
        );
        drop(s);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn ambiguous_altered_discarded_and_incomplete_candidates_cannot_authorize_writes() {
        let id = original_message_id(MIME).unwrap();
        let search = format!("UID SEARCH HEADER Message-ID \"{id}\"");
        let mut rejected = step(&search, b"* SEARCH\r\n");
        rejected.status = Some("NO");
        let mut changed = vec![step(&search, b"* SEARCH 7\r\n")];
        changed.extend(fetches(&[MIME, b"!"].concat(), "\\Inbox", "", true));
        let mut rejected_body = vec![step(&search, b"* SEARCH 7\r\n")];
        rejected_body.extend(fetches(MIME, "\\Inbox", "\\Seen", true));
        rejected_body.last_mut().unwrap().status = Some("NO");
        let mut missing_flags = vec![step(&search, b"* SEARCH 7\r\n")];
        missing_flags.push(step(
            "UID FETCH 7 (UID X-GM-MSGID FLAGS X-GM-LABELS RFC822.SIZE)",
            b"* 1 FETCH (UID 7 X-GM-MSGID 8 X-GM-LABELS () RFC822.SIZE 8)\r\n",
        ));
        let mut in_trash = vec![step(&search, b"* SEARCH 7\r\n")];
        in_trash.extend(fetches(MIME, "\\Inbox", "", true));
        in_trash.extend([
            step("EXAMINE \"[Gmail]/Spam\"", SELECT),
            step(&search, b"* SEARCH\r\n"),
            step("EXAMINE \"[Gmail]/Trash\"", SELECT),
            step(&search, b"* SEARCH 8\r\n"),
        ]);
        for (steps, code) in [
            (vec![rejected], "imap-rejected"),
            (vec![step(&search, [])], "reconciliation-incomplete"),
            (
                vec![step(&search, b"* SEARCH 7 8\r\n")],
                "existing-multiple-matches",
            ),
            (changed, "existing-original-mismatch"),
            (rejected_body, "imap-rejected"),
            (missing_flags, "imap-missing-flags"),
            (in_trash, "existing-mail-in-spam-or-trash"),
        ] {
            let mut script = vec![
                step("LIST \"\" *", LIST),
                step("EXAMINE \"[Gmail]/All Mail\"", SELECT),
            ];
            script.extend(steps);
            let (mut s, task) = session(script).await;
            assert_eq!(
                find_original(&mut s, MIME, id, OriginalLocation::Historical)
                    .await
                    .err(),
                Some(Error(code))
            );
            drop(s);
            task.await.unwrap();
        }
    }

    #[tokio::test]
    async fn probe_reads_capabilities_and_special_folders_without_writes() {
        let (mut s, task) = session(vec![
            step("CAPABILITY", b"* CAPABILITY IMAP4rev1 X-GM-EXT-1\r\n"),
            step("LIST \"\" *", LIST),
            step("EXAMINE \"INBOX\"", SELECT),
        ])
        .await;
        require_gmail(&mut s).await.unwrap();
        assert_eq!(folders(&mut s).await.unwrap().len(), 3);
        s.examine("INBOX").await.unwrap();
        drop(s);
        task.await.unwrap();
        let (mut s, task) = session(vec![step("CAPABILITY", b"* CAPABILITY IMAP4rev1\r\n")]).await;
        assert_eq!(
            require_gmail(&mut s).await,
            Err(Error("gmail-imap-extension-missing"))
        );
        drop(s);
        task.await.unwrap();
        let (mut s, task) = session(vec![step(
            "LIST \"\" *",
            b"* LIST (\\All) \"/\" \"All\"\r\n",
        )])
        .await;
        assert!(folders(&mut s).await.is_err());
        drop(s);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn incomplete_or_rejected_capability_reply_cannot_authorize_gmail_commands() {
        let listed = "* CAPABILITY IMAP4rev1 X-GM-EXT-1\r\n";
        for (reply, status) in [
            ("", None),
            ("", Some("OK")),
            (listed, None),
            (listed, Some("NO")),
            ("* BYE logging out\r\n", None),
            (
                "* CAPABILITY X-GM-EXT-1\r\n* CAPABILITY IMAP4rev1\r\n",
                Some("OK"),
            ),
        ] {
            let mut capability = step("CAPABILITY", reply);
            capability.status = status;
            let (mut s, task) = session(vec![capability]).await;
            assert_eq!(
                require_gmail(&mut s).await,
                Err(Error("gmail-imap-capability-unconfirmed"))
            );
            drop(s);
            task.await.unwrap();
        }
    }

    #[tokio::test]
    async fn capability_failure_reconnects_once_before_any_mailbox_operation() {
        for (second, expected) in [
            ("* CAPABILITY IMAP4rev1 x-gm-ext-1\r\n", Ok(())),
            (
                "* CAPABILITY IMAP4rev1\r\n",
                Err(Error("gmail-imap-extension-missing")),
            ),
        ] {
            let mut interrupted = step("CAPABILITY", []);
            interrupted.status = None;
            let (first, first_task) = session(vec![interrupted]).await;
            let (second, second_task) = session(vec![step("CAPABILITY", second)]).await;
            let mut sessions = [first, second].into_iter();
            let result = gmail_session(|| std::future::ready(Ok(sessions.next().unwrap()))).await;
            assert_eq!(result.map(drop), expected);
            assert!(sessions.next().is_none());
            first_task.await.unwrap();
            second_task.await.unwrap();
        }
    }

    #[tokio::test]
    async fn append_preserves_receipt_mime_and_initial_seen_and_labels_only_verified_uid() {
        for (seen, label) in [
            (false, Some(LABEL)),
            (true, Some(LABEL)),
            (false, None),
            (true, None),
        ] {
            let raw = marked(MIME, "trial-1").unwrap();
            let flags = if seen { "\\Seen" } else { "" };
            let mut script = Vec::new();
            if label.is_some() {
                script.extend([
                    step("LIST \"\" *", LIST),
                    step("CREATE \"PostNaru-Test\"", []),
                ]);
            }
            script.extend([
                step(
                    "SELECT \"INBOX\"",
                    String::from_utf8_lossy(SELECT).replace("UIDNEXT 8", "UIDNEXT 7"),
                ),
                append_step(&raw, seen, false),
                step("SELECT \"INBOX\"", SELECT),
                step("UID SEARCH UID 7:7", b"* SEARCH 7\r\n"),
            ]);
            script.extend(fetches(&raw, "\\Inbox", flags, true));
            if label.is_some() {
                script.push(step("UID STORE 7 +X-GM-LABELS (\"PostNaru-Test\")", []));
                script.extend(fetches(&raw, "\\Inbox PostNaru-Test", flags, false));
            }
            let mut phase = "gmail-before-append-timeout";
            let (mut s, task) = session(script).await;
            if let Some(name) = label {
                assert_eq!(ensure_label(&mut s, name).await.unwrap(), name);
            }
            assert_eq!(
                append(
                    &mut s,
                    &delivery(raw, seen),
                    label,
                    25000128,
                    &mut phase,
                    || Ok(())
                )
                .await
                .unwrap(),
                ID
            );
            drop(s);
            task.await.unwrap();
        }
    }

    #[tokio::test]
    async fn invalid_receipt_time_cannot_dispatch_or_fall_back_to_now() {
        let mut mail = delivery(marked(MIME, "trial-1").unwrap(), false);
        let (mut s, server) = session(vec![]).await;
        for invalid in [i64::MAX, 253_402_300_800] {
            mail.internal_date = invalid;
            let mut phase = "gmail-before-append-timeout";
            assert_eq!(
                append(&mut s, &mail, None, 25000128, &mut phase, || panic!(
                    "unexpected intent"
                ))
                .await,
                Err(Error("imap-missing-date"))
            );
        }
        drop(s);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn lost_append_and_ambiguous_search_never_retry_or_change_labels() {
        let raw = marked(MIME, "trial-1").unwrap();
        let mail = delivery(raw.clone(), false);
        let mut phase = "gmail-before-append-timeout";
        let (mut s, task) = session(vec![
            step(
                "SELECT \"INBOX\"",
                String::from_utf8_lossy(SELECT).replace("UIDNEXT 8", "UIDNEXT 7"),
            ),
            append_step(&raw, false, true),
        ])
        .await;
        assert!(
            append(&mut s, &mail, Some(LABEL), 25000128, &mut phase, || Ok(()))
                .await
                .is_err()
        );
        drop(s);
        task.await.unwrap();
        for response in [b"* SEARCH\r\n".as_slice(), b"* SEARCH 7 8\r\n"] {
            let mut phase = "gmail-before-append-timeout";
            let (mut s, task) = session(vec![
                step(
                    "SELECT \"INBOX\"",
                    String::from_utf8_lossy(SELECT).replace("UIDNEXT 8", "UIDNEXT 7"),
                ),
                append_step(&raw, false, false),
                step("SELECT \"INBOX\"", SELECT),
                step("UID SEARCH UID 7:7", response),
            ])
            .await;
            assert_eq!(
                append(&mut s, &mail, Some(LABEL), 25000128, &mut phase, || Ok(())).await,
                Err(Error("copy-outcome-unknown"))
            );
            drop(s);
            task.await.unwrap();
        }
    }

    #[tokio::test]
    async fn rewritten_or_foreign_message_is_never_labeled() {
        let raw = marked(MIME, "trial-1").unwrap();
        let mut script = vec![
            step(
                "SELECT \"INBOX\"",
                String::from_utf8_lossy(SELECT).replace("UIDNEXT 8", "UIDNEXT 7"),
            ),
            append_step(&raw, false, false),
            step("SELECT \"INBOX\"", SELECT),
            step("UID SEARCH UID 7:7", b"* SEARCH 7\r\n"),
        ];
        script.extend(fetches(MIME, "\\Inbox", "", true));
        let mut phase = "gmail-before-append-timeout";
        let (mut s, task) = session(script).await;
        assert_eq!(
            append(
                &mut s,
                &delivery(raw, false),
                Some(LABEL),
                25000128,
                &mut phase,
                || Ok(())
            )
            .await,
            Err(Error("copy-content-unverified"))
        );
        drop(s);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn concurrent_arrival_is_untouched_and_duplicate_owned_candidates_are_held() {
        let raw = marked(MIME, "trial-1").unwrap();
        for duplicate in [false, true] {
            let mut script = vec![
                step(
                    "SELECT \"INBOX\"",
                    String::from_utf8_lossy(SELECT).replace("UIDNEXT 8", "UIDNEXT 7"),
                ),
                append_step(&raw, false, false),
                step(
                    "SELECT \"INBOX\"",
                    String::from_utf8_lossy(SELECT).replace("UIDNEXT 8", "UIDNEXT 9"),
                ),
                step("UID SEARCH UID 7:8", b"* SEARCH 7 8\r\n"),
            ];
            let mut other = fetches(if duplicate { &raw } else { MIME }, "\\Inbox", "", true);
            for next in &mut other {
                next.reply = String::from_utf8(next.reply.clone())
                    .unwrap()
                    .replace(&id_number(ID).unwrap().to_string(), "99")
                    .into_bytes();
            }
            script.extend(other);
            let at_eight = |mut steps: Vec<Step>| {
                for next in &mut steps {
                    next.command = next.command.replace("FETCH 7", "FETCH 8");
                    next.reply = String::from_utf8(next.reply.clone())
                        .unwrap()
                        .replace("UID 7 ", "UID 8 ")
                        .into_bytes();
                }
                steps
            };
            script.extend(at_eight(fetches(&raw, "\\Inbox", "", true)));
            if !duplicate {
                script.push(step("UID STORE 8 +X-GM-LABELS (\"PostNaru-Test\")", []));
                script.extend(at_eight(fetches(&raw, "\\Inbox PostNaru-Test", "", false)));
            }
            let mut phase = "gmail-before-append-timeout";
            let (mut s, task) = session(script).await;
            let result = append(
                &mut s,
                &delivery(raw.clone(), false),
                Some(LABEL),
                25000128,
                &mut phase,
                || Ok(()),
            )
            .await;
            if duplicate {
                assert_eq!(result, Err(Error("copy-outcome-unknown")));
            } else {
                assert_eq!(result.unwrap(), ID);
            }
            drop(s);
            task.await.unwrap();
        }
    }

    #[tokio::test]
    async fn trash_inventory_requires_a_complete_listing_and_an_id_for_each_uid() {
        let listing = || step("LIST \"\" *", LIST);
        let selected = || step("EXAMINE \"[Gmail]/Trash\"", SELECT);
        let search = || step("UID SEARCH ALL", b"* SEARCH 7 8\r\n");
        let fetch = "UID FETCH 7,8 (UID X-GM-MSGID)";
        let mut rejected = listing();
        rejected.status = Some("NO");
        for (script, expected) in [
            (
                vec![
                    listing(),
                    selected(),
                    search(),
                    step(
                        fetch,
                        b"* 1 FETCH (UID 7 X-GM-MSGID 32)\r\n* 2 FETCH (UID 8 X-GM-MSGID 33)\r\n",
                    ),
                ],
                Ok(HashSet::from(["20".to_owned(), "21".to_owned()])),
            ),
            (
                vec![
                    listing(),
                    selected(),
                    search(),
                    step(fetch, b"* 1 FETCH (UID 7 X-GM-MSGID 32)\r\n"),
                ],
                Err(Error("reconciliation-incomplete")),
            ),
            (vec![rejected], Err(Error("imap-rejected"))),
        ] {
            let (mut s, task) = session(script).await;
            assert_eq!(trash_ids(&mut s, None).await, expected);
            drop(s);
            task.await.unwrap();
        }
    }

    #[tokio::test]
    async fn a_header_match_in_spam_cannot_authorize_a_naver_trash_action() {
        let header = "<mail@example.invalid>";
        let search = format!("UID SEARCH HEADER Message-ID \"{header}\"");
        let (mut s, task) = session(vec![
            step("LIST \"\" *", LIST),
            step("EXAMINE \"[Gmail]/All Mail\"", SELECT),
            step(&search, b"* SEARCH\r\n"),
            step("EXAMINE \"[Gmail]/Spam\"", SELECT),
            step(&search, b"* SEARCH 9\r\n"),
        ])
        .await;
        assert!(trash_ids(&mut s, Some(header)).await.unwrap().is_empty());
        drop(s);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn stable_id_lookup_tracks_archives_and_trash_without_label_writes() {
        let search = format!("UID SEARCH X-GM-MSGID {}", id_number(ID).unwrap());
        for trash in [false, true] {
            let mut script = vec![
                step("LIST \"\" *", LIST),
                step("EXAMINE \"[Gmail]/All Mail\"", SELECT),
            ];
            if trash {
                script.extend([
                    step(&search, b"* SEARCH\r\n"),
                    step("EXAMINE \"[Gmail]/Spam\"", SELECT),
                    step(&search, b"* SEARCH\r\n"),
                    step("EXAMINE \"[Gmail]/Trash\"", SELECT),
                ]);
            }
            script.push(step(&search, b"* SEARCH 7\r\n"));
            script.extend(fetches(
                MIME,
                if trash { "\\Trash" } else { "" },
                "\\Seen",
                false,
            ));
            let (mut s, task) = session(script).await;
            let mail = lookup(&mut s, ID, false, 25000128)
                .await
                .unwrap()
                .unwrap()
                .message;
            assert_eq!(mail.id, ID);
            assert!(mail.seen);
            assert_eq!(mail.trash, trash);
            assert!(mail.raw.is_none());
            drop(s);
            task.await.unwrap();
        }
    }

    #[tokio::test]
    async fn historical_recovery_checks_receipt_and_legacy_import_dates_without_the_gap() {
        let mail = delivery(marked(MIME, "trial-1").unwrap(), false);
        let mut pending = job();
        pending.created = 1_796_256_000; // 2026-12-03 UTC
        pending.internal_date = Some(mail.internal_date);
        let query = "UID SEARCH OR SINCE 02-Dec-2026 (SINCE 30-Oct-2026 BEFORE 02-Nov-2026)";
        let mut script = vec![
            step("LIST \"\" *", LIST),
            step("EXAMINE \"[Gmail]/All Mail\"", SELECT),
            step(query, b"* SEARCH 7\r\n"),
            marker_header(7, "X-PostNaru-Operation: trial-1\r\n\r\n"),
        ];
        script.extend(fetches(&mail.raw, LABEL, "", true));
        for name in ["Spam", "Trash"] {
            script.push(step(format!("EXAMINE \"[Gmail]/{name}\""), SELECT));
            script.push(step(query, b"* SEARCH\r\n"));
        }
        let (mut s, server) = session(script).await;
        let found = recover(&mut s, &pending, Some(LABEL), 25000128)
            .await
            .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].id, ID);
        drop(s);
        server.await.unwrap();

        pending.internal_date = None;
        assert_eq!(recovery_search(&pending).unwrap(), "SINCE 02-Dec-2026");
        pending.internal_date = Some(i64::MIN);
        assert_eq!(recovery_search(&pending), Err(Error("state-corrupt")));
        pending.created = i64::MAX;
        pending.internal_date = None;
        assert_eq!(recovery_search(&pending), Err(Error("state-corrupt")));
    }

    #[tokio::test]
    async fn recovery_scans_all_folders_before_reporting_an_incomplete_label() {
        let raw = marked(MIME, "trial-1").unwrap();
        for (requested, actual, label_ok) in [
            (Some(LABEL), "", false),
            (Some(LABEL), "Other", false),
            (Some(LABEL), LABEL, true),
            (None, "", true),
        ] {
            let mut script = vec![
                step("LIST \"\" *", LIST),
                step("EXAMINE \"[Gmail]/All Mail\"", SELECT),
                step("UID SEARCH SINCE 14-Jan-2027", b"* SEARCH 7\r\n"),
                marker_header(7, "X-PostNaru-Operation: trial-1\r\n\r\n"),
            ];
            script.extend(fetches(&raw, actual, "", true));
            for name in ["Spam", "Trash"] {
                script.push(step(format!("EXAMINE \"[Gmail]/{name}\""), SELECT));
                script.push(step("UID SEARCH SINCE 14-Jan-2027", b"* SEARCH\r\n"));
            }
            let (mut s, task) = session(script).await;
            let matches = recover(&mut s, &job(), requested, 25000128).await.unwrap();
            assert_eq!(matches.len(), 1);
            assert_eq!(matches[0].id, ID);
            assert_eq!(matches[0].missing_label, !label_ok);
            assert!(owned(
                matches[0].raw.as_ref().unwrap(),
                "trial-1",
                &hash(MIME)
            ));
            drop(s);
            task.await.unwrap();
        }
    }

    #[tokio::test]
    async fn pending_label_follows_verified_archived_mail_and_respects_removed_labels() {
        let raw = marked(MIME, "trial-1").unwrap();
        let mut receipt = job();
        receipt.gmail_id = Some(ID.to_owned());
        let search = format!("UID SEARCH X-GM-MSGID {}", id_number(ID).unwrap());
        let list = [LIST, b"* LIST () \"/\" \"PostNaru-Test\"\r\n"].concat();
        for (body, labels, in_all_mail, error) in [
            (raw.as_slice(), "\\Inbox", true, None),
            (raw.as_slice(), LABEL, true, None),
            (MIME, "\\Inbox", true, Some("copy-content-unverified")),
            (raw.as_slice(), "", true, None),
            (raw.as_slice(), "\\Spam", true, None),
            (raw.as_slice(), "", false, None),
        ] {
            let mut script = vec![
                step("LIST \"\" *", &list),
                step("LIST \"\" *", LIST),
                step("SELECT \"[Gmail]/All Mail\"", SELECT),
                step(
                    &search,
                    if in_all_mail {
                        "* SEARCH 7\r\n"
                    } else {
                        "* SEARCH\r\n"
                    },
                ),
            ];
            if in_all_mail {
                script.extend(fetches(body, labels, "\\Seen", true));
            }
            if error.is_none() && in_all_mail && labels != LABEL && labels != r"\Spam" {
                script.push(step("UID STORE 7 +X-GM-LABELS (\"PostNaru-Test\")", []));
                script.extend(fetches(body, LABEL, "\\Seen", false));
            }
            let (mut s, task) = session(script).await;
            assert_eq!(
                complete_copy_label(&mut s, &receipt, LABEL, 25000128)
                    .await
                    .err(),
                error.map(Error)
            );
            drop(s);
            task.await.unwrap();
        }
        let (mut s, task) = session(vec![step("LIST \"\" *", LIST)]).await;
        assert_eq!(
            complete_copy_label(&mut s, &receipt, LABEL, 25000128).await,
            Ok(())
        );
        drop(s);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn rejected_or_incomplete_recovery_search_cannot_authorize_a_retry() {
        let search = "UID SEARCH SINCE 14-Jan-2027";
        let mut rejected = step(search, b"* SEARCH\r\n");
        rejected.status = Some("NO");
        let mut partial = marker_header(7, "\r\n");
        partial.status = Some("BAD");
        for (tail, expected) in [
            (vec![rejected], "imap-rejected"),
            (vec![step(search, [])], "reconciliation-incomplete"),
            (
                vec![step(search, b"* SEARCH 7\r\n"), partial],
                "imap-rejected",
            ),
            (
                vec![
                    step(search, b"* SEARCH 7\r\n"),
                    step(marker_header(7, "").command, []),
                ],
                "reconciliation-incomplete",
            ),
        ] {
            let mut script = vec![
                step("LIST \"\" *", LIST),
                step("EXAMINE \"[Gmail]/All Mail\"", SELECT),
            ];
            script.extend(tail);
            let (mut s, task) = session(script).await;
            assert_eq!(
                recover(&mut s, &job(), None, 25000128).await.err(),
                Some(Error(expected))
            );
            drop(s);
            task.await.unwrap();
        }
    }

    #[tokio::test]
    async fn a_matching_gmail_marker_with_changed_content_is_not_a_missing_copy() {
        let mut raw = marked(MIME, "trial-1").unwrap();
        raw.push(b'!');
        let mut script = vec![
            step("LIST \"\" *", LIST),
            step("EXAMINE \"[Gmail]/All Mail\"", SELECT),
            step("UID SEARCH SINCE 14-Jan-2027", b"* SEARCH 7\r\n"),
            marker_header(7, "x-postnaru-operation: trial-1\r\n\r\n"),
        ];
        script.extend(fetches(&raw, LABEL, "", true));
        let (mut s, task) = session(script).await;
        assert_eq!(
            recover(&mut s, &job(), Some(LABEL), 25000128).await.err(),
            Some(Error("copy-content-unverified"))
        );
        drop(s);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn oversize_and_changed_id_stop_before_body_or_flags_can_be_used() {
        let (mut s, task) = session(fetches(MIME, LABEL, "", false)).await;
        assert_eq!(
            fetch_uid(&mut s, 7, true, 1, false).await.err(),
            Some(Error("message-too-large"))
        );
        drop(s);
        task.await.unwrap();
        let mut script = fetches(MIME, LABEL, "", true);
        script[1].reply = String::from_utf8(script[1].reply.clone())
            .unwrap()
            .replace(&id_number(ID).unwrap().to_string(), "999")
            .into_bytes();
        let (mut s, task) = session(script).await;
        assert_eq!(
            fetch_uid(&mut s, 7, true, 25000128, false).await.err(),
            Some(Error("gmail-id-mismatch"))
        );
        drop(s);
        task.await.unwrap();
    }

    #[test]
    fn password_mode_requires_private_file_and_does_not_load_oauth() {
        let dir = tempfile::tempdir().unwrap();
        let password = dir.path().join("password");
        let mut config: Config = toml::from_str(include_str!("../config.example.toml")).unwrap();
        config.naver_account = "synthetic@naver.com".into();
        config.gmail_account = "synthetic@gmail.com".into();
        config.naver_password_file = Some(dir.path().join("naver"));
        config.gmail_password_file = Some(password.clone());
        let grouped = "aaaa bbbb\u{00a0}cccc\u{202f}dddd\n";
        crate::config::private_write_new(&password, grouped.as_bytes()).unwrap();
        let client = GmailImap::new(&config).unwrap();
        assert_eq!(client.password, "aaaabbbbccccdddd");
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&password, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            GmailImap::new(&config).err().unwrap(),
            Error("secret-permissions-or-size")
        );
        for id in ["", "0", "01", "a\r\n", "fffffffffffffffff", "1A"] {
            assert!(id_number(id).is_err());
        }
        for value in ["", "a\"b", "\r\nUID STORE 1", "한글"] {
            assert!(operation(value).is_err());
        }
    }

    #[tokio::test]
    async fn only_a_refusal_of_append_or_missing_continuation_allows_a_fresh_delivery() {
        let raw = marked(MIME, "test-1").unwrap();
        let mail = delivery(raw.clone(), false);
        for status in ["NO", "BAD"] {
            for sent in [false, true] {
                let mut write = append_step(&raw, false, false);
                write.status = Some(status);
                if !sent {
                    write.literal = None;
                }
                let (mut s, server) = session(vec![step("SELECT \"INBOX\"", SELECT), write]).await;
                let mut phase = "before";
                let result = append(&mut s, &mail, None, 25000128, &mut phase, || Ok(())).await;
                assert_eq!(
                    result,
                    Err(Error(if sent {
                        "gmail-append-rejected"
                    } else {
                        "gmail-append-not-sent"
                    }))
                );
                drop(s);
                server.await.unwrap();
            }
        }
        let mut after = step("SELECT \"INBOX\"", []);
        after.status = Some("NO");
        let (mut s, server) = session(vec![
            step("SELECT \"INBOX\"", SELECT),
            append_step(&raw, false, false),
            after,
        ])
        .await;
        let mut phase = "before";
        let result = append(&mut s, &mail, None, 25000128, &mut phase, || Ok(())).await;
        assert_eq!(result, Err(Error("imap-rejected")));
        assert_eq!(phase, "gmail-appended-lookup-timeout");
        drop(s);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn delivery_intent_is_recorded_only_after_select_and_before_append() {
        use std::cell::Cell;
        let raw = marked(MIME, "trial-1").unwrap();
        let selected = || step("SELECT \"INBOX\"", SELECT);
        let mut rejected = selected();
        rejected.status = Some("NO");
        for (script, expected_calls, db_ok) in [
            (vec![rejected], 0, true),
            (vec![step("SELECT \"INBOX\"", b"* 1 EXISTS\r\n")], 0, true),
            (vec![selected()], 1, false),
            (vec![selected(), append_step(&raw, false, true)], 1, true),
        ] {
            let calls = Cell::new(0);
            let mut phase = "gmail-before-append-timeout";
            let (mut s, server) = session(script).await;
            assert!(
                append(
                    &mut s,
                    &delivery(raw.clone(), false),
                    None,
                    25000128,
                    &mut phase,
                    || {
                        calls.set(calls.get() + 1);
                        if db_ok {
                            Ok(())
                        } else {
                            Err(Error("state-write-or-read-failed"))
                        }
                    }
                )
                .await
                .is_err()
            );
            assert_eq!(calls.get(), expected_calls);
            drop(s);
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn accepted_message_at_source_limit_allows_bounded_gmail_delivery_headers() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg: Config = toml::from_str(include_str!("../config.example.toml")).unwrap();
        cfg.naver_account = "synthetic@naver.com".into();
        cfg.gmail_account = "synthetic@gmail.com".into();
        cfg.naver_password_file = Some(dir.path().join("naver"));
        let password = dir.path().join("gmail");
        crate::config::private_write_new(&password, b"aaaa bbbb cccc dddd").unwrap();
        cfg.gmail_password_file = Some(password);
        let client = GmailImap::new(&cfg).unwrap();
        let mut source = b"From: fake@example.invalid\r\nSubject: trace size\r\n\r\n".to_vec();
        let line = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789\r\n";
        while source.len() + line.len() + 2 <= cfg.max_message_bytes {
            source.extend_from_slice(line);
        }
        source.resize(cfg.max_message_bytes - 2, b'x');
        source.extend_from_slice(b"\r\n");
        let raw = marked(&source, "00000000-0000-4000-8000-000000000001").unwrap();
        let trace = b"Delivered-To: synthetic@example.invalid\r\nReceived: from mx.example.invalid by delivery.example.invalid for <synthetic@example.invalid>; Thu, 1 Jan 2026 12:00:00 +0000\r\n";
        let stored = [trace.as_slice(), &raw].concat();
        assert!(stored.len() > client.max_bytes && stored.len() <= client.read_limit());
        let mut script = vec![
            step(
                "SELECT \"INBOX\"",
                String::from_utf8_lossy(SELECT).replace("UIDNEXT 8", "UIDNEXT 7"),
            ),
            append_step(&raw, false, false),
            step("SELECT \"INBOX\"", SELECT),
            step("UID SEARCH UID 7:7", b"* SEARCH 7\r\n"),
        ];
        script.extend(fetches(&stored, "\\Inbox", "", true));
        let (mut s, server) = session(script).await;
        let mut phase = "gmail-before-append-timeout";
        assert_eq!(
            append(
                &mut s,
                &delivery(raw, false),
                None,
                client.max_bytes,
                &mut phase,
                || Ok(())
            )
            .await
            .unwrap(),
            ID
        );
        drop(s);
        server.await.unwrap();
        let mut metadata = fetches(MIME, "", "", false);
        metadata[0].reply = String::from_utf8_lossy(&metadata[0].reply)
            .replace(
                &format!("RFC822.SIZE {}", MIME.len()),
                &format!("RFC822.SIZE {}", client.read_limit() + 1),
            )
            .into_bytes();
        let (mut s, server) = session(metadata).await;
        assert_eq!(
            fetch_uid(&mut s, 7, true, client.read_limit(), false)
                .await
                .err(),
            Some(Error("message-too-large"))
        );
        drop(s);
        server.await.unwrap();
    }
}

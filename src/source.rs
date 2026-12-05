use crate::{
    config::{Config, SMART_FOLDERS, app_password, mailbox_name},
    error::{Error, Result},
    hash,
};
use async_imap::{
    Session,
    imap_proto::{AttributeValue, MailboxDatum, Response, Status},
    types::{Flag, Mailbox, NameAttribute},
};
use futures_util::TryStreamExt;
use std::{fmt::Debug, future::Future, time::Duration};
use tokio::io::{AsyncRead, AsyncWrite};

#[derive(Clone, Copy, Debug)]
pub struct Snapshot {
    pub epoch: u32,
    pub next_uid: u32,
    pub exists: u32,
}

#[derive(Clone, Debug)]
pub struct Mail {
    pub raw: Vec<u8>,
    pub seen: bool,
    pub internal_date: i64,
}

pub trait Source {
    /// Look for a manually trashed source by its retained UID, content digest and receive time.
    async fn trashed_receipt(&mut self, _: u32, _: &str, _: i64) -> Result<Option<Mail>> {
        Ok(None)
    }

    async fn move_to_trash(&mut self, _: &str, _: u32, _: u32, _: &str, _: i64) -> Result<()> {
        Err(Error("naver-trash-unavailable"))
    }
    async fn smart_folders(&mut self) -> Result<Vec<String>> {
        Err(Error("smart-folders-unsupported"))
    }
    async fn snapshot(&mut self, folder: &str) -> Result<Snapshot>;
    async fn unread_count(&mut self, folder: &str) -> Result<usize> {
        let boundary = self.snapshot(folder).await?;
        let mut count = 0;
        self.history(folder, boundary, |_, _, seen| {
            count += usize::from(!seen);
            Ok(())
        })
        .await?;
        Ok(count)
    }
    /// Visit pre-activation UIDs, receive times and Seen flags. Return the observed UIDNEXT.
    async fn history(
        &mut self,
        _folder: &str,
        _boundary: Snapshot,
        _visit: impl FnMut(u32, i64, bool) -> Result<()>,
    ) -> Result<u32> {
        Err(Error("initial-import-unsupported"))
    }
    async fn uids(&mut self, folder: &str, epoch: u32, start: u32, end: u32) -> Result<Vec<u32>>;
    async fn fetch(&mut self, folder: &str, epoch: u32, uid: u32) -> Result<Option<Mail>>;
    async fn add_seen(
        &mut self,
        folder: &str,
        epoch: u32,
        uid: u32,
        digest: &str,
        internal_date: i64,
    ) -> Result<()>;
}

pub struct Naver {
    account: String,
    password: String,
    max_bytes: usize,
}

impl Naver {
    pub fn new(config: &Config) -> Result<Self> {
        let password = app_password(
            config.naver_password_file.as_deref(),
            "NAVER_APP_PASSWORD",
            "naver-app-password-missing",
        )?;
        if password.is_empty() || password.len() > 16384 || password.chars().any(char::is_control) {
            return Err(Error("secret-invalid"));
        }
        Ok(Self {
            account: config.naver_account.clone(),
            password,
            max_bytes: config.max_message_bytes,
        })
    }

    async fn connect(&self) -> Result<Session<tokio_native_tls::TlsStream<tokio::net::TcpStream>>> {
        connect("imap.naver.com", &self.account, &self.password).await
    }
}

pub(crate) async fn connect(
    host: &str,
    account: &str,
    password: &str,
) -> Result<Session<tokio_native_tls::TlsStream<tokio::net::TcpStream>>> {
    let tcp = tokio::net::TcpStream::connect((host, 993))
        .await
        .map_err(|_| Error("network"))?;
    let tls = native_tls::TlsConnector::new().map_err(|_| Error("tls"))?;
    let stream = tokio_native_tls::TlsConnector::from(tls)
        .connect(host, tcp)
        .await
        .map_err(|_| Error("tls"))?;
    let mut client = async_imap::Client::new(stream);
    if client
        .read_response()
        .await
        .map_err(|_| Error("network"))?
        .is_none()
    {
        return Err(Error("network"));
    }
    client
        .login(account, password)
        .await
        .map_err(|(e, _)| match e {
            async_imap::error::Error::No(_) => Error("authentication"),
            other => imap_error(other),
        })
}

pub(crate) async fn timed<T>(f: impl Future<Output = Result<T>>) -> Result<T> {
    tokio::time::timeout(Duration::from_secs(60), f)
        .await
        .map_err(|_| Error("network-timeout"))?
}

pub(crate) fn imap_error(e: async_imap::error::Error) -> Error {
    match e {
        async_imap::error::Error::Io(_) | async_imap::error::Error::ConnectionLost => {
            Error("network")
        }
        async_imap::error::Error::No(_) => Error("imap-rejected"),
        _ => Error("imap-protocol"),
    }
}

// A partial reply cannot authorize a write. Wait for this command's tagged OK.
pub(crate) async fn checked_command<S: AsyncRead + AsyncWrite + Unpin + Debug + Send>(
    s: &mut Session<S>,
    command: &str,
    mut collect: impl FnMut(&Response<'_>) -> Result<()>,
) -> Result<()> {
    let tag = s.run_command(command).await.map_err(imap_error)?;
    loop {
        let response = s
            .read_response()
            .await
            .map_err(|_| Error("network"))?
            .ok_or(Error("network"))?;
        match response.parsed() {
            Response::Done {
                tag: done, status, ..
            } if done == &tag => {
                return if *status == Status::Ok {
                    Ok(())
                } else {
                    Err(Error("imap-rejected"))
                };
            }
            Response::Data {
                status: Status::Bye,
                ..
            } => return Err(Error("network")),
            row => collect(row)?,
        }
    }
}

pub(crate) async fn search_uids<S: AsyncRead + AsyncWrite + Unpin + Debug + Send>(
    s: &mut Session<S>,
    criteria: &str,
    limit: usize,
) -> Result<Vec<u32>> {
    let mut uids = Vec::new();
    let mut searched = false;
    checked_command(s, &format!("UID SEARCH {criteria}"), |row| {
        if let Response::MailboxData(MailboxDatum::Search(batch)) = row {
            searched = true;
            if uids.len() + batch.len() > limit || batch.contains(&0) {
                return Err(Error("reconciliation-too-large"));
            }
            uids.extend_from_slice(batch);
        }
        Ok(())
    })
    .await?;
    if !searched {
        return Err(Error("reconciliation-incomplete"));
    }
    Ok(uids)
}

fn snapshot(m: Mailbox) -> Result<Snapshot> {
    match (m.uid_validity, m.uid_next) {
        // Naver reports zero; preserve it, without treating missing UIDVALIDITY as zero.
        (Some(epoch), Some(next_uid)) if next_uid > 0 => Ok(Snapshot {
            epoch,
            next_uid,
            exists: m.exists,
        }),
        _ => Err(Error("imap-missing-uid-metadata")),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Access {
    Examine,
    AddSeen,
    Move,
}

async fn select<S: AsyncRead + AsyncWrite + Unpin + Debug + Send>(
    s: &mut Session<S>,
    folder: &str,
    epoch: u32,
    access: Access,
) -> Result<Snapshot> {
    let m = if access != Access::Examine {
        s.select(folder).await
    } else {
        s.examine(folder).await
    }
    .map_err(imap_error)?;
    if access == Access::AddSeen
        && !m.permanent_flags.is_empty()
        && !m.permanent_flags.contains(&Flag::Seen)
    {
        return Err(Error("seen-not-permanent"));
    }
    let selected = snapshot(m)?;
    if selected.epoch != epoch {
        return Err(Error("uidvalidity-changed"));
    }
    Ok(selected)
}

async fn list_smart_folders<S: AsyncRead + AsyncWrite + Unpin + Debug + Send>(
    session: &mut Session<S>,
) -> Result<Vec<String>> {
    let known = SMART_FOLDERS.map(mailbox_name);
    let mut available = Vec::new();
    let command = session
        .run_command(r#"LIST "" "*""#)
        .await
        .map_err(imap_error)?;
    loop {
        let row = session
            .read_response()
            .await
            .map_err(|_| Error("network"))?
            .ok_or(Error("network"))?;
        match row.parsed() {
            Response::Done { tag, status, .. } if tag == &command => {
                if *status != Status::Ok {
                    return Err(Error("imap-rejected"));
                }
                return Ok(known
                    .into_iter()
                    .filter(|name| available.contains(name))
                    .collect());
            }
            Response::Data {
                status: Status::Bye,
                ..
            } => return Err(Error("network")),
            Response::MailboxData(MailboxDatum::List(entry))
                if known.iter().any(|wire| wire == entry.name.as_ref())
                    && !entry.name_attributes.iter().any(|attr| match attr {
                        NameAttribute::NoSelect
                        | NameAttribute::All
                        | NameAttribute::Archive
                        | NameAttribute::Flagged
                        | NameAttribute::Drafts
                        | NameAttribute::Sent
                        | NameAttribute::Trash
                        | NameAttribute::Junk => true,
                        NameAttribute::Extension(name) => name.eq_ignore_ascii_case("NonExistent"),
                        _ => false,
                    }) =>
            {
                available.push(entry.name.to_string());
            }
            _ => (),
        }
    }
}

async fn history_metadata<S: AsyncRead + AsyncWrite + Unpin + Debug + Send>(
    session: &mut Session<S>,
    folder: &str,
    boundary: Snapshot,
    mut visit: impl FnMut(u32, i64, bool) -> Result<()>,
) -> Result<u32> {
    let current = timed(select(session, folder, boundary.epoch, Access::Examine)).await?;
    if current.next_uid < boundary.next_uid {
        return Err(Error("uidnext-regressed"));
    }
    if boundary.next_uid <= 1 || current.exists == 0 {
        return Ok(current.next_uid);
    }
    // The high-level FETCH stream ends on both OK and NO. Only a tagged OK seals the list.
    let command = timed(async {
        session
            .run_command(format!(
                "UID FETCH 1:{} (UID FLAGS INTERNALDATE)",
                boundary.next_uid - 1
            ))
            .await
            .map_err(imap_error)
    })
    .await?;
    loop {
        let row = timed(async { session.read_response().await.map_err(|_| Error("network")) })
            .await?
            .ok_or(Error("network"))?;
        match row.parsed() {
            Response::Done { tag, status, .. } if tag == &command => {
                return if *status == Status::Ok {
                    Ok(current.next_uid)
                } else {
                    Err(Error("imap-rejected"))
                };
            }
            Response::Data {
                status: Status::Bye,
                ..
            } => return Err(Error("network")),
            Response::Fetch(_, attrs) => {
                if let Some((uid, received, seen)) = history_entry(attrs, boundary.next_uid)? {
                    visit(uid, received, seen)?;
                }
            }
            _ => (),
        }
    }
}

fn history_entry(attrs: &[AttributeValue<'_>], next_uid: u32) -> Result<Option<(u32, i64, bool)>> {
    let (mut uid, mut date, mut flags) = (None, None, None);
    for attr in attrs {
        match attr {
            AttributeValue::Uid(value) => uid = Some(*value),
            AttributeValue::InternalDate(value) => date = Some(value.as_ref()),
            AttributeValue::Flags(value) => flags = Some(value),
            _ => (),
        }
    }
    let uid = uid
        .filter(|&uid| uid > 0 && uid < next_uid)
        .ok_or(Error("invalid-source-uids"))?;
    let flags = flags.ok_or(Error("imap-missing-flags"))?;
    if flags.iter().any(|f| f.eq_ignore_ascii_case("\\Deleted")) {
        return Ok(None);
    }
    let date = date.ok_or(Error("imap-missing-date"))?;
    let received = chrono::DateTime::parse_from_str(date.trim(), "%d-%b-%Y %H:%M:%S %z")
        .map_err(|_| Error("imap-missing-date"))?;
    let seen = flags.iter().any(|f| f.eq_ignore_ascii_case("\\Seen"));
    Ok(Some((uid, received.timestamp(), seen)))
}

async fn fetch<S: AsyncRead + AsyncWrite + Unpin + Debug + Send>(
    s: &mut Session<S>,
    uid: u32,
    max: usize,
) -> Result<Option<Mail>> {
    let set = uid.to_string();
    let metadata: Vec<_> = s
        .uid_fetch(&set, "(UID RFC822.SIZE)")
        .await
        .map_err(imap_error)?
        .try_collect()
        .await
        .map_err(imap_error)?;
    let Some(meta) = metadata.iter().find(|m| m.uid == Some(uid)) else {
        return Ok(None);
    };
    let size = meta.size.ok_or(Error("imap-missing-size"))? as usize;
    if size > max {
        return Err(Error("message-too-large"));
    }
    let messages: Vec<_> = s
        .uid_fetch(&set, "(UID FLAGS INTERNALDATE BODY.PEEK[])")
        .await
        .map_err(imap_error)?
        .try_collect()
        .await
        .map_err(imap_error)?;
    let Some(m) = messages.iter().find(|m| m.uid == Some(uid)) else {
        return Ok(None);
    };
    if m.flags().any(|flag| flag == Flag::Deleted) {
        return Ok(None);
    }
    let raw = m.body().ok_or(Error("imap-missing-body"))?;
    if raw.len() > max {
        return Err(Error("message-too-large"));
    }
    if raw.len() != size {
        return Err(Error("incomplete-source-body"));
    }
    Ok(Some(Mail {
        raw: raw.to_vec(),
        seen: m.flags().any(|f| f == Flag::Seen),
        internal_date: m
            .internal_date()
            .ok_or(Error("imap-missing-date"))?
            .timestamp(),
    }))
}

async fn verified_source<S: AsyncRead + AsyncWrite + Unpin + Debug + Send>(
    s: &mut Session<S>,
    uid: u32,
    digest: &str,
    internal_date: i64,
    max: usize,
) -> Result<Mail> {
    let mail = fetch(s, uid, max).await?.ok_or(Error("source-missing"))?;
    // shortcut: identical UID/content/date reuse with an unchanged epoch is undetectable; use a provider-stable ID if available.
    if hash(&mail.raw) != digest || mail.internal_date != internal_date {
        return Err(Error("source-content-changed"));
    }
    Ok(mail)
}

async fn verified_seen<S: AsyncRead + AsyncWrite + Unpin + Debug + Send>(
    s: &mut Session<S>,
    folder: &str,
    epoch: u32,
    uid: u32,
    digest: &str,
    internal_date: i64,
    max: usize,
) -> Result<()> {
    select(s, folder, epoch, Access::AddSeen).await?;
    if !verified_source(s, uid, digest, internal_date, max)
        .await?
        .seen
    {
        // UID, content and receive time were checked on this connection; never reconnect here.
        s.run_command_and_check_ok(format!("UID STORE {uid} +FLAGS.SILENT (\\Seen)"))
            .await
            .map_err(imap_error)?;
    }
    Ok(())
}

async fn trash_folder<S: AsyncRead + AsyncWrite + Unpin + Debug + Send>(
    s: &mut Session<S>,
) -> Result<String> {
    let mut targets = Vec::new();
    checked_command(s, r#"LIST "" "*""#, |row| {
        if let Response::MailboxData(MailboxDatum::List(entry)) = row
            && entry.name_attributes.contains(&NameAttribute::Trash)
        {
            if entry.name_attributes.contains(&NameAttribute::NoSelect) {
                return Err(Error("naver-trash-unavailable"));
            }
            targets.push(entry.name.to_string());
        }
        Ok(())
    })
    .await?;
    let [target] = targets.as_slice() else {
        return Err(Error("naver-trash-unavailable"));
    };
    Ok(target.clone())
}

async fn verified_move<S: AsyncRead + AsyncWrite + Unpin + Debug + Send>(
    s: &mut Session<S>,
    folder: &str,
    epoch: u32,
    uid: u32,
    digest: &str,
    internal_date: i64,
    max: usize,
) -> Result<()> {
    if !s.capabilities().await.map_err(imap_error)?.has_str("MOVE") {
        return Err(Error("naver-trash-unavailable"));
    }
    let target = trash_folder(s).await?;
    if target == folder {
        return Err(Error("naver-trash-unavailable"));
    }
    let before = snapshot(s.examine(&target).await.map_err(imap_error)?)?;
    // Naver can retain the source UID below the trash mailbox's existing UIDNEXT.
    let vacant_source_uid =
        uid < before.next_uid && search_uids(s, &format!("UID {uid}"), 1).await?.is_empty();
    select(s, folder, epoch, Access::Move).await?;
    verified_source(s, uid, digest, internal_date, max).await?;
    s.uid_mv(uid.to_string(), &target)
        .await
        .map_err(imap_error)?;
    // A tagged OK can also mean the source UID vanished. Verify the new destination receipt.
    let after = snapshot(s.examine(&target).await.map_err(imap_error)?)?;
    if before.epoch != after.epoch || after.next_uid < before.next_uid {
        return Err(Error("trash-write-uncertain"));
    }
    let assigned = before.next_uid..after.next_uid;
    let mut uids = Vec::new();
    if !assigned.is_empty() {
        let last = after.next_uid - 1;
        uids = search_uids(s, &format!("UID {}:{last}", before.next_uid), usize::MAX).await?;
        uids.retain(|n| assigned.contains(n));
    }
    if vacant_source_uid {
        uids.push(uid);
    }
    let mut matches = 0;
    for n in uids {
        if fetch(s, n, max)
            .await?
            .is_some_and(|m| m.internal_date == internal_date && hash(&m.raw) == digest)
        {
            matches += 1;
        }
    }
    if matches != 1 {
        return Err(Error("trash-write-uncertain"));
    }
    select(s, folder, epoch, Access::Examine)
        .await
        .map_err(|_| Error("trash-write-uncertain"))?;
    if !search_uids(s, &format!("UID {uid}"), 1).await?.is_empty() {
        return Err(Error("trash-write-uncertain"));
    }
    Ok(())
}

impl Source for Naver {
    async fn trashed_receipt(&mut self, uid: u32, digest: &str, date: i64) -> Result<Option<Mail>> {
        timed(async {
            let mut s = self.connect().await?;
            let trash = trash_folder(&mut s).await?;
            snapshot(s.examine(&trash).await.map_err(imap_error)?)?;
            Ok(fetch(&mut s, uid, self.max_bytes)
                .await?
                .filter(|m| m.internal_date == date && hash(&m.raw) == digest))
        })
        .await
    }

    async fn move_to_trash(
        &mut self,
        folder: &str,
        epoch: u32,
        uid: u32,
        digest: &str,
        internal_date: i64,
    ) -> Result<()> {
        timed(async {
            verified_move(
                &mut self.connect().await?,
                folder,
                epoch,
                uid,
                digest,
                internal_date,
                self.max_bytes,
            )
            .await
        })
        .await
    }
    async fn smart_folders(&mut self) -> Result<Vec<String>> {
        timed(async { list_smart_folders(&mut self.connect().await?).await }).await
    }
    async fn snapshot(&mut self, folder: &str) -> Result<Snapshot> {
        timed(async {
            let mut s = self.connect().await?;
            snapshot(s.examine(folder).await.map_err(imap_error)?)
        })
        .await
    }
    async fn unread_count(&mut self, folder: &str) -> Result<usize> {
        timed(async {
            let mut session = self.connect().await?;
            session.examine(folder).await.map_err(imap_error)?;
            Ok(session
                .uid_search("UNSEEN UNDELETED")
                .await
                .map_err(imap_error)?
                .len())
        })
        .await
    }
    async fn history(
        &mut self,
        folder: &str,
        boundary: Snapshot,
        visit: impl FnMut(u32, i64, bool) -> Result<()>,
    ) -> Result<u32> {
        let mut session = timed(self.connect()).await?;
        history_metadata(&mut session, folder, boundary, visit).await
    }
    async fn uids(&mut self, folder: &str, epoch: u32, start: u32, end: u32) -> Result<Vec<u32>> {
        timed(async {
            let mut s = self.connect().await?;
            select(&mut s, folder, epoch, Access::Examine).await?;
            let mut uids: Vec<_> = s
                .uid_search(format!("UID {start}:{end}"))
                .await
                .map_err(imap_error)?
                .into_iter()
                .filter(|uid| *uid >= start && *uid <= end)
                .collect();
            uids.sort_unstable();
            Ok(uids)
        })
        .await
    }
    async fn fetch(&mut self, folder: &str, epoch: u32, uid: u32) -> Result<Option<Mail>> {
        timed(async {
            let mut s = self.connect().await?;
            select(&mut s, folder, epoch, Access::Examine).await?;
            fetch(&mut s, uid, self.max_bytes).await
        })
        .await
    }
    async fn add_seen(
        &mut self,
        folder: &str,
        epoch: u32,
        uid: u32,
        digest: &str,
        internal_date: i64,
    ) -> Result<()> {
        timed(async {
            let mut s = self.connect().await?;
            verified_seen(
                &mut s,
                folder,
                epoch,
                uid,
                digest,
                internal_date,
                self.max_bytes,
            )
            .await
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        net::{TcpListener, TcpStream},
    };
    const INTERNAL_DATE: i64 = 1_794_445_200; // 12-Nov-2026 10:00:00 +0900, below.

    async fn session(
        script: Vec<(String, Vec<u8>)>,
    ) -> (Session<TcpStream>, tokio::task::JoinHandle<()>) {
        session_ending(script, Some("OK complete")).await
    }
    async fn session_ending(
        script: Vec<(String, Vec<u8>)>,
        last_status: Option<&'static str>,
    ) -> (Session<TcpStream>, tokio::task::JoinHandle<()>) {
        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let (socket, _) = server.accept().await.unwrap();
            let mut socket = BufReader::new(socket);
            socket
                .get_mut()
                .write_all(b"* OK synthetic IMAP\r\n")
                .await
                .unwrap();
            let mut script = script.into_iter().peekable();
            while let Some((expected, reply)) = script.next() {
                let mut line = String::new();
                socket.read_line(&mut line).await.unwrap();
                let (tag, command) = line.trim_end().split_once(' ').unwrap();
                assert_eq!(command, expected);
                socket.get_mut().write_all(&reply).await.unwrap();
                let status = if script.peek().is_some() {
                    Some("OK complete")
                } else {
                    last_status
                };
                let Some(status) = status else { return };
                socket
                    .get_mut()
                    .write_all(format!("{tag} {status}\r\n").as_bytes())
                    .await
                    .unwrap();
            }
            let mut rest = String::new();
            socket.read_line(&mut rest).await.unwrap();
            assert!(rest.is_empty(), "unexpected write after scripted commands");
        });
        let mut client = async_imap::Client::new(TcpStream::connect(addr).await.unwrap());
        client.read_response().await.unwrap();
        let s = client
            .login("synthetic", "fake-password")
            .await
            .map_err(|(e, _)| e)
            .unwrap();
        (s, task)
    }
    fn login() -> (String, Vec<u8>) {
        ("LOGIN \"synthetic\" \"fake-password\"".into(), vec![])
    }
    fn selection(command: &str, epoch: u32) -> (String, Vec<u8>) {
        (format!("{command} \"INBOX\""),format!("* FLAGS (\\Seen \\Flagged \\Deleted)\r\n* 1 EXISTS\r\n* 0 RECENT\r\n* OK [UIDVALIDITY {epoch}] epoch\r\n* OK [UIDNEXT 8] next\r\n* OK [PERMANENTFLAGS (\\Seen \\Flagged \\Deleted)] flags\r\n").into_bytes())
    }
    fn fetches(raw: &[u8], flags: &str) -> Vec<(String, Vec<u8>)> {
        let mut reply=format!("* 1 FETCH (UID 7 FLAGS ({flags}) INTERNALDATE \"12-Nov-2026 10:00:00 +0900\" BODY[] {{{}}}\r\n",raw.len()).into_bytes();
        reply.extend_from_slice(raw);
        reply.extend_from_slice(b")\r\n");
        vec![
            (
                "UID FETCH 7 (UID RFC822.SIZE)".into(),
                format!("* 1 FETCH (UID 7 RFC822.SIZE {})\r\n", raw.len()).into_bytes(),
            ),
            (
                "UID FETCH 7 (UID FLAGS INTERNALDATE BODY.PEEK[])".into(),
                reply,
            ),
        ]
    }

    #[tokio::test]
    async fn smart_folder_list_uses_only_selectable_receiving_folders_and_requires_completion() {
        let list = (r#"LIST "" "*""#.to_string(),
            b"* LIST () \"/\" \"SNS\"\r\n* LIST () \"/\" \"&zK2tbAC3rLDIHA-\"\r\n* LIST (\\Noselect) \"/\" \"&1QS4XLqowVg-\"\r\n* LIST (\\Trash) \"/\" \"&znTTmA-\"\r\n* LIST () \"/\" \"Private\"\r\n* LIST () \"/\" \"Private/SNS\"\r\n".to_vec());
        for (status, expected) in [
            (
                Some("OK complete"),
                Ok(vec![mailbox_name("청구·결제"), "SNS".into()]),
            ),
            (Some("NO incomplete"), Err(Error("imap-rejected"))),
            (None, Err(Error("network"))),
        ] {
            let (mut s, task) = session_ending(vec![login(), list.clone()], status).await;
            assert_eq!(list_smart_folders(&mut s).await, expected);
            drop(s);
            task.await.unwrap();
        }
    }

    #[tokio::test]
    async fn history_reads_only_metadata_below_the_original_uid_boundary() {
        let mut examined = selection("EXAMINE", 0);
        examined.1 =
            b"* 3 EXISTS\r\n* OK [UIDVALIDITY 0] epoch\r\n* OK [UIDNEXT 15] next\r\n".to_vec();
        let (mut s, task) = session(vec![
            login(), examined,
            ("UID FETCH 1:7 (UID FLAGS INTERNALDATE)".into(),
             b"* 1 FETCH (UID 2 FLAGS (\\Deleted) INTERNALDATE \"12-Nov-2026 10:00:00 +0900\")\r\n* 2 FETCH (UID 6 FLAGS (\\Seen) INTERNALDATE \"12-Nov-2026 10:00:00 +0900\")\r\n* 3 FETCH (UID 7 FLAGS () INTERNALDATE \"12-Nov-2026 10:00:00 +0900\")\r\n".to_vec()),
        ]).await;
        let boundary = Snapshot {
            epoch: 0,
            next_uid: 8,
            exists: 2,
        };
        let mut selected = Vec::new();
        history_metadata(&mut s, "INBOX", boundary, |uid, received, seen| {
            selected.push((uid, received, seen));
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(
            selected,
            [(6, INTERNAL_DATE, true), (7, INTERNAL_DATE, false)]
        );
        drop(s);
        task.await.unwrap();

        let (mut s, task) = session(vec![login(), selection("EXAMINE", 0)]).await;
        let regressed = Snapshot {
            next_uid: 9,
            ..boundary
        };
        assert_eq!(
            history_metadata(&mut s, "INBOX", regressed, |_, _, _| unreachable!()).await,
            Err(Error("uidnext-regressed"))
        );
        drop(s);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn incomplete_history_is_rejected_even_after_valid_rows() {
        for (ending, error) in [(Some("NO unavailable"), "imap-rejected"), (None, "network")] {
            let (mut s, task) = session_ending(vec![
                login(), selection("EXAMINE", 0),
                ("UID FETCH 1:7 (UID FLAGS INTERNALDATE)".into(),
                 b"* 1 FETCH (UID 7 FLAGS () INTERNALDATE \"12-Nov-2026 10:00:00 +0900\")\r\n".to_vec()),
            ], ending).await;
            let boundary = Snapshot {
                epoch: 0,
                next_uid: 8,
                exists: 1,
            };
            let mut rows = 0;
            let result = history_metadata(&mut s, "INBOX", boundary, |_, _, _| {
                rows += 1;
                Ok(())
            })
            .await;
            assert_eq!(rows, 1);
            assert_eq!(result, Err(Error(error)));
            drop(s);
            task.await.unwrap();
        }
    }

    #[tokio::test]
    async fn real_imap_parser_reads_with_peek_and_only_adds_seen() {
        for epoch in [0, 42] {
            let raw = include_bytes!("../tests/fixtures/korean-multipart.eml");
            let mut script = vec![login(), selection("EXAMINE", epoch)];
            script.extend(fetches(raw, "\\Flagged"));
            script.push(selection("SELECT", epoch));
            script.extend(fetches(raw, "\\Flagged"));
            script.push(("UID STORE 7 +FLAGS.SILENT (\\Seen)".into(), vec![]));
            let (mut s, task) = session(script).await;
            select(&mut s, "INBOX", epoch, Access::Examine)
                .await
                .unwrap();
            let mail = fetch(&mut s, 7, 25_000_000).await.unwrap().unwrap();
            assert_eq!(mail.raw, raw);
            assert!(!mail.seen);
            assert_eq!(mail.internal_date, INTERNAL_DATE);
            verified_seen(
                &mut s,
                "INBOX",
                epoch,
                7,
                &hash(raw),
                mail.internal_date,
                25_000_000,
            )
            .await
            .unwrap();
            drop(s);
            task.await.unwrap();
        }
    }

    #[tokio::test]
    async fn move_verifies_the_same_uid_and_a_new_receipt_in_the_special_trash() {
        let raw = include_bytes!("../tests/fixtures/korean-multipart.eml");
        let caps = (
            "CAPABILITY".into(),
            b"* CAPABILITY IMAP4rev1 MOVE SPECIAL-USE\r\n".to_vec(),
        );
        let list = (
            r#"LIST "" "*""#.to_owned(),
            b"* LIST () \"/\" \"Trash\"\r\n* LIST (\\Trash) \"/\" \"Deleted Mail\"\r\n".to_vec(),
        );
        let trash = |next| {
            (
                r#"EXAMINE "Deleted Mail""#.to_owned(),
                format!("* OK [UIDVALIDITY 0] epoch\r\n* OK [UIDNEXT {next}] next\r\n")
                    .into_bytes(),
            )
        };
        for after in [7, 8] {
            let mut script = vec![
                login(),
                caps.clone(),
                list.clone(),
                trash(7),
                selection("SELECT", 0),
            ];
            script.extend(fetches(raw, ""));
            script.push((r#"UID MOVE 7 "Deleted Mail""#.into(), vec![]));
            script.push(trash(after));
            if after == 8 {
                script.push(("UID SEARCH UID 7:7".into(), b"* SEARCH 7\r\n".to_vec()));
                script.extend(fetches(raw, ""));
                script.push(selection("EXAMINE", 0));
                script.push(("UID SEARCH UID 7".into(), b"* SEARCH\r\n".to_vec()));
            }
            let (mut s, task) = session(script).await;
            let result =
                verified_move(&mut s, "INBOX", 0, 7, &hash(raw), INTERNAL_DATE, 25_000_000).await;
            assert_eq!(
                result,
                if after == 8 {
                    Ok(())
                } else {
                    Err(Error("trash-write-uncertain"))
                }
            );
            drop(s);
            task.await.unwrap();
        }
        for (present_before, same_content, still_in_source) in [
            (false, true, false),
            (true, true, false),
            (false, false, false),
            (false, true, true),
        ] {
            let lookup = |present| {
                let found = if present { " 7" } else { "" };
                (
                    "UID SEARCH UID 7".into(),
                    format!("* SEARCH{found}\r\n").into_bytes(),
                )
            };
            let mut script = vec![
                login(),
                caps.clone(),
                list.clone(),
                trash(100),
                lookup(present_before),
                selection("SELECT", 0),
            ];
            script.extend(fetches(raw, ""));
            script.push((r#"UID MOVE 7 "Deleted Mail""#.into(), vec![]));
            script.push(trash(100));
            if !present_before {
                let content: &[u8] = if same_content { raw } else { b"changed" };
                script.extend(fetches(content, ""));
                if same_content {
                    script.push(selection("EXAMINE", 0));
                    script.push(lookup(still_in_source));
                }
            }
            let (mut s, task) = session(script).await;
            let result =
                verified_move(&mut s, "INBOX", 0, 7, &hash(raw), INTERNAL_DATE, 25_000_000).await;
            assert_eq!(
                result,
                if !present_before && same_content && !still_in_source {
                    Ok(())
                } else {
                    Err(Error("trash-write-uncertain"))
                }
            );
            drop(s);
            task.await.unwrap();
        }
        let mut script = vec![login(), caps, list, trash(7), selection("SELECT", 0)];
        script.extend(fetches(raw, ""));
        let (mut s, task) = session(script).await;
        assert_eq!(
            verified_move(
                &mut s,
                "INBOX",
                0,
                7,
                &hash(raw),
                INTERNAL_DATE + 1,
                25_000_000
            )
            .await,
            Err(Error("source-content-changed"))
        );
        drop(s);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn no_move_capability_or_no_unambiguous_trash_issues_no_move() {
        let caps = |extensions: &str| {
            (
                "CAPABILITY".into(),
                format!("* CAPABILITY IMAP4rev1 {extensions}\r\n").into_bytes(),
            )
        };
        for script in [
            vec![login(), caps("UIDPLUS")],
            vec![
                login(),
                caps("MOVE"),
                (
                    r#"LIST "" "*""#.into(),
                    b"* LIST (\\Trash) \"/\" TrashA\r\n* LIST (\\Trash) \"/\" TrashB\r\n".to_vec(),
                ),
            ],
        ] {
            let (mut s, task) = session(script).await;
            assert_eq!(
                verified_move(&mut s, "INBOX", 0, 7, "unused", INTERNAL_DATE, 10).await,
                Err(Error("naver-trash-unavailable"))
            );
            drop(s);
            task.await.unwrap();
        }
    }

    #[tokio::test]
    async fn rejected_or_interrupted_seen_store_is_not_counted_as_success() {
        let raw = include_bytes!("../tests/fixtures/korean-multipart.eml");
        for (reply, expected) in [(Some("NO read only"), "imap-rejected"), (None, "network")] {
            let mut script = vec![login(), selection("SELECT", 0)];
            script.extend(fetches(raw, ""));
            script.push(("UID STORE 7 +FLAGS.SILENT (\\Seen)".into(), vec![]));
            let (mut s, task) = session_ending(script, reply).await;
            assert_eq!(
                verified_seen(&mut s, "INBOX", 0, 7, &hash(raw), INTERNAL_DATE, 25_000_000).await,
                Err(Error(expected))
            );
            drop(s);
            task.await.unwrap();
        }
    }

    #[tokio::test]
    async fn epoch_change_and_changed_body_prevent_store_on_the_wire() {
        let raw = include_bytes!("../tests/fixtures/korean-multipart.eml");
        for (expected, actual) in [(42, 43), (0, 42), (42, 0)] {
            let (mut s, task) = session(vec![login(), selection("SELECT", actual)]).await;
            assert_eq!(
                verified_seen(
                    &mut s,
                    "INBOX",
                    expected,
                    7,
                    &hash(raw),
                    INTERNAL_DATE,
                    25_000_000
                )
                .await,
                Err(Error("uidvalidity-changed"))
            );
            drop(s);
            task.await.unwrap();
        }
        let mut script = vec![login(), selection("SELECT", 42)];
        script.extend(fetches(raw, ""));
        let (mut s, task) = session(script).await;
        assert_eq!(
            verified_seen(
                &mut s,
                "INBOX",
                42,
                7,
                "wrong-hash",
                INTERNAL_DATE,
                25_000_000
            )
            .await,
            Err(Error("source-content-changed"))
        );
        drop(s);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn deleted_source_is_not_marked_and_size_checked_before_body() {
        let raw = include_bytes!("../tests/fixtures/korean-multipart.eml");
        let mut script = vec![login(), selection("SELECT", 42)];
        script.extend(fetches(raw, "\\Deleted"));
        let (mut s, task) = session(script).await;
        assert_eq!(
            verified_seen(
                &mut s,
                "INBOX",
                42,
                7,
                &hash(raw),
                INTERNAL_DATE,
                25_000_000
            )
            .await,
            Err(Error("source-missing"))
        );
        drop(s);
        task.await.unwrap();
        let mut script = vec![login()];
        script.push(fetches(raw, "").remove(0));
        let (mut s, task) = session(script).await;
        assert_eq!(
            fetch(&mut s, 7, 1).await.err(),
            Some(Error("message-too-large"))
        );
        drop(s);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn truncated_body_is_rejected_even_with_valid_imap_literal() {
        let raw = include_bytes!("../tests/fixtures/korean-multipart.eml");
        let mut commands = fetches(raw, "");
        commands[0].1 =
            format!("* 1 FETCH (UID 7 RFC822.SIZE {})\r\n", raw.len() + 20).into_bytes();
        let mut script = vec![login()];
        script.extend(commands);
        let (mut s, task) = session(script).await;
        assert_eq!(
            fetch(&mut s, 7, 25_000_000).await.err(),
            Some(Error("incomplete-source-body"))
        );
        drop(s);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn zero_epoch_is_preserved_but_missing_metadata_is_rejected() {
        for (reply, valid) in [
            (
                "* OK [UIDVALIDITY 0] epoch\r\n* OK [UIDNEXT 8] next\r\n",
                true,
            ),
            ("* OK [UIDNEXT 8] next\r\n", false),
            ("* OK [UIDVALIDITY 0] epoch\r\n", false),
            (
                "* OK [UIDVALIDITY 0] epoch\r\n* OK [UIDNEXT 0] next\r\n",
                false,
            ),
        ] {
            let (mut s, task) = session(vec![
                login(),
                ("EXAMINE \"INBOX\"".into(), reply.as_bytes().to_vec()),
            ])
            .await;
            let result = snapshot(s.examine("INBOX").await.unwrap());
            if valid {
                let value = result.unwrap();
                assert_eq!((value.epoch, value.next_uid), (0, 8));
            } else {
                assert_eq!(result.err(), Some(Error("imap-missing-uid-metadata")));
            }
            drop(s);
            task.await.unwrap();
        }
    }

    #[tokio::test]
    async fn reused_zero_epoch_uid_with_identical_bytes_and_new_date_never_stores() {
        let raw = include_bytes!("../tests/fixtures/korean-multipart.eml");
        let mut script = vec![login(), selection("SELECT", 0)];
        script.extend(fetches(raw, ""));
        let (mut s, task) = session(script).await;
        assert_eq!(
            verified_seen(
                &mut s,
                "INBOX",
                0,
                7,
                &hash(raw),
                INTERNAL_DATE - 1,
                25_000_000
            )
            .await,
            Err(Error("source-content-changed"))
        );
        drop(s);
        task.await.unwrap();
    }
}

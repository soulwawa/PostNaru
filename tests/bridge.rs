use postnaru::{
    config::{Config, GmailTransport, InitialImport, SMART_FOLDERS, mailbox_name},
    engine,
    error::{Error, Result},
    gmail::{Destination, Message, OriginalLocation, marked, owned},
    hash,
    source::{Mail, Snapshot, Source},
    state::{self, Job, State},
};
use std::{
    collections::{BTreeMap, HashSet},
    path::PathBuf,
};

const MIME: &[u8] = include_bytes!("fixtures/korean-multipart.eml");
const START: i64 = 1_800_000_000;

#[derive(Default)]
struct FakeSource {
    folders: BTreeMap<String, (u32, u32)>,
    mail: BTreeMap<(String, u32), Mail>,
    writes: Vec<(String, u32)>,
    after_snapshot: Option<Mail>,
    snapshots_before_change: usize,
    toggle_seen_on_snapshot: Vec<u32>,
    unavailable_incoming: Option<(String, Error)>,
    error: Option<Error>,
    lost_store: bool,
    fail_before_write: Option<Error>,
    fail_store_commit: Option<PathBuf>,
    fail_fetch_uid: Option<u32>,
    search_error: Option<Error>,
    history_calls: usize,
    reverse_next_history: bool,
    unread_calls: usize,
}
impl FakeSource {
    fn add(&mut self, folder: &str, mail: Mail) -> u32 {
        let f = self.folders.entry(folder.into()).or_insert((1, 1));
        let uid = f.1;
        f.1 += 1;
        self.mail.insert((folder.into(), uid), mail);
        uid
    }
    fn check(&self, folder: &str, epoch: u32) -> Result<()> {
        if let Some(e) = self.error {
            return Err(e);
        }
        if self.folders.get(folder).unwrap().0 != epoch {
            return Err(Error("uidvalidity-changed"));
        }
        Ok(())
    }
}
impl Source for FakeSource {
    async fn trash_name(&mut self) -> Result<String> {
        self.error.map_or_else(|| Ok("Trash".into()), Err)
    }
    async fn receipt_counts(
        &mut self,
        folder: &str,
        epoch: u32,
        dates: &HashSet<i64>,
        mut pulse: impl FnMut() -> Result<()>,
    ) -> Result<postnaru::source::ReceiptCounts> {
        pulse()?;
        if let Some(e) = self.search_error {
            return Err(e);
        }
        self.check(folder, epoch)?;
        let mut counts = postnaru::source::ReceiptCounts::new();
        for ((name, _), mail) in &self.mail {
            if name == folder && dates.contains(&mail.internal_date) {
                *counts
                    .entry((mail.internal_date, hash(&mail.raw)))
                    .or_default() += 1;
            }
        }
        Ok(counts)
    }
    async fn trashed_receipt(&mut self, uid: u32, digest: &str, date: i64) -> Result<Option<Mail>> {
        Ok(self
            .mail
            .get(&("Trash".into(), uid))
            .filter(|m| m.internal_date == date && hash(&m.raw) == digest)
            .cloned())
    }
    async fn move_to_trash(
        &mut self,
        folder: &str,
        epoch: u32,
        uid: u32,
        digest: &str,
        date: i64,
        before_write: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        self.check(folder, epoch)?;
        let key = (folder.to_owned(), uid);
        let mail = self.mail.get(&key).ok_or(Error("source-missing"))?;
        if hash(&mail.raw) != digest || mail.internal_date != date {
            return Err(Error("source-content-changed"));
        }
        if let Some(e) = self.fail_before_write.take() {
            return Err(e);
        }
        before_write()?;
        let mail = self.mail.remove(&key).unwrap();
        self.add("Trash", mail);
        if self.lost_store {
            self.lost_store = false;
            return Err(Error("network"));
        }
        Ok(())
    }
    async fn smart_folders(&mut self) -> Result<Vec<String>> {
        Ok(SMART_FOLDERS
            .map(mailbox_name)
            .into_iter()
            .filter(|name| self.folders.contains_key(name))
            .collect())
    }
    async fn incoming_snapshot(&mut self, folder: &str) -> Result<Snapshot> {
        if let Some((name, error)) = &self.unavailable_incoming
            && name == folder
        {
            return Err(*error);
        }
        self.snapshot(folder).await
    }
    async fn snapshot(&mut self, folder: &str) -> Result<Snapshot> {
        if let Some(e) = self.error {
            return Err(e);
        }
        let (epoch, next_uid) = *self.folders.entry(folder.into()).or_insert((1, 1));
        let exists = self.mail.keys().filter(|(name, _)| name == folder).count() as u32;
        if self.snapshots_before_change > 0 {
            self.snapshots_before_change -= 1;
        } else {
            if let Some(mail) = self.after_snapshot.take() {
                self.add(folder, mail);
            }
            for uid in std::mem::take(&mut self.toggle_seen_on_snapshot) {
                let mail = self.mail.get_mut(&(folder.into(), uid)).unwrap();
                mail.seen = !mail.seen;
            }
        }
        Ok(Snapshot {
            epoch,
            next_uid,
            exists,
        })
    }
    async fn uids(&mut self, folder: &str, epoch: u32, start: u32, end: u32) -> Result<Vec<u32>> {
        if let Some(error) = self.search_error {
            return Err(error);
        }
        self.check(folder, epoch)?;
        Ok(self
            .mail
            .keys()
            .filter_map(|(f, u)| (f == folder && *u >= start && *u <= end).then_some(*u))
            .collect())
    }
    async fn unread_count(&mut self, folder: &str) -> Result<usize> {
        self.unread_calls += 1;
        self.snapshot(folder).await?;
        Ok(self
            .mail
            .iter()
            .filter(|((f, _), item)| f == folder && !item.seen)
            .count())
    }
    async fn history(
        &mut self,
        folder: &str,
        boundary: Snapshot,
        mut visit: impl FnMut(u32, i64, bool) -> Result<()>,
    ) -> Result<u32> {
        self.history_calls += 1;
        self.check(folder, boundary.epoch)?;
        let mut rows: Vec<_> = self.mail.iter().collect();
        if std::mem::take(&mut self.reverse_next_history) {
            rows.reverse();
        }
        for ((name, uid), mail) in rows {
            if name == folder && *uid < boundary.next_uid {
                if self.fail_fetch_uid == Some(*uid) {
                    return Err(Error("network"));
                }
                visit(*uid, mail.internal_date, mail.seen)?;
            }
        }
        Ok(self.folders[folder].1)
    }
    async fn fetch(&mut self, folder: &str, epoch: u32, uid: u32) -> Result<Option<Mail>> {
        self.check(folder, epoch)?;
        if self.fail_fetch_uid == Some(uid) {
            return Err(Error("network"));
        }
        Ok(self.mail.get(&(folder.into(), uid)).cloned())
    }
    async fn add_seen(
        &mut self,
        folder: &str,
        epoch: u32,
        uid: u32,
        digest: &str,
        internal_date: i64,
        before_write: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        self.check(folder, epoch)?;
        let mail = self
            .mail
            .get_mut(&(folder.into(), uid))
            .ok_or(Error("source-missing"))?;
        if hash(&mail.raw) != digest || mail.internal_date != internal_date {
            return Err(Error("source-content-changed"));
        }
        if let Some(e) = self.fail_before_write.take() {
            return Err(e);
        }
        before_write()?;
        mail.seen = true;
        self.writes.push((folder.into(), uid));
        if let Some(path) = self.fail_store_commit.take() {
            rusqlite::Connection::open(path)?.execute_batch("CREATE TRIGGER fail_read_commit BEFORE UPDATE ON events WHEN NEW.stage='done' BEGIN SELECT RAISE(ABORT,'injected'); END;")?;
        }
        if self.lost_store {
            self.lost_store = false;
            return Err(Error("network"));
        }
        Ok(())
    }
}
#[derive(Default)]
struct FakeGmail {
    mail: BTreeMap<String, Message>,
    flag_batch: usize,
    first_flag_reply: Option<Result<Option<Message>>>,
    inserts: usize,
    insert_dates: Vec<i64>,
    labels: usize,
    insert_labels: Vec<Option<String>>,
    recovery_labels: Vec<Option<String>>,
    lose_response: bool,
    merge_sent: bool,
    reject_before_insert: Option<Error>,
    append_error: Option<Error>,
    attempts: usize,
    lose_write_without_delivery: bool,
    error: Option<Error>,
    fail_commit: Option<PathBuf>,
    identity: String,
    hang_insert: bool,
    label_error: Option<Error>,
    original_search_error: Option<Error>,
    link_label_error: Option<Error>,
    originals: BTreeMap<Vec<u8>, String>,
    linked_labels: BTreeMap<String, String>,
    inventories: usize,
    restore_on_inventory: Option<(usize, String)>,
    timeout_trash_header: Option<String>,
}
impl FakeGmail {
    fn existing(&mut self, id: &str, source: &[u8], seen: bool) {
        self.originals.insert(source.to_vec(), id.to_owned());
        self.mail.insert(id.into(), Message {
            id: id.into(), seen, trash: false, deleted: false, spam: false, sent: false, missing_label: false,
            raw: Some([b"Delivered-To: older@example.invalid\r\nX-Forwarded-Encrypted: trace\r\nReceived: trace\r\n".as_slice(), source].concat()),
        });
    }
}
impl Destination for FakeGmail {
    async fn trash_ids(&mut self, header: Option<&str>) -> Result<HashSet<String>> {
        if header.is_some() && header == self.timeout_trash_header.as_deref() {
            tokio::time::sleep(std::time::Duration::from_millis(1600)).await;
            return Err(Error("network-timeout"));
        }
        if header.is_none() {
            self.inventories += 1;
            if let Some((count, id)) = &self.restore_on_inventory
                && *count == self.inventories
            {
                self.mail.get_mut(id).unwrap().trash = false;
            }
        }
        Ok(self
            .mail
            .values()
            .filter(|m| {
                header.map_or(m.trash, |h| {
                    m.raw
                        .as_ref()
                        .is_some_and(|raw| raw.windows(h.len()).any(|w| w == h.as_bytes()))
                })
            })
            .map(|m| m.id.clone())
            .collect())
    }
    async fn identity(&mut self) -> Result<String> {
        Ok(if self.identity.is_empty() {
            "synthetic@gmail.com".into()
        } else {
            self.identity.clone()
        })
    }
    async fn label(&mut self, name: &str) -> Result<String> {
        self.labels += 1;
        if let Some(e) = self.label_error {
            return Err(e);
        }
        Ok(name.into())
    }
    async fn insert_with_intent(
        &mut self,
        mail: &Mail,
        label: Option<&str>,
        before_write: impl FnOnce() -> Result<()>,
    ) -> Result<String> {
        if let Some(error) = self.reject_before_insert {
            return Err(error);
        }
        before_write()?;
        self.attempts += 1;
        if let Some(e) = self.append_error {
            return Err(e);
        }
        if self.hang_insert {
            std::future::pending::<()>().await;
        }
        if self.lose_write_without_delivery {
            return Err(Error("network"));
        }
        self.inserts += 1;
        self.insert_dates.push(mail.internal_date);
        self.insert_labels.push(label.map(str::to_owned));
        if self.merge_sent {
            return Err(Error("copy-content-unverified"));
        }
        let id = format!("new{}", self.inserts);
        self.mail.insert(
            id.clone(),
            Message {
                id: id.clone(),
                seen: mail.seen,
                trash: false,
                deleted: false,
                spam: false,
                sent: false,
                missing_label: false,
                raw: Some(mail.raw.clone()),
            },
        );
        if let Some(path) = self.fail_commit.take() {
            rusqlite::Connection::open(path)?.execute_batch("CREATE TRIGGER fail_copy_commit BEFORE UPDATE ON copies WHEN NEW.stage='done' BEGIN SELECT RAISE(ABORT,'injected'); END;")?;
        }
        if self.lose_response {
            self.lose_response = false;
            return Err(Error("network"));
        }
        Ok(id)
    }
    fn flag_batch_size(&self) -> usize {
        self.flag_batch.max(1)
    }
    async fn get(&mut self, id: &str, raw: bool) -> Result<Option<Message>> {
        if !raw && let Some(reply) = self.first_flag_reply.take() {
            return reply;
        }
        if let Some(e) = self.error {
            return Err(e);
        }
        Ok(self.mail.get(id).cloned())
    }
    async fn reconcile(&mut self, job: &Job, label: Option<&str>) -> Result<Vec<Message>> {
        self.recovery_labels.push(label.map(str::to_owned));
        if let Some(e) = self.error {
            return Err(e);
        }
        Ok(self
            .mail
            .values()
            .filter(|m| {
                m.raw
                    .as_ref()
                    .is_some_and(|raw| owned(raw, &job.operation, &job.digest))
            })
            .cloned()
            .collect())
    }
    async fn find_original(
        &mut self,
        source: &[u8],
        location: OriginalLocation,
    ) -> Result<Option<Message>> {
        if let Some(e) = self.original_search_error {
            return Err(e);
        }
        Ok(self
            .originals
            .get(source)
            .and_then(|id| self.mail.get(id))
            .filter(|m| match location {
                OriginalLocation::Historical => true,
                OriginalLocation::SentInbox => m.sent && !m.trash,
                OriginalLocation::SentTrash => m.sent && m.trash,
            })
            .cloned())
    }
    async fn complete_copy_label(&mut self, job: &Job, label: &str) -> Result<()> {
        let id = job.gmail_id.as_deref().unwrap();
        let mail = self
            .mail
            .get_mut(id)
            .ok_or(Error("copy-label-outside-inbox"))?;
        assert!(owned(
            mail.raw.as_ref().unwrap(),
            &job.operation,
            &job.digest
        ));
        if let Some(e) = self.label_error {
            return Err(e);
        }
        mail.missing_label = false;
        self.linked_labels.insert(id.into(), label.into());
        Ok(())
    }
    async fn label_original(
        &mut self,
        id: &str,
        _: &[u8],
        label: Option<&str>,
        _: bool,
    ) -> Result<()> {
        if !self.mail.contains_key(id) {
            return Err(Error("existing-link-unavailable"));
        }
        if let Some(label) = label {
            self.linked_labels.insert(id.to_owned(), label.to_owned());
            if let Some(e) = self.link_label_error.or(self.label_error) {
                return Err(e);
            }
        }
        Ok(())
    }
}
fn mail(seen: bool, date: i64) -> Mail {
    Mail {
        raw: MIME.to_vec(),
        seen,
        internal_date: date,
    }
}
struct Rig {
    dir: tempfile::TempDir,
    config: Config,
    state: State,
    source: FakeSource,
    gmail: FakeGmail,
}
impl Rig {
    async fn new() -> Self {
        Self::with_epoch(1).await
    }
    async fn with_epoch(epoch: u32) -> Self {
        let mut r = Self::inactive();
        r.source.add("INBOX", mail(false, START - 500));
        r.source.folders.get_mut("INBOX").unwrap().0 = epoch;
        r.activate(START).await.unwrap();
        r
    }
    fn inactive() -> Self {
        Self::inactive_with_transport(GmailTransport::Api)
    }
    fn inactive_with_transport(gmail_transport: GmailTransport) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            naver_account: "synthetic@naver.com".into(),
            gmail_account: "synthetic@gmail.com".into(),
            folders: vec!["INBOX".into()],
            smart_folders: false,
            extra_folders: vec![],
            gmail_label: "PostNaru".into(),
            gmail_label_override: None,
            state_dir: dir.path().join("state"),
            naver_password_file: Some(dir.path().join("password")),
            gmail_oauth_file: dir.path().join("oauth"),
            gmail_transport,
            gmail_password_file: (gmail_transport == GmailTransport::Imap)
                .then(|| dir.path().join("gmail-password")),
            poll_seconds: 60,
            max_copies_per_cycle: 25,
            max_message_bytes: 25_000_000,
            initial_import: Default::default(),
            sync_existing_read: false,
            trash: Default::default(),
        };
        state::prepare_dir(&config.state_dir).unwrap();
        let state = State::create(&config.state_dir, &config).unwrap();
        Self {
            dir,
            config,
            state,
            source: FakeSource::default(),
            gmail: FakeGmail::default(),
        }
    }
    async fn activate(&mut self, time: i64) -> Result<()> {
        engine::activate(&self.state, &mut self.source, &self.config, time).await
    }
    async fn first_start(&mut self, answers: &str) -> (Result<()>, String) {
        self.wizard(answers, false).await
    }
    async fn wizard(&mut self, answers: &str, edit_saved: bool) -> (Result<()>, String) {
        let mut screen = Vec::new();
        let mut keys = answers.chars().map(|c| match c {
            '\n' => console::Key::Enter,
            '↑' => console::Key::ArrowUp,
            '↓' => console::Key::ArrowDown,
            '←' => console::Key::ArrowLeft,
            '→' => console::Key::ArrowRight,
            '\x1b' => console::Key::Escape,
            '\x03' => console::Key::CtrlC,
            '\x7f' => console::Key::Backspace,
            _ => console::Key::Char(c),
        });
        let mut read = || keys.next().ok_or(std::io::ErrorKind::UnexpectedEof.into());
        let result = if edit_saved {
            postnaru::onboarding::configure(
                &mut self.source,
                &mut self.gmail,
                &self.config,
                Some(&self.state),
                &mut read,
                &mut screen,
            )
            .await
        } else {
            postnaru::onboarding::first_start(
                &mut self.source,
                &mut self.gmail,
                &self.config,
                &mut read,
                &mut screen,
            )
            .await
        };
        // Compare the text on each row independently of terminal column padding.
        let text = String::from_utf8(screen).unwrap();
        let rows = text
            .lines()
            .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
            .collect::<Vec<_>>();
        (result, rows.join("\n"))
    }
    async fn cycle(&mut self, time: i64) -> Result<engine::Report> {
        engine::cycle(
            &mut self.state,
            &mut self.source,
            &mut self.gmail,
            &self.config,
            time,
            self.config.max_copies_per_cycle,
        )
        .await
    }
    fn count(&self, table: &str, condition: &str) -> i64 {
        self.state
            .db
            .query_row(
                &format!("SELECT count(*) FROM {table} WHERE {condition}"),
                [],
                |r| r.get(0),
            )
            .unwrap()
    }
    fn reopen(&mut self) {
        self.state = State::open(&self.config.state_dir, &self.config, false).unwrap();
    }
    fn healthy(&self) -> bool {
        let path = self.dir.path().join("health.toml");
        std::fs::write(&path, toml::to_string(&self.config).unwrap()).unwrap();
        let _lock = state::lock(&self.config.state_dir).unwrap();
        std::process::Command::new(env!("CARGO_BIN_EXE_postnaru"))
            .arg("--config")
            .arg(path)
            .arg("health")
            .env_clear()
            .output()
            .unwrap()
            .status
            .success()
    }
}

#[tokio::test]
async fn editing_omits_retired_folders_but_does_not_swallow_connection_errors() {
    let mut r = Rig::inactive();
    let saved = ["INBOX".to_owned(), "OldFolder".to_owned()];
    r.config.folders = saved.to_vec();
    r.first_start("\n\n→\n").await.0.unwrap();
    r.config.folders.pop();
    for code in [
        "naver-folder-unavailable",
        "naver-folder-not-receiving",
        "network",
    ] {
        r.source.unavailable_incoming = Some(("OldFolder".into(), Error(code)));
        let (result, screen) = r.wizard("q", true).await;
        let expected = if code == "network" {
            code
        } else {
            "onboarding-cancelled"
        };
        assert_eq!(result, Err(Error(expected)));
        assert!(!screen.contains("OldFolder"));
        assert_eq!(r.state.confirmed_folders().unwrap().unwrap(), saved);
    }
}

#[tokio::test]
async fn first_start_saves_only_the_confirmed_folders_and_range_across_restart() {
    let mut r = Rig::inactive();
    let bills = mailbox_name("청구·결제");
    let promo = mailbox_name("프로모션");
    let before = postnaru::now() - 120;
    r.config.smart_folders = true;
    r.config.initial_import = InitialImport::Unread;
    r.source.add("INBOX", mail(false, before));
    r.source.add(&bills, mail(false, before));
    r.source.add(&promo, mail(false, before));
    r.source.add(&promo, mail(true, before + 1));
    r.source.folders.get_mut(&promo).unwrap().0 = 0;

    let (result, screen) = r.first_start("0\n1,3,3\n\nR\n3\n3\n0\n1\n시작\n").await;
    result.unwrap();
    assert!(screen.contains("목록에 있는 번호"));
    assert!(screen.contains("3. 프로모션 1통"));
    assert!(screen.contains("이번에 처리할 메일 합계 2통"));
    assert!(screen.contains("최근 1통"));
    assert!(screen.contains("이번에 처리할 메일 합계 1통"));
    assert_eq!(
        r.state.confirmed_folders().unwrap().unwrap(),
        [promo.as_str()]
    );
    assert_eq!(
        r.state.get("onboarding_import").unwrap().as_deref(),
        Some(r#"{"count":1}"#)
    );
    assert_eq!(r.count("copies", "uid=2 AND stage='pending'"), 1);
    assert!(r.source.writes.is_empty());

    let after = r.state.folder(&promo).unwrap().unwrap().activated + 1;
    assert_eq!(r.cycle(after).await.unwrap().copied, 1);
    assert!(r.gmail.mail["new1"].seen);
    r.reopen();
    r.source.add("INBOX", mail(false, after));
    r.source.add("SNS", mail(false, after));
    r.source.add(&promo, mail(false, after));
    assert_eq!(r.cycle(after + 1).await.unwrap().copied, 1);
    assert_eq!(r.cycle(after + 2).await.unwrap().copied, 0);
    assert_eq!(r.state.confirmed_folders().unwrap().unwrap(), [promo]);
    assert_eq!(r.count("copies", "stage='done'"), 2);
}

#[tokio::test]
async fn cancelling_or_losing_input_never_activates_a_fresh_install() {
    let mut r = Rig::inactive();
    r.config.state_dir = r.dir.path().join("fresh");
    state::prepare_dir(&r.config.state_dir).unwrap();
    for answers in [
        "",
        "q\n",
        "\n",
        "\n3\n취소\n",
        "\n\n",
        "\n\n\n",
        "\n\n→",
        "\n\n→←\n",
        "\n\n→\x1b",
        "\n\n→\x03",
        "\n\n→\x04",
        "\n\n→↑S\n\n",
        "\n\n→→↑Draft\x03",
        "\n\nL↓\nUnconfirmed\nq",
        "1\n2\nyes\nQ\n",
    ] {
        assert_eq!(
            r.first_start(answers).await.0,
            Err(Error("onboarding-cancelled"))
        );
        assert!(!r.config.state_dir.join("identity").exists());
        assert!(!r.config.state_dir.join("postnaru.db").exists());
    }
    assert!(r.source.writes.is_empty());
}

#[tokio::test]
async fn label_drafts_only_apply_after_start_and_are_used_after_reopening() {
    let invalid = "a".repeat(101);
    for (edit, label) in [
        (String::new(), Some("PostNaru")),
        (format!("L↓\n{invalid}\nNaver_2\n"), Some("Naver_2")),
        ("↑Naver\n".to_owned(), Some("Naver")),
        ("→↑LSQ\n".to_owned(), Some("LSQ")),
        ("→→↑→_2\n".to_owned(), Some("PostNaru_2")),
        ("↑Draft\x1b".to_owned(), Some("PostNaru")),
        ("↑\x7f\n".to_owned(), None),
        ("↑\x7f\n↑Q↓".to_owned(), Some("Q")),
        ("↑\n↓↓\n".to_owned(), None),
        ("L↓↓\nL↑↑\n".to_owned(), Some("PostNaru")),
        ("L↓\nQ\n".to_owned(), Some("Q")),
    ] {
        let mut r = Rig::inactive();
        let (result, screen) = r.first_start(&format!("\n\n{edit}→\n")).await;
        result.unwrap();
        assert!(screen.contains("Gmail 라벨"));
        if edit.contains(&invalid) {
            assert!(screen.contains("100바이트 이내"));
        }
        r.reopen();
        assert_eq!(
            r.state.get("gmail_label").unwrap().as_deref(),
            Some(label.unwrap_or(""))
        );
        let time = r.state.folder("INBOX").unwrap().unwrap().activated + 1;
        r.source.add("INBOX", mail(false, time));
        r.cycle(time + 1).await.unwrap();
        assert_eq!(r.gmail.insert_labels, [label.map(str::to_owned)]);
    }
}

#[tokio::test]
async fn unread_onboarding_includes_unconfirmed_mail_and_recovers_existing_original() {
    let mut r = Rig::inactive();
    r.config.smart_folders = true;
    r.config.initial_import = InitialImport::Unread;
    r.config.max_copies_per_cycle = 1;
    let now = postnaru::now();
    for i in 1..=3 {
        r.source.add("INBOX", mail(false, now - 30 + i));
    }
    r.source.folders.get_mut("INBOX").unwrap().0 = 0;
    r.source.add("SNS", mail(false, now - 20));
    r.first_start("\n\n→\n").await.0.unwrap();
    assert_eq!(r.cycle(now + 1).await.unwrap().copied, 1);
    r.gmail.lose_response = true;
    r.cycle(now + 2).await.unwrap();
    let receipt = r
        .state
        .jobs("stage='in_flight'", i64::MAX)
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(receipt.folder, "INBOX");

    for _ in 0..2 {
        State::reset_onboarding(&r.config.state_dir, &r.config).unwrap();
    }
    assert!(!State::already_active(&r.config.state_dir, &r.config).unwrap());
    assert!(r.state.status(false).unwrap().onboarding_required);
    assert_eq!(
        r.cycle(now + 3).await.err(),
        Some(Error("onboarding-confirmation-required"))
    );
    assert_eq!(
        State::open(&r.config.state_dir, &r.config, false).err(),
        Some(Error("onboarding-confirmation-required"))
    );
    assert_eq!(
        r.activate(now + 3).await,
        Err(Error("onboarding-confirmation-required"))
    );
    assert_eq!(
        r.first_start("1\n\nL↓↓\nq").await.0,
        Err(Error("onboarding-cancelled"))
    );
    assert_eq!(r.count("copies", "stage='pending'"), 2);
    assert_eq!(r.state.copy_label(&r.config).unwrap(), "PostNaru");

    // A changed epoch rejects the new plan and rolls back queue and selection changes.
    r.source.folders.get_mut("INBOX").unwrap().0 = 1;
    assert_eq!(
        r.first_start("1\n\n→\n").await.0,
        Err(Error("uidvalidity-changed"))
    );
    assert_eq!(r.count("copies", "stage='pending'"), 2);
    r.source.folders.get_mut("INBOX").unwrap().0 = 0;
    let (result, screen) = r.first_start("1\n\n]←L↓\nNewLabel\n→\n").await;
    result.unwrap();
    assert!(screen.contains("범위 대상 3통 · 이미 완료 1통 · 자동 제외 0통"));
    assert!(screen.contains("Gmail 도착 확인이 남은 1통 포함"));
    assert!(screen.contains("받은메일함 3통 1통 2통"));
    assert!(screen.contains("이번에 처리할 메일 합계 2통"));
    r.reopen();
    assert_eq!(r.state.confirmed_folders().unwrap().unwrap(), ["INBOX"]);
    assert_eq!(r.count("copies", "stage='pending'"), 1);
    assert_eq!(
        r.state.jobs("stage='retry_requested'", i64::MAX).unwrap()[0].operation,
        receipt.operation
    );
    r.config.max_copies_per_cycle = 2;
    let report = r.cycle(now + 300).await.unwrap();
    assert_eq!(
        (report.copied, report.recovered, report.problems),
        (1, 1, 0)
    );
    assert_eq!(r.gmail.recovery_labels, [Some("PostNaru".into())]);
    assert_eq!(
        r.gmail.insert_labels,
        [
            Some("PostNaru".into()),
            Some("PostNaru".into()),
            Some("NewLabel".into())
        ]
    );
    engine::add_folder(&r.state, &mut r.source, "SNS", now + 301)
        .await
        .unwrap();
    assert_eq!(
        r.state.confirmed_folders().unwrap().unwrap(),
        ["INBOX", "SNS"]
    );
}

#[tokio::test]
async fn unread_onboarding_delivers_new_and_previously_missing_mail_once_across_batches() {
    let mut r = Rig::inactive();
    let now = postnaru::now();
    r.config.initial_import = InitialImport::Unread;
    r.config.smart_folders = true;
    let mut received = now - 1000;
    for (folder, count) in [
        ("INBOX".into(), 21),
        (mailbox_name("청구·결제"), 32),
        (mailbox_name("프로모션"), 25),
    ] {
        for _ in 0..count {
            r.source.add(&folder, mail(false, received));
            received += 1;
        }
        r.source.folders.get_mut(&folder).unwrap().0 = 0;
    }
    r.activate(now).await.unwrap();
    r.config.max_copies_per_cycle = 5;
    r.gmail.lose_write_without_delivery = true;
    r.cycle(now + 1).await.unwrap();
    assert_eq!(r.count("copies", "folder='INBOX' AND stage='in_flight'"), 5);
    r.gmail.lose_write_without_delivery = false;
    State::reset_onboarding(&r.config.state_dir, &r.config).unwrap();
    let (cancelled, screen) = r.first_start("\n\n]q").await;
    assert_eq!(cancelled, Err(Error("onboarding-cancelled")));
    assert!(screen.contains("이번에 처리할 메일 합계 78통"));
    assert!(screen.contains("범위 대상 78통 · 이력 제외 0통"));
    assert!(screen.contains("Gmail 도착 확인이 남은 5통 포함"));
    assert_eq!(r.count("copies", "stage='in_flight'"), 5);
    assert_eq!(r.count("copies", "stage='pending'"), 73);
    r.first_start("\n\n→\n").await.0.unwrap();
    assert!(r.gmail.mail.is_empty());
    assert_eq!(r.count("copies", "stage='retry_requested'"), 5);
    r.reopen();
    r.config.max_copies_per_cycle = 25;
    let mut copied = 0;
    for i in 0..4 {
        let report = r.cycle(now + 2 + i).await.unwrap();
        assert!(report.copied <= 25);
        copied += report.copied;
    }
    assert_eq!(
        (copied, r.gmail.inserts, r.gmail.recovery_labels.len()),
        (78, 78, 5)
    );
    assert_eq!(r.count("copies", "stage='done'"), 78);
    assert_eq!(r.cycle(now + 100).await.unwrap().copied, 0);
    assert!(r.source.writes.is_empty());
}

#[tokio::test]
async fn explicit_retry_requires_a_complete_empty_lookup_and_is_consumed_before_resend() {
    let mut r = Rig::inactive();
    let now = postnaru::now();
    r.config.initial_import = InitialImport::Unread;
    r.source.add("INBOX", mail(false, now - 30));
    r.activate(now).await.unwrap();
    r.gmail.lose_write_without_delivery = true;
    r.cycle(now + 1).await.unwrap();
    let job = r
        .state
        .jobs("stage='in_flight'", i64::MAX)
        .unwrap()
        .pop()
        .unwrap();
    State::reset_onboarding(&r.config.state_dir, &r.config).unwrap();
    r.first_start("\n\n→\n").await.0.unwrap();
    r.gmail.lose_write_without_delivery = false;
    r.gmail.error = Some(Error("network"));
    r.cycle(now + 10).await.unwrap();
    assert_eq!(r.count("copies", "stage='retry_requested'"), 1);
    r.gmail.error = None;
    for id in ["a", "b"] {
        r.gmail.mail.insert(
            id.into(),
            Message {
                id: id.into(),
                seen: false,
                trash: false,
                deleted: false,
                spam: false,
                sent: false,
                missing_label: false,
                raw: Some(marked(MIME, &job.operation).unwrap()),
            },
        );
    }
    r.cycle(now + 4000).await.unwrap();
    assert_eq!(r.gmail.inserts, 0);
    assert_eq!(r.count("copies", "stage='in_flight'"), 1);
    r.gmail.mail.clear();
    r.cycle(now + 6000).await.unwrap();
    assert_eq!(r.gmail.inserts, 0);
    State::reset_onboarding(&r.config.state_dir, &r.config).unwrap();
    r.first_start("\n\n→\n").await.0.unwrap();
    r.gmail.reject_before_insert = Some(Error("gmail-imap-capability-unconfirmed"));
    r.cycle(now + 7000).await.unwrap();
    assert_eq!(
        r.count(
            "copies",
            "stage='retry_requested' AND error='gmail-imap-capability-unconfirmed'"
        ),
        1
    );
    assert_eq!(r.gmail.inserts, 0);
    r.gmail.reject_before_insert = None;
    r.gmail.lose_response = true;
    r.cycle(now + 8000).await.unwrap();
    assert_eq!(r.gmail.inserts, 1);
    assert_eq!(r.gmail.insert_dates, [now - 30]);
    assert_eq!(
        r.state.jobs("stage='in_flight'", i64::MAX).unwrap()[0].operation,
        job.operation
    );
    r.gmail.mail.clear();
    r.reopen();
    r.cycle(now + 12000).await.unwrap();
    assert_eq!(r.gmail.inserts, 1);
    assert_eq!(r.count("copies", "stage='in_flight'"), 1);
}

#[tokio::test]
async fn reselecting_unread_limits_retries_to_the_approved_mailboxes_and_current_unread_scope() {
    let mut r = Rig::inactive();
    let now = postnaru::now();
    r.config.initial_import = InitialImport::Unread;
    r.config.smart_folders = true;
    r.source.add("INBOX", mail(false, now - 100));
    r.source.add("INBOX", mail(false, now - 99));
    r.source.add("SNS", mail(false, now - 98));
    r.activate(now).await.unwrap();
    r.gmail.lose_write_without_delivery = true;
    r.cycle(now + 1).await.unwrap();
    r.source
        .mail
        .get_mut(&("INBOX".to_owned(), 2))
        .unwrap()
        .seen = true;
    State::reset_onboarding(&r.config.state_dir, &r.config).unwrap();
    r.first_start("1\n\n→\n").await.0.unwrap();
    assert_eq!(
        r.count(
            "copies",
            "stage='retry_requested' AND uid=1 AND folder='INBOX'"
        ),
        1
    );
    assert_eq!(r.count("copies", "stage='in_flight'"), 2);
    State::reset_onboarding(&r.config.state_dir, &r.config).unwrap();
    let (result, screen) = r.first_start("전체\n3\n3\n]←→\n").await;
    result.unwrap();
    assert!(screen.contains("범위 대상 3통 · 이력 제외 3통"));
    assert_eq!(r.count("copies", "stage='in_flight'"), 3);
    r.gmail.lose_write_without_delivery = false;
    r.cycle(now + 1000).await.unwrap();
    assert_eq!(r.gmail.inserts, 0);
}

#[tokio::test]
async fn unchanged_retry_count_still_requires_the_same_uids_and_original_content() {
    let mut r = Rig::inactive();
    let now = postnaru::now();
    r.config.initial_import = InitialImport::Unread;
    r.source.add("INBOX", mail(false, now - 100));
    r.source.add("INBOX", mail(false, now - 99));
    r.source.folders.get_mut("INBOX").unwrap().0 = 0;
    r.activate(now).await.unwrap();
    r.gmail.lose_write_without_delivery = true;
    r.cycle(now + 1).await.unwrap();
    State::reset_onboarding(&r.config.state_dir, &r.config).unwrap();
    r.source.mail.get_mut(&("INBOX".into(), 2)).unwrap().seen = true;
    // Between preview and confirmation, the other UID becomes the only unread message.
    r.source.snapshots_before_change = 2;
    r.source.toggle_seen_on_snapshot = vec![1, 2];
    let (result, screen) = r.first_start("\n\n→\nq").await;
    assert_eq!(result, Err(Error("onboarding-cancelled")));
    assert!(screen.contains("메일함이 바뀌었습니다."));
    assert_eq!(r.count("copies", "stage='in_flight'"), 2);
    r.first_start("\n\n→\n").await.0.unwrap();
    assert_eq!(r.count("copies", "stage='retry_requested' AND uid=2"), 1);
    r.source
        .mail
        .get_mut(&("INBOX".into(), 2))
        .unwrap()
        .raw
        .push(b'!');
    r.gmail.lose_write_without_delivery = false;
    r.cycle(now + 100).await.unwrap();
    assert_eq!(r.gmail.inserts, 0);
    assert_eq!(
        r.count(
            "copies",
            "uid=2 AND stage='in_flight' AND error='source-content-changed'"
        ),
        1
    );
}

#[tokio::test]
async fn resume_menu_displays_effective_stored_choices_and_only_their_receipts() {
    use console::Key;
    let mut r = Rig::inactive_with_transport(GmailTransport::Imap);
    r.config.smart_folders = true;
    r.source.add("SNS", mail(false, START));
    r.activate(START + 1).await.unwrap();
    r.state
        .enqueue_initial("SNS", 1, 1, START, START + 1)
        .unwrap();
    r.state.db.execute("UPDATE copies SET stage='held',error='existing-mail-in-spam-or-trash' WHERE folder='SNS'", []).unwrap();
    r.state
        .enqueue_initial("INBOX", 1, 1, START, START + 1)
        .unwrap();
    r.config.initial_import = InitialImport::Days(90);
    let menu = |keys: Vec<Key>| {
        let state = State::open(&r.config.state_dir, &r.config, true).unwrap();
        let mut keys = keys.into_iter();
        let mut out = Vec::new();
        let result = postnaru::onboarding::choose_reconfigure(
            &state,
            &r.config,
            &mut || Ok(keys.next().expect("unexpected menu read")),
            &mut out,
        );
        let screen = String::from_utf8(out).unwrap();
        let screen = console::strip_ansi_codes(&screen)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        (result, screen)
    };
    // Pre-wizard installs may have tracked smart folders but never recorded a first-import range.
    let (result, text) = menu(vec![Key::ArrowRight, Key::ArrowLeft, Key::Enter]);
    assert_eq!(result, Ok(false));
    assert!(
        text.contains("받은메일함 · SNS (스마트 메일함 자동 확인)"),
        "{text}"
    );
    assert!(text.contains("첫 가져오기 범위 저장된 기록 없음"));
    let keep = "Gmail 휴지통으로 옮기면 네이버 원본의 위치와 읽음 상태는 그대로입니다.";
    let fallback = "저장된 휴지통 설정이 없어 기본값을 사용합니다.";
    assert!(text.contains(keep) && text.contains(fallback));
    assert!(text.contains("Gmail 휴지통 (기본값)"));
    assert!(r.state.get("trash_policy").unwrap().is_none());
    assert!(text.contains("전체 2통"));

    r.state.set("trash_policy", "keep").unwrap();
    let (_, text) = menu(vec![Key::ArrowRight, Key::ArrowLeft, Key::Escape]);
    assert!(text.contains(keep) && text.contains("Gmail 휴지통 (저장됨)"));
    assert!(!text.contains(fallback));

    r.state.set("onboarding_folders", r#"["SNS"]"#).unwrap();
    r.state.set("onboarding_import", r#"{"count":17}"#).unwrap();
    r.state.set_copy_label(&r.config, "MyMail").unwrap();
    r.state.set("sync_existing_read", "1").unwrap();
    r.state.set("trash_policy", "trash-move").unwrap();
    let (result, text) = menu(vec![
        Key::ArrowDown,
        Key::ArrowRight,
        Key::ArrowDown,
        Key::Enter,
        Key::Enter,
    ]);
    assert_eq!(result, Ok(true));
    for expected in [
        "네이버 메일함 1개 · SNS",
        "첫 가져오기 범위 최근 17통",
        "Gmail 라벨 MyMail",
        "이미 읽은 Gmail 메일 연결할 때 네이버에도 읽음 표시",
        "Gmail 휴지통으로 옮기면 네이버 원본도 네이버 휴지통으로 옮깁니다.",
        "Gmail 휴지통 (저장됨)",
        "전체 1통",
        "자동 처리 제외 1통 · 처리 대기 0통",
        "1통 · Gmail 스팸함이나 휴지통에 있던 메일과 중복될 수 있어 가져오지 않았습니다.",
        "Enter 바로 시작",
        "Enter 설정 열기",
    ] {
        assert!(text.contains(expected), "{expected}: {text}");
    }
    assert!(!text.contains("받은메일함") && !text.contains("최근 90일"));
    assert!(!text.contains(keep) && !text.contains(fallback));
    r.state.set_copy_label(&r.config, "").unwrap();
    let (result, text) = menu(vec![Key::Escape]);
    assert_eq!(result, Err(Error("onboarding-cancelled")));
    assert!(text.contains("별도 라벨 없이 Gmail 받은편지함에 표시합니다"));
    assert_eq!(r.count("copies", "stage='held'"), 1);

    r.state
        .db
        .execute(
            "UPDATE copies SET stage='trash_done',error=NULL WHERE folder='SNS'",
            [],
        )
        .unwrap();
    let (_, text) = menu(vec![Key::Escape]);
    assert!(text.contains("네이버 원본 1통을 처리했습니다"));
    assert!(!text.contains("1통을 Gmail과 연결했습니다"));
}

#[tokio::test]
async fn arrows_choose_mailboxes_edit_the_range_and_require_enter_to_start() {
    let mut r = Rig::inactive();
    r.config.smart_folders = true;
    let before = postnaru::now() - 90;
    r.source.add("INBOX", mail(false, before));
    r.source.add("SNS", mail(false, before));
    r.source.add("SNS", mail(true, before + 1));
    // Clear both, recheck only SNS, preview unread, then revisit and take the newest message.
    let (result, screen) = r
        .first_start("←←↓ \n→→↑→ \n↓\n↓↓\n↓\n20\x7f\x7f1\n→\n")
        .await;
    result.unwrap();
    assert!(screen.contains("메일함을 한 곳 이상 선택하세요."));
    assert!(screen.contains("› · 해제 2. SNS"));
    assert!(screen.contains("› ✓ 선택 2. SNS"));
    let (first_preview, revised) = screen.split_once("최근 몇 통").unwrap();
    for preview in [first_preview, revised] {
        assert!(preview.contains("이번에 처리할 메일 합계 1통"));
    }
    assert_eq!(r.state.confirmed_folders().unwrap().unwrap(), ["SNS"]);
    assert_eq!(r.count("copies", "folder='SNS' AND uid=2"), 1);
}

#[tokio::test]
async fn back_retraces_steps_and_preserves_checked_folders_range_and_label() {
    let mut r = Rig::inactive();
    r.config.initial_import = InitialImport::Unread;
    r.config.smart_folders = true;
    let before = postnaru::now() - 20;
    r.source.add("INBOX", mail(false, before));
    r.source.add("SNS", mail(false, before));
    let keys = concat!(
        "↓←\n\x1b\n",                    // Return to folders, then keep only INBOX.
        "3\n42\x1b↓\n2\x1b↓\n2020-\x1b", // Back out of count, days, and date.
        "↑↑\n1\n",                       // Preview the most recent message.
        "L↓\nDiscard\x1b\x1b",           // Name → label options → review.
        "L↓\nKept\n\x1b\x1b",            // Keep the label draft while revisiting both steps.
        "\n\n\n→\n",                     // Accept the saved folder, count and label choices.
    );
    let (result, screen) = r.first_start(keys).await;
    result.unwrap();
    for visible in [
        "전체 안 읽음 2통 · 선택 안 읽음 1통",
        "› · 해제 2. SNS",
        "1개 · 안 읽음 1통",
        "최근 며칠",
        "시작 날짜를 YYYY-MM-DD",
        "새 Gmail 라벨 이름 · 가져올 메일 1통",
        "Gmail 라벨 Kept",
    ] {
        assert!(screen.contains(visible), "{visible}");
    }
    assert_eq!(r.state.confirmed_folders().unwrap().unwrap(), ["INBOX"]);
    assert_eq!(r.state.copy_label(&r.config).unwrap(), "Kept");
    assert_eq!(r.count("copies", "stage='pending'"), 1);
    assert!(r.source.writes.is_empty());
}

#[tokio::test]
async fn menu_ranges_preview_the_same_counts_as_the_stored_jobs() {
    let now = postnaru::now();
    for (range, count) in [
        ("1", 0),
        ("2", 2),
        ("3\n2", 2),
        ("4\n1", 1),
        ("5\n2025-02-30\n2000-01-01", 3),
    ] {
        let mut r = Rig::inactive();
        r.source.add("INBOX", mail(false, now - 600_000));
        r.source.add("INBOX", mail(true, now - 500_000));
        r.source.add("INBOX", mail(false, now - 60));
        let (result, screen) = r.first_start(&format!("전체\n{range}\n]←S\n")).await;
        result.unwrap();
        assert!(screen.contains(&format!("이번에 처리할 메일 합계 {count}통")));
        assert!(screen.contains(&format!("범위 대상 {count}통 · 이력 제외 0통")));
        assert_eq!(r.count("copies", "stage='pending'"), count);
    }
}

#[tokio::test]
async fn changed_counts_need_new_confirmation_before_activation() {
    for confirm_again in [false, true] {
        let mut r = Rig::inactive();
        let before = postnaru::now() - 60;
        r.source.add("INBOX", mail(false, before));
        // Deliver during the preview, after its UID boundary has been read.
        r.source.snapshots_before_change = 1;
        r.source.after_snapshot = Some(mail(false, before));
        let next = if confirm_again { "→" } else { "" };
        let (result, screen) = r.first_start(&format!("\n2\n→\n{next}\n")).await;
        assert!(screen.contains("이번에 처리할 메일 합계 1통"));
        assert!(screen.contains("이번에 처리할 메일 합계 2통"));
        if confirm_again {
            result.unwrap();
            assert_eq!(r.count("copies", "stage='pending'"), 2);
        } else {
            assert_eq!(result, Err(Error("onboarding-cancelled")));
            assert_eq!(r.count("folders", "1=1"), 0);
            assert_eq!(r.count("copies", "1=1"), 0);
            assert!(r.state.confirmed_folders().unwrap().is_none());
            assert!(!State::already_active(&r.config.state_dir, &r.config).unwrap());
        }
    }
}

#[tokio::test]
async fn unread_preview_matches_activation_and_new_mail_after_restart() {
    let mut r = Rig::inactive();
    let bills = mailbox_name("청구·결제");
    let private = mailbox_name("개인");
    r.config.smart_folders = true;
    r.source.add("INBOX", mail(true, START - 4));
    r.source.add("INBOX", mail(false, START - 3));
    r.source.add(&bills, mail(false, START - 2));
    r.source.add("SNS", mail(true, START - 1));
    r.source.add(&private, mail(false, START - 5));
    r.source.folders.get_mut("INBOX").unwrap().0 = 0;
    for (mode, expected) in [
        (InitialImport::NewOnly, [0, 0, 0]),
        (InitialImport::Count(1), [0, 0, 1]),
        (InitialImport::Unread, [1, 1, 0]),
    ] {
        r.config.initial_import = mode;
        let rows = engine::preview(&mut r.source, &r.config, START)
            .await
            .unwrap();
        assert_eq!(
            rows.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(),
            ["INBOX", &bills, "SNS"]
        );
        assert_eq!(rows.iter().map(|r| r.unread).collect::<Vec<_>>(), [1, 1, 0]);
        assert_eq!(
            rows.iter().map(|r| r.selected).collect::<Vec<_>>(),
            expected
        );
    }
    assert_eq!(r.count("folders", "1=1"), 0);
    assert_eq!(r.count("copies", "1=1"), 0);
    assert!(r.source.writes.is_empty());
    r.activate(START).await.unwrap();
    assert_eq!(r.count("copies", "1=1"), 2);
    assert_eq!(r.count("copies", "folder='INBOX' AND uid=2"), 1);
    assert!(r.state.folder(&private).unwrap().is_none());
    assert_eq!(r.cycle(START + 1).await.unwrap().copied, 2);
    r.reopen();
    r.config.initial_import = InitialImport::Count(100);
    r.source.add("INBOX", mail(true, START + 2));
    let report = r.cycle(START + 3).await.unwrap();
    assert_eq!((report.copied, report.problems), (1, 0));
    assert!(r.gmail.mail["new3"].seen);
    assert_eq!(r.cycle(START + 4).await.unwrap().copied, 0);
    assert!(r.source.writes.is_empty());
}

#[tokio::test]
async fn newly_listed_smart_mailboxes_start_at_discovery_and_legacy_scopes_stay_explicit() {
    for smart_at_activation in [false, true] {
        let mut r = Rig::inactive();
        r.config.smart_folders = smart_at_activation;
        r.activate(START).await.unwrap();
        r.reopen();
        r.config.smart_folders = true;
        r.source.add("SNS", mail(false, START - 100));
        assert_eq!(r.cycle(START + 1).await.unwrap().copied, 0);
        assert_eq!(
            r.state.folder("SNS").unwrap().is_some(),
            smart_at_activation
        );
        if !smart_at_activation {
            engine::add_folder(&r.state, &mut r.source, "SNS", START + 1)
                .await
                .unwrap();
        }
        r.source.add("SNS", mail(false, START + 2));
        assert_eq!(r.cycle(START + 3).await.unwrap().copied, 1);
        assert_eq!(r.count("copies", "folder='SNS' AND uid=2"), 1);
    }
}

#[tokio::test]
async fn initial_count_is_global_and_resumes_with_new_mail_and_read_sync() {
    let mut r = Rig::inactive();
    r.config.initial_import = "count:2".parse().unwrap();
    r.config.max_copies_per_cycle = 1;
    r.config.folders.push("Lists".into());
    r.source.add("INBOX", mail(false, START - 1));
    // This larger UID is an older delivery. The two latest are in different folders.
    r.source.add("INBOX", mail(false, START - 50));
    r.source.folders.get_mut("INBOX").unwrap().0 = 0;
    r.source.add("Lists", mail(true, START - 2));
    r.source.add("Lists", mail(false, START - 3));
    r.source.after_snapshot = Some(mail(false, START + 1));
    r.activate(START).await.unwrap();
    assert_eq!(r.count("copies", "stage='pending'"), 2);
    assert_eq!(r.count("copies", "uid=2"), 0);
    assert!(r.gmail.mail.is_empty() && r.source.writes.is_empty());

    assert_eq!(r.cycle(START + 2).await.unwrap().copied, 1);
    assert_eq!(
        r.count("copies", "folder='INBOX' AND uid=3 AND stage='done'"),
        1
    );
    assert_eq!(r.cycle(START + 3).await.unwrap().copied, 1);
    assert_eq!(
        r.count("copies", "folder='INBOX' AND uid=1 AND gmail_id='new2'"),
        1
    );
    r.reopen();
    r.config.initial_import = "count:100".parse().unwrap();
    assert!(!r.gmail.mail["new2"].seen);
    r.gmail.mail.get_mut("new2").unwrap().seen = true;
    let report = r.cycle(START + 4).await.unwrap();
    assert_eq!(
        (report.copied, report.read_events, report.problems),
        (1, 1, 0)
    );
    assert!(r.gmail.mail["new3"].seen);
    assert_eq!(r.source.writes, [("INBOX".to_owned(), 1)]);
    assert_eq!(r.cycle(START + 100).await.unwrap().copied, 0);
    assert_eq!(r.count("copies", "stage='done'"), 3);
}

#[tokio::test]
async fn history_keeps_the_uidnext_seen_while_reading_metadata() {
    let mut r = Rig::inactive();
    r.config.initial_import = "count:1".parse().unwrap();
    r.source.add("INBOX", mail(false, START - 10));
    r.source.folders.get_mut("INBOX").unwrap().0 = 0;
    r.source.after_snapshot = Some(mail(false, START + 1));
    r.activate(START).await.unwrap();
    r.reopen();
    r.source.mail.remove(&("INBOX".into(), 2));
    r.source.folders.get_mut("INBOX").unwrap().1 = 2;
    let report = r.cycle(START + 2).await.unwrap();
    assert_eq!((report.copied, report.problems), (0, 1));
    assert!(r.state.folder("INBOX").unwrap().unwrap().blocked);
    assert!(r.gmail.mail.is_empty());
}

#[tokio::test]
async fn imap_preserves_naver_receipt_for_backfill_and_delayed_new_arrivals() {
    let mut r = Rig::inactive_with_transport(GmailTransport::Imap);
    r.config.initial_import = InitialImport::Unread;
    let historical = START - 32 * 86_400;
    r.source.add("INBOX", mail(false, historical));
    r.activate(START).await.unwrap();
    r.reopen();
    assert_eq!(r.cycle(START + 60).await.unwrap().copied, 1);
    r.source.add("INBOX", mail(true, START + 90));
    assert_eq!(r.cycle(START + 86_400).await.unwrap().copied, 1);
    assert_eq!(r.gmail.insert_dates, [historical, START + 90]);
    assert!(!r.gmail.mail["new1"].seen);
    assert!(r.gmail.mail["new2"].seen);
    assert!(r.source.writes.is_empty());
}

#[tokio::test]
async fn initial_dates_include_exact_received_boundaries_and_are_frozen() {
    let midnight_kst = 1_793_458_800; // 2026-11-01 00:00 +09:00
    for (option, lower) in [
        ("days:2", START - 2 * 86_400),
        ("since:2026-11-01", midnight_kst),
    ] {
        let mut r = Rig::inactive();
        r.config.initial_import = option.parse().unwrap();
        for date in [lower - 1, lower, lower + 1, START, START + 1] {
            r.source.add("INBOX", mail(false, date));
        }
        r.activate(START).await.unwrap();
        assert_eq!(r.count("copies", "1=1"), 4);
        r.reopen();
        assert_eq!(r.cycle(START + 31 * 86_400).await.unwrap().copied, 4);
        assert_eq!(r.count("copies", "uid IN (2,3,4,5) AND stage='done'"), 4);
        // A later UID with an old receive date still goes through the ordinary arrival guard.
        r.source.add("INBOX", mail(false, lower + 2));
        assert_eq!(r.cycle(START + 32 * 86_400).await.unwrap().problems, 1);
        assert_eq!(r.count("copies", "uid=6 AND error='ambiguous-arrival'"), 1);
    }
}

#[tokio::test]
async fn failed_initial_scan_rolls_back_and_changed_historical_source_is_held() {
    let mut r = Rig::inactive();
    r.config.initial_import = "days:1".parse().unwrap();
    r.source.add("INBOX", mail(false, START - 10));
    r.source.add("INBOX", mail(false, START - 20));
    r.source.fail_fetch_uid = Some(2);
    assert_eq!(r.activate(START).await, Err(Error("network")));
    assert!(r.state.folder("INBOX").unwrap().is_none());
    assert_eq!(r.count("copies", "1=1"), 0);
    assert!(State::open(&r.config.state_dir, &r.config, false).is_err());
    assert!(!State::already_active(&r.config.state_dir, &r.config).unwrap());
    r.state = State::for_activation(&r.config.state_dir, &r.config).unwrap();
    r.source.fail_fetch_uid = None;
    r.activate(START + 1).await.unwrap();
    assert!(State::already_active(&r.config.state_dir, &r.config).unwrap());
    assert!(State::for_activation(&r.config.state_dir, &r.config).is_err());
    r.source
        .mail
        .get_mut(&("INBOX".into(), 1))
        .unwrap()
        .internal_date += 1;
    let report = r.cycle(START + 2).await.unwrap();
    assert_eq!((report.copied, report.problems), (1, 1));
    assert_eq!(
        r.count(
            "copies",
            "uid=1 AND stage='held' AND error='source-content-changed'"
        ),
        1
    );
    assert!(r.source.writes.is_empty());
}

#[tokio::test]
async fn resumes_historical_imap_backlog_and_links_existing_originals_without_appending() {
    let mut r = Rig::inactive_with_transport(GmailTransport::Imap);
    r.config.initial_import = InitialImport::Unread;
    r.config.gmail_label_override = Some("Naver".into());
    for uid in 1..=199 {
        let mut item = mail(false, START - 10_000 + uid);
        item.raw = std::str::from_utf8(MIME)
            .unwrap()
            .replace("repeated@", &format!("message-{uid}@"))
            .into_bytes();
        if uid <= 21 {
            r.gmail
                .existing(&format!("prior{uid}"), &item.raw, uid == 1);
        }
        r.source.add("INBOX", item);
    }
    r.source.folders.get_mut("INBOX").unwrap().0 = 0;
    r.activate(START).await.unwrap();
    // Persist the queue left by the old binary: 19 unconfirmed, one prepared, 179 pending.
    for uid in 1..=20 {
        let raw = &r.source.mail[&("INBOX".into(), uid)].raw;
        let (stage, error) = if uid < 20 {
            ("in_flight", Some("copy-content-unverified"))
        } else {
            ("prepared", None)
        };
        r.state
            .db
            .execute(
                "UPDATE copies SET stage=?,error=?,digest=?,gmail_label='Previous' WHERE uid=?",
                rusqlite::params![stage, error, hash(raw), uid],
            )
            .unwrap();
    }
    r.reopen();
    let mut linked = 0;
    let mut copied = 0;
    for cycle in 1..=8 {
        let report = r.cycle(START + cycle * 60).await.unwrap();
        assert_eq!(report.problems, 0);
        assert!(report.linked + report.copied <= 25);
        linked += report.linked;
        copied += report.copied;
    }
    assert_eq!((linked, copied, r.gmail.inserts), (21, 178, 178));
    assert_eq!(r.count("copies", "stage='done'"), 199);
    assert_eq!(r.gmail.linked_labels.len(), 21);
    assert!(r.gmail.linked_labels.values().all(|name| name == "Naver"));
    assert!(r.source.writes.is_empty());
    assert!(!r.source.mail[&("INBOX".into(), 1)].seen);
    r.reopen();
    r.gmail.mail.get_mut("prior2").unwrap().seen = true;
    let report = r.cycle(START + 600).await.unwrap();
    assert_eq!(
        (
            report.linked,
            report.copied,
            report.read_events,
            report.problems
        ),
        (0, 0, 1, 0)
    );
    assert_eq!(r.source.writes, [("INBOX".to_owned(), 2)]);
}

#[tokio::test]
async fn onboarding_can_apply_existing_gmail_reads_once_to_the_matching_unread_sources() {
    let now = postnaru::now();
    for enabled in [false, true] {
        let mut r = Rig::inactive_with_transport(GmailTransport::Imap);
        // Include a Naver message already read and one with no Gmail original.
        r.config.initial_import = InitialImport::Count(21);
        for uid in 1..=21 {
            let mut item = mail(uid == 20, now - 100 + uid);
            item.raw = std::str::from_utf8(MIME)
                .unwrap()
                .replace("repeated@", &format!("receipt-{uid}@"))
                .into_bytes();
            if uid <= 20 {
                r.gmail
                    .existing(&format!("prior{uid}"), &item.raw, uid <= 5 || uid == 20);
            }
            r.source.add("INBOX", item);
        }
        r.source.folders.get_mut("INBOX").unwrap().0 = 0;
        let edit = if enabled { " " } else { "" };
        let (result, screen) = r.first_start(&format!("\n\n\n{edit}→\n")).await;
        result.unwrap();
        assert!(screen.contains("이미 읽은 Gmail 메일"));
        assert!(screen.contains("이미 읽은 Gmail 메일 네이버 읽음 상태 유지"));
        assert_eq!(
            screen.contains("이미 읽은 Gmail 메일 네이버에도 읽음 표시"),
            enabled
        );
        assert!(r.source.writes.is_empty());
        r.reopen();
        let report = r.cycle(now + 1).await.unwrap();
        let expected_reads = if enabled { 5 } else { 0 };
        assert_eq!(
            (
                report.linked,
                report.copied,
                report.read_events,
                report.problems
            ),
            (20, 1, expected_reads, 0)
        );
        let expected: Vec<_> = (1..=expected_reads as u32)
            .map(|uid| ("INBOX".to_owned(), uid))
            .collect();
        let mut writes = r.source.writes.clone();
        writes.sort();
        assert_eq!(writes, expected);
        // A user's later unread choice on Naver must survive a restart.
        r.source.mail.get_mut(&("INBOX".into(), 1)).unwrap().seen = false;
        r.reopen();
        assert_eq!(r.cycle(now + 60).await.unwrap().read_events, 0);
        assert!(!r.source.mail[&("INBOX".into(), 1)].seen);
        r.gmail.mail.get_mut("prior6").unwrap().seen = true;
        assert_eq!(r.cycle(now + 120).await.unwrap().read_events, 1);
        assert_eq!(r.source.writes.last(), Some(&("INBOX".into(), 6)));
        assert_eq!(r.gmail.inserts, 1);
    }
}

#[tokio::test]
async fn initial_read_choice_requires_start_and_is_only_offered_for_historical_imap_mail() {
    let mut r = Rig::inactive_with_transport(GmailTransport::Imap);
    r.config.initial_import = InitialImport::Unread;
    r.source.add("INBOX", mail(false, postnaru::now() - 5));
    // A fresh wizard can be cancelled even with the checkbox enabled.
    let (cancel, screen) = r.first_start("\n\n↑↑→q").await;
    assert_eq!(cancel, Err(Error("onboarding-cancelled")));
    assert!(screen.contains("이미 읽은 Gmail 메일 네이버에도 읽음 표시"));
    assert!(r.state.get("sync_existing_read").unwrap().is_none());
    // Space, Enter, and arrows on the checkbox edit the draft; Esc returns to the buttons.
    r.first_start("\n\n↑↑→← \n→\x1b→\n").await.0.unwrap();
    assert_eq!(
        r.state.get("sync_existing_read").unwrap().as_deref(),
        Some("1")
    );
    State::reset_onboarding(&r.config.state_dir, &r.config).unwrap();
    let (cancel, reopened) = r.first_start("\n\nq").await;
    assert!(reopened.contains("이미 읽은 Gmail 메일 네이버 읽음 상태 유지"));
    assert!(!reopened.contains("이미 읽은 Gmail 메일 네이버에도 읽음 표시"));
    assert_eq!(cancel, Err(Error("onboarding-cancelled")));
    assert!(r.state.get("sync_existing_read").unwrap().is_none());
    let (result, new_only) = r.first_start("\n1\n →\n").await;
    result.unwrap();
    assert!(!new_only.contains("[Space]"));
    assert_eq!(
        r.state.get("sync_existing_read").unwrap().as_deref(),
        Some("0")
    );
    let mut api = Rig::inactive();
    api.config.initial_import = InitialImport::Unread;
    let (result, screen) = api.first_start("\n\n →\n").await;
    result.unwrap();
    assert!(!screen.contains("이미 읽은 Gmail 메일"));
    assert!(api.source.writes.is_empty());
}

#[tokio::test]
async fn initial_read_waits_for_a_completed_link_and_a_current_gmail_read_after_restart() {
    let now = postnaru::now();
    for still_read in [false, true] {
        let mut r = Rig::inactive_with_transport(GmailTransport::Imap);
        r.config.initial_import = InitialImport::Unread;
        r.source.add("INBOX", mail(false, now - 10));
        r.gmail.existing("prior", MIME, true);
        r.first_start("\n\n →\n").await.0.unwrap();
        r.gmail.label_error = Some(Error("network"));
        r.cycle(now + 1).await.unwrap();
        assert_eq!(r.count("copies", "stage='linking' AND gmail_id='prior'"), 1);
        assert_eq!(r.count("events", "1"), 0);
        assert!(r.source.writes.is_empty());
        r.reopen();
        r.gmail.label_error = None;
        r.gmail.mail.get_mut("prior").unwrap().seen = still_read;
        r.source.lost_store = true;
        let report = r.cycle(now + 4000).await.unwrap();
        assert_eq!((report.linked, report.read_events), (1, 0));
        assert_eq!(
            r.count("events", "stage='uncertain'"),
            i64::from(still_read)
        );
        assert_eq!(r.source.writes.len(), usize::from(still_read));
        r.source.mail.get_mut(&("INBOX".into(), 1)).unwrap().seen = false;
        r.reopen();
        r.cycle(now + 8000).await.unwrap();
        assert!(!r.source.mail[&("INBOX".into(), 1)].seen);
        assert_eq!(r.source.writes.len(), usize::from(still_read));
    }
}

#[tokio::test]
async fn an_interrupted_link_keeps_its_target_label_and_read_baseline_across_restart() {
    let mut r = Rig::inactive_with_transport(GmailTransport::Imap);
    r.config.initial_import = InitialImport::Unread;
    r.source.add("INBOX", mail(false, START - 1));
    r.gmail.existing("prior", MIME, false);
    r.activate(START).await.unwrap();
    r.state.db.execute_batch("CREATE TRIGGER stop_link BEFORE UPDATE ON copies WHEN NEW.stage='done' BEGIN SELECT RAISE(ABORT,'injected'); END;").unwrap();
    assert_eq!(
        r.cycle(START + 1).await.err(),
        Some(Error("state-write-or-read-failed"))
    );
    assert_eq!(r.count("copies", "stage='linking' AND gmail_id='prior'"), 1);
    assert_eq!(r.gmail.linked_labels["prior"], "PostNaru");
    r.state.db.execute_batch("DROP TRIGGER stop_link").unwrap();
    r.reopen();
    r.state.set_copy_label(&r.config, "NewSetting").unwrap();
    let mut original = r.gmail.mail.remove("prior").unwrap();
    r.gmail.existing("another", MIME, false);
    assert_eq!(r.cycle(START + 100).await.unwrap().problems, 1);
    assert_eq!(r.count("copies", "stage='linking' AND gmail_id='prior'"), 1);
    original.seen = true;
    r.gmail.mail.insert("prior".into(), original);
    let report = r.cycle(START + 4000).await.unwrap();
    assert_eq!(
        (report.linked, report.read_events, r.gmail.inserts),
        (1, 1, 0)
    );
    assert_eq!(r.gmail.linked_labels.len(), 1);
    assert_eq!(r.gmail.linked_labels["prior"], "PostNaru");
}

#[tokio::test]
async fn reconfiguration_counts_reserved_links_once_and_finishes_them_even_outside_the_new_range() {
    let mut r = Rig::inactive_with_transport(GmailTransport::Imap);
    r.config.initial_import = InitialImport::Unread;
    r.config.smart_folders = true;
    let now = postnaru::now();
    for uid in 1..=5 {
        let mut item = mail(false, now - uid);
        item.raw.extend_from_slice(uid.to_string().as_bytes());
        r.source.add("INBOX", item);
    }
    r.source.add("SNS", mail(false, now - 100));
    r.first_start("1\n\n↑Custom\n →\n").await.0.unwrap();
    r.state
        .db
        .execute_batch(
            "UPDATE copies SET stage='done',gmail_id='done' WHERE uid=1;
        UPDATE copies SET stage='held',error='existing-mail-in-spam-or-trash' WHERE uid=2",
        )
        .unwrap();
    for uid in [3, 4] {
        let item = r.source.mail.get_mut(&("INBOX".to_owned(), uid)).unwrap();
        item.seen = uid == 4;
        let gmail_id = format!("old{uid}");
        r.gmail.existing(&gmail_id, &item.raw, false);
        r.state.db.execute("UPDATE copies SET stage='linking',digest=?,gmail_id=?,gmail_label='Custom' WHERE uid=?",
            rusqlite::params![hash(&item.raw), gmail_id, uid]).unwrap();
    }
    r.config.initial_import = InitialImport::Count(1);
    let (cancel, preview) = r.wizard("\n\n]q", true).await;
    assert_eq!(cancel, Err(Error("onboarding-cancelled")));
    for value in [
        "1/2개 선택",
        "현재 안 읽은 메일",
        "Gmail 라벨 Custom",
        "이미 읽은 Gmail 메일 네이버에도 읽음 표시",
        "범위 대상 4통",
        "이미 완료 1통",
        "스팸·휴지통 자동 제외 1통",
        "범위 밖 연결 마무리 1통 포함",
        "이번에 처리할 메일 합계 3통",
    ] {
        assert!(preview.contains(value), "{value}");
    }
    assert_eq!(r.count("copies", "stage='pending'"), 1);
    // Older versions already marked the volume for setup but retained every choice.
    r.state.set("active", "setup").unwrap();
    r.state.set("smart_folders", "1").unwrap();
    for _ in 0..2 {
        State::reset_onboarding(&r.config.state_dir, &r.config).unwrap();
    }
    for key in [
        "onboarding_folders",
        "onboarding_import",
        "gmail_label",
        "sync_existing_read",
        "smart_folders",
    ] {
        assert!(r.state.get(key).unwrap().is_none(), "{key}");
    }
    let (cancel, defaults) = r.first_start("\n\n\nq").await;
    assert_eq!(cancel, Err(Error("onboarding-cancelled")));
    for value in [
        "2/2개 선택",
        "최근 1통",
        "Gmail 라벨 PostNaru",
        "이미 읽은 Gmail 메일 네이버 읽음 상태 유지",
    ] {
        assert!(defaults.contains(value), "{value}");
    }
    assert!(!defaults.contains("Gmail 라벨 Custom"));
    assert_eq!(r.state.get("active").unwrap().as_deref(), Some("setup"));
    assert_eq!(r.count("copies", "stage='pending'"), 1);
    let (result, preview) = r.first_start("\n1\n]←→\n").await;
    result.unwrap();
    assert!(preview.contains("이번에 처리할 메일 합계 2통"));
    assert!(preview.contains("범위 밖 연결 마무리 2통 포함"));
    assert_eq!(r.count("copies", "stage='pending'"), 0);
    let report = r.cycle(now + 10).await.unwrap();
    assert_eq!((report.linked, report.problems, r.gmail.inserts), (2, 0, 0));
    assert_eq!(r.gmail.linked_labels.len(), 2);
    assert!(
        r.gmail
            .linked_labels
            .values()
            .all(|label| label == "Custom")
    );
    assert!(r.source.writes.is_empty());
}

fn existing_trash_mail(r: &mut Rig, n: usize, seen: bool) -> String {
    let mut original = mail(false, postnaru::now() - 300);
    original.raw =
        format!("Message-ID: <case-{n}@example.invalid>\r\n\r\nMail {n}\r\n").into_bytes();
    let id = format!("old{n}");
    r.gmail.existing(&id, &original.raw, seen);
    r.gmail.mail.get_mut(&id).unwrap().trash = true;
    r.source.add("INBOX", original);
    id
}

#[tokio::test(start_paused = true)]
async fn slow_trash_lookup_refreshes_the_screen_without_counting_an_unfinished_mail() {
    let mut r = Rig::inactive_with_transport(GmailTransport::Imap);
    r.config.initial_import = InitialImport::Unread;
    for n in 1..=3 {
        existing_trash_mail(&mut r, n, true);
    }
    r.gmail.timeout_trash_header = Some("<case-3@example.invalid>".into());
    let (result, screen) = r.first_start("\n\nt3\n↓\nq").await;
    assert_eq!(result, Err(Error("onboarding-cancelled")));
    assert_eq!(screen.matches("대조 완료 2/3통").count(), 1);
    assert!(screen.contains("경과 00:01"));
    assert!(screen.contains("3번째 메일 · Gmail에서 같은 메일 검색 응답 대기 1초"));
    assert!(screen.contains("미리보기 중단 · 2/3통 대조 완료"));
    assert!(!screen.contains("대조 완료 3/3통"));
    assert!(!screen.contains("기존 메일 변경 예상"));
    assert_eq!(r.count("events", "1=1"), 0);
    assert!(r.source.writes.is_empty());
    assert_eq!(r.gmail.inserts, 0);
}

#[tokio::test]
async fn approved_trash_moves_only_intact_copies_from_a_previous_installation() {
    let mut r = Rig::inactive_with_transport(GmailTransport::Imap);
    r.config.initial_import = InitialImport::Unread;
    for n in 1..=3 {
        let id = existing_trash_mail(&mut r, n, false);
        let original = &r.source.mail[&("INBOX".into(), n as u32)].raw;
        let mut previous = marked(original, &uuid::Uuid::new_v4().to_string()).unwrap();
        if n == 3 {
            previous.push(b'!');
        }
        r.gmail.mail.get_mut(&id).unwrap().raw = Some(previous);
    }
    let now = postnaru::now();
    r.activate(now).await.unwrap();
    assert_eq!(r.cycle(now + 1).await.unwrap().held, 3);
    let (result, screen) = r.wizard("\n\nt4\n↓\n↓\n→\n", true).await;
    result.unwrap();
    assert!(screen.contains("기존 메일 변경 예상 · 2통"));
    r.reopen();
    assert_eq!(r.cycle(now + 2).await.unwrap().moved_to_trash, 2);
    assert_eq!(r.count("events", "action='trash-move' AND stage='done'"), 2);
    assert!(r.source.mail.contains_key(&("INBOX".into(), 3)));
    assert_eq!(r.cycle(now + 3).await.unwrap().moved_to_trash, 0);
    assert_eq!(r.gmail.inserts, 0);
}

#[tokio::test]
async fn existing_131_require_preview_explicit_batch_consent_and_final_start() {
    let mut r = Rig::inactive_with_transport(GmailTransport::Imap);
    r.config.initial_import = InitialImport::Unread;
    r.config.max_copies_per_cycle = 150;
    for n in 0..131 {
        existing_trash_mail(&mut r, n, true);
    }
    let now = postnaru::now();
    r.activate(now).await.unwrap();
    assert_eq!(r.cycle(now + 1).await.unwrap().held, 131);
    // A stopped installation from before trash policies must stay read-only until Start.
    r.state
        .db
        .execute_batch(
            "ALTER TABLE copies DROP COLUMN trash_state; ALTER TABLE events DROP COLUMN action;
        UPDATE meta SET value='2' WHERE key='schema'",
        )
        .unwrap();
    let (cancel, _) = r.wizard("\n\nt4\n↓\n↓\nq", true).await;
    assert_eq!(cancel, Err(Error("onboarding-cancelled")));
    assert_eq!(r.state.get("schema").unwrap().as_deref(), Some("2"));
    assert!(r.state.get("trash_policy").unwrap().is_none());
    assert_eq!(r.count("events", "1=1"), 0);
    // Opting into future reads leaves every existing exclusion in place, also after restart.
    r.wizard("\n\nt3\n\n→\n", true).await.0.unwrap();
    r.reopen();
    assert_eq!(r.state.get("schema").unwrap().as_deref(), Some("3"));
    assert_eq!(
        r.state.get("trash_policy").unwrap().as_deref(),
        Some("trash-read")
    );
    r.cycle(now + 2).await.unwrap();
    assert_eq!(r.count("copies", "stage='held'"), 131);
    assert_eq!(r.count("events", "action<>'read'"), 0);
    // The forecast is read-only. Even an explicit batch choice can still be cancelled.
    let (cancel, screen) = r.wizard("\n\nt4\n↓\n↓\nq", true).await;
    assert_eq!(cancel, Err(Error("onboarding-cancelled")));
    assert_eq!(
        r.state.get("trash_policy").unwrap().as_deref(),
        Some("trash-read")
    );
    assert!(screen.contains("기존 메일 변경 예상 · 131통"));
    assert!(screen.contains("기존 131통에도 적용"));
    assert!(screen.contains("이번에 처리할 메일 합계 131통"));
    assert!(screen.contains("Gmail 가져오기·연결 0통"));
    assert_eq!(r.count("events", "1=1"), 0);
    // Just pressing Enter on the forecast selects future-only.
    r.wizard("\n\nt3\n↓\n\n→\n", true).await.0.unwrap();
    assert_eq!(r.count("events", "1=1"), 0);
    r.wizard("\n\nt3\n↓\n↓\n→\n", true).await.0.unwrap();
    assert_eq!(
        r.count("events", "stage='pending' AND action='trash-read'"),
        131
    );
    assert!(r.source.writes.is_empty());
    // A restored copy drops out, and a replacement message with a reused UID is never touched.
    r.gmail.mail.get_mut("old0").unwrap().trash = false;
    r.source
        .mail
        .get_mut(&("INBOX".into(), 2))
        .unwrap()
        .raw
        .push(b'!');
    r.reopen();
    assert_eq!(r.cycle(now + 3).await.unwrap().read_events, 129);
    assert_eq!(r.count("copies", "stage='trash_done'"), 129);
    assert_eq!(r.source.writes.len(), 129);
    assert!(!r.source.mail[&("INBOX".into(), 1)].seen);
    assert!(!r.source.mail[&("INBOX".into(), 2)].seen);
    assert_eq!(r.cycle(now + 60).await.unwrap().read_events, 0);
    assert_eq!(r.gmail.inserts, 0);
    assert!(r.gmail.linked_labels.is_empty());
}

#[tokio::test]
async fn future_trash_policy_distinguishes_keep_conditional_read_read_and_move() {
    for (choice, key) in [
        (1, "keep"),
        (2, "trash-if-read"),
        (3, "trash-read"),
        (4, "trash-move"),
    ] {
        let mut r = Rig::inactive_with_transport(GmailTransport::Imap);
        let answer = if choice == 1 {
            "\n\n→\n".into()
        } else {
            format!("\n\nt{choice}\n\n→\n")
        };
        r.first_start(&answer).await.0.unwrap();
        let now = r.state.folder("INBOX").unwrap().unwrap().activated;
        r.source.add("INBOX", mail(false, now + 1));
        assert_eq!(r.cycle(now + 2).await.unwrap().copied, 1);
        // A deletion flag in another Gmail folder is not entry into Trash.
        r.gmail.mail.get_mut("new1").unwrap().deleted = true;
        assert_eq!(r.cycle(now + 3).await.unwrap().read_events, 0);
        assert_eq!(r.count("events", "action<>'read'"), 0);
        r.gmail.mail.get_mut("new1").unwrap().deleted = false;
        r.gmail.mail.get_mut("new1").unwrap().trash = true;
        r.reopen();
        assert_eq!(r.state.get("trash_policy").unwrap().as_deref(), Some(key));
        let report = r.cycle(now + 4).await.unwrap();
        assert_eq!(report.read_events, usize::from(choice == 3));
        assert_eq!(report.moved_to_trash, usize::from(choice == 4));
        r.gmail.mail.get_mut("new1").unwrap().seen = true;
        assert_eq!(
            r.cycle(now + 5).await.unwrap().read_events,
            usize::from(choice == 2)
        );
        if choice == 4 {
            assert!(!r.source.mail.contains_key(&("INBOX".into(), 1)));
            assert!(!r.source.mail[&("Trash".into(), 1)].seen);
        } else {
            let original = r.source.mail.get_mut(&("INBOX".into(), 1)).unwrap();
            assert_eq!(original.seen, choice != 1);
            original.seen = false;
        }
        assert_eq!(r.cycle(now + 6).await.unwrap().read_events, 0);
        assert!(r.gmail.mail["new1"].trash);
    }
}

#[tokio::test]
async fn future_only_baselines_existing_linked_trash_and_rearms_after_restore() {
    let mut r = Rig::new().await;
    r.source.add("INBOX", mail(false, START + 1));
    r.cycle(START + 2).await.unwrap();
    r.gmail.mail.get_mut("new1").unwrap().trash = true;
    r.wizard("\n\n↑↑\n3\n\n→\n", true).await.0.unwrap();
    r.reopen();
    assert_eq!(r.cycle(START + 3).await.unwrap().read_events, 0);
    r.gmail.mail.get_mut("new1").unwrap().trash = false;
    r.cycle(START + 4).await.unwrap();
    r.gmail.mail.get_mut("new1").unwrap().trash = true;
    assert_eq!(r.cycle(START + 5).await.unwrap().read_events, 1);
}

#[tokio::test]
async fn first_install_trash_forecast_excludes_unread_gmail_mismatches_duplicates_and_other_folders()
 {
    let mut r = Rig::inactive_with_transport(GmailTransport::Imap);
    r.config.initial_import = InitialImport::Unread;
    for n in 0..5 {
        existing_trash_mail(&mut r, n, n != 1);
    }
    r.gmail
        .mail
        .get_mut("old2")
        .unwrap()
        .raw
        .as_mut()
        .unwrap()
        .push(b'!');
    let other = r.source.mail[&("INBOX".into(), 4)].raw.clone();
    r.gmail.existing("same-id-outside-trash", &other, true);
    r.gmail.mail.get_mut("old4").unwrap().trash = false;
    let (result, screen) = r.first_start("\n\nt2\n↓\n↓\n→\n").await;
    result.unwrap();
    assert!(screen.contains("기존 메일 변경 예상 · 1통"));
    assert!(screen.contains("Gmail 가져오기·연결 4통"));
    assert!(screen.contains("이번에 처리할 메일 합계 5통"));
    assert_eq!(
        r.count("events", "action='trash-if-read' AND stage='pending'"),
        1
    );
    r.cycle(postnaru::now() + 1).await.unwrap();
    assert_eq!(r.source.writes, [("INBOX".into(), 1)]);
}

#[tokio::test]
async fn restoring_an_approved_item_before_start_requires_a_new_forecast() {
    let mut r = Rig::inactive_with_transport(GmailTransport::Imap);
    r.config.initial_import = InitialImport::Unread;
    let id = existing_trash_mail(&mut r, 1, false);
    r.gmail.restore_on_inventory = Some((2, id));
    let (result, screen) = r.first_start("\n\nt4\n↓\n↓\n→\nq").await;
    assert_eq!(result, Err(Error("onboarding-cancelled")));
    assert!(screen.contains("기존 메일 변경 예상 · 1통"));
    assert!(screen.contains("휴지통 대상이 바뀌었습니다"));
    assert_eq!(r.state.get("active").unwrap().as_deref(), Some("0"));
    assert_eq!(r.count("copies", "1=1"), 0);
    assert_eq!(r.count("events", "1=1"), 0);
    assert!(r.source.mail.contains_key(&("INBOX".into(), 1)));
}

#[tokio::test]
async fn an_explicit_old_read_can_be_followed_by_a_separately_approved_move() {
    let mut r = Rig::inactive_with_transport(GmailTransport::Imap);
    r.config.initial_import = InitialImport::Unread;
    existing_trash_mail(&mut r, 1, false);
    r.first_start("\n\nt3\n↓\n↓\n→\n").await.0.unwrap();
    let now = postnaru::now();
    assert_eq!(r.cycle(now + 1).await.unwrap().read_events, 1);
    let (result, screen) = r.wizard("\n\nt4\n↓\n↓\n→\n", true).await;
    result.unwrap();
    assert!(screen.contains("기존 메일 변경 예상 · 1통"));
    assert_eq!(r.cycle(now + 2).await.unwrap().moved_to_trash, 1);
    assert!(r.source.mail[&("Trash".into(), 1)].seen);
}

#[tokio::test]
async fn uncertain_move_is_never_replayed_after_restart_or_reconfiguration() {
    let mut r = Rig::inactive_with_transport(GmailTransport::Imap);
    r.config.initial_import = InitialImport::Unread;
    existing_trash_mail(&mut r, 1, false);
    r.first_start("\n\nt4\n↓\n↓\n→\n").await.0.unwrap();
    r.source.lost_store = true;
    let now = postnaru::now();
    assert_eq!(r.cycle(now + 1).await.unwrap().moved_to_trash, 0);
    assert_eq!(
        r.count("events", "stage='uncertain' AND action='trash-move'"),
        1
    );
    assert_eq!(
        r.count("copies", "stage='held' AND error='trash-write-uncertain'"),
        1
    );
    r.reopen();
    let recovered = r.cycle(now + 120).await.unwrap();
    assert_eq!(
        (
            recovered.confirmed_trash_moves,
            recovered.moved_to_trash,
            recovered.problems
        ),
        (1, 0, 0)
    );
    assert_eq!(r.count("copies", "stage='trash_done' AND error IS NULL"), 1);
    assert_eq!(
        r.count(
            "events",
            "stage='done' AND action='trash-move' AND error IS NULL"
        ),
        1
    );
    assert_eq!(r.cycle(now + 121).await.unwrap().confirmed_trash_moves, 0);
    let (result, screen) = r.wizard("\n\nt4\n↓\n\n→\n", true).await;
    result.unwrap();
    assert!(screen.contains("기존 메일 변경 예상 · 0통"));
    assert_eq!(r.count("events", "action='trash-move'"), 1);
    assert_eq!(
        r.source.mail.keys().filter(|(f, _)| f == "Trash").count(),
        1
    );
    assert_eq!(r.gmail.inserts, 0);
}

#[tokio::test]
async fn manual_review_only_completes_a_unique_move_and_preserves_a_manual_restore() {
    let mut r = Rig::with_epoch(0).await;
    r.state.set("trash_policy", "trash-move").unwrap();
    let original = mail(false, START + 1);
    let uid = r.source.add("INBOX", original.clone());
    r.cycle(START + 2).await.unwrap();
    r.gmail.mail.get_mut("new1").unwrap().trash = true;
    r.source.lost_store = true;
    r.cycle(START + 3).await.unwrap();
    r.reopen();
    let key = ("Trash".to_owned(), 1);
    for case in [
        "missing",
        "wrong date",
        "wrong body",
        "duplicate",
        "also in original folder",
        "offline",
        "other folder",
        "changed epoch",
        "incomplete DB update",
        "confirmed",
        "already done",
    ] {
        r.source
            .mail
            .retain(|(folder, n), _| !(folder == "Trash" || folder == "INBOX" && *n >= uid));
        r.source.search_error = None;
        r.source.folders.get_mut("INBOX").unwrap().0 = 0;
        let mut folders = r.config.folders.clone();
        let mut candidate = original.clone();
        match case {
            "wrong date" => candidate.internal_date -= 1,
            "wrong body" => candidate.raw.push(b'!'),
            "duplicate" => {
                r.source.mail.insert(("Trash".into(), 40), original.clone());
            }
            "also in original folder" => {
                r.source
                    .mail
                    .insert(("INBOX".into(), uid + 9), original.clone());
            }
            "offline" => r.source.search_error = Some(Error("network-timeout")),
            "other folder" => folders = vec!["Other".into()],
            "changed epoch" => r.source.folders.get_mut("INBOX").unwrap().0 = 2,
            "incomplete DB update" => r
                .state
                .db
                .execute_batch(
                    "CREATE TRIGGER fail_confirm BEFORE UPDATE OF stage ON copies
                WHEN NEW.stage='trash_done' BEGIN SELECT RAISE(ABORT,'synthetic'); END",
                )
                .unwrap(),
            _ => (),
        }
        if case != "missing" {
            r.source.mail.insert(key.clone(), candidate);
        }
        let before = r
            .source
            .mail
            .iter()
            .map(|(k, m)| (k.clone(), hash(&m.raw), m.internal_date, m.seen))
            .collect::<Vec<_>>();
        let result = postnaru::trash::recheck_moves(
            &r.state,
            &mut r.source,
            &folders,
            START + 4,
            true,
            || Ok(()),
        )
        .await;
        if case == "incomplete DB update" {
            assert!(result.is_err());
            r.state
                .db
                .execute_batch("DROP TRIGGER fail_confirm")
                .unwrap();
        } else if case == "offline" {
            assert!(result.is_err());
        } else {
            assert_eq!(
                result.unwrap().confirmed,
                usize::from(case == "confirmed"),
                "{case}"
            );
        }
        let done = matches!(case, "confirmed" | "already done");
        assert_eq!(
            r.count("copies", "stage='trash_done'"),
            i64::from(done),
            "{case}"
        );
        assert_eq!(
            r.count("events", "stage='uncertain' AND action='trash-move'"),
            i64::from(!done),
            "{case}"
        );
        assert_eq!(
            r.source
                .mail
                .iter()
                .map(|(k, m)| (k.clone(), hash(&m.raw), m.internal_date, m.seen))
                .collect::<Vec<_>>(),
            before
        );
    }
}

#[tokio::test]
async fn dismissing_a_skip_only_closes_shown_notices_and_survives_restart() {
    let mut r = Rig::with_epoch(0).await;
    let folders = r.config.folders.clone();
    r.state.add_folder("Other", 0, 1, START).unwrap();
    for (folder, uid) in [("INBOX", 2), ("INBOX", 3), ("INBOX", 4), ("Other", 1)] {
        r.state
            .enqueue_initial(folder, 0, uid, START, START)
            .unwrap();
    }
    r.state
        .db
        .execute_batch(
            "UPDATE copies SET stage='held',error='existing-mail-in-spam-or-trash';
        UPDATE copies SET error='trash-write-uncertain' WHERE folder='INBOX' AND uid=3;
        UPDATE copies SET stage='pending',error=NULL WHERE uid=4;",
        )
        .unwrap();
    let first = r.state.skip_notice_token(&folders).unwrap().unwrap();
    r.state
        .db
        .execute_batch(
            "UPDATE copies SET stage='held',error='existing-mail-in-spam-or-trash' WHERE uid=4",
        )
        .unwrap();
    assert_eq!(r.state.dismiss_gmail_skips(&folders, &first).unwrap(), None);
    let current = r.state.skip_notice_token(&folders).unwrap().unwrap();
    assert_eq!(
        r.state.dismiss_gmail_skips(&folders, &current).unwrap(),
        Some(2)
    );
    r.reopen();
    let visible = r.state.queue_progress(&folders).unwrap();
    assert_eq!(
        (visible.held, visible.dismissed, visible.completed),
        (1, 2, 0)
    );
    assert_eq!(r.state.queue_progress(&["Other".into()]).unwrap().held, 1);
    assert_eq!(r.state.skip_notice_token(&folders).unwrap(), None);
    assert_eq!(
        r.count(
            "copies",
            "stage='held' AND error='existing-mail-in-spam-or-trash'"
        ),
        3
    );
    r.state
        .enqueue_initial("INBOX", 0, 5, START, START)
        .unwrap();
    r.state
        .db
        .execute_batch(
            "UPDATE copies SET stage='held',error='existing-mail-in-spam-or-trash' WHERE uid=5",
        )
        .unwrap();
    assert_eq!(
        r.state.dismiss_gmail_skips(&folders, &current).unwrap(),
        None
    );
    assert!(r.state.skip_notice_token(&folders).unwrap().is_some());
    assert_eq!(r.state.queue_progress(&folders).unwrap().held, 2);
}

#[tokio::test]
async fn review_key_bypasses_the_cooldown_between_regular_mail_operations() {
    let mut r = Rig::with_epoch(0).await;
    r.state.set("trash_policy", "trash-move").unwrap();
    r.source.add("INBOX", mail(false, START + 1));
    r.source.add("INBOX", mail(false, START + 2));
    r.cycle(START + 3).await.unwrap();
    r.gmail.mail.get_mut("new1").unwrap().trash = true;
    r.source.lost_store = true;
    r.cycle(START + 4).await.unwrap();
    r.state
        .db
        .execute(
            "UPDATE copies SET retry_at=? WHERE stage='held'",
            [START + 3600],
        )
        .unwrap();
    let mut polls = 0;
    let mut replies = Vec::new();
    let report = engine::cycle_with_updates(
        &mut r.state,
        &mut r.source,
        &mut r.gmail,
        &r.config,
        START + 5,
        10,
        |_, update| {
            match update {
                engine::CycleUpdate::ReviewRequest(request) => {
                    polls += 1;
                    *request = polls == 2;
                }
                engine::CycleUpdate::ReviewFinished(n, issue) => replies.push((n, issue)),
                _ => (),
            }
            Ok(())
        },
    )
    .await
    .unwrap();
    assert_eq!(replies, [(1, None)]);
    assert_eq!(
        (
            report.confirmed_trash_moves,
            report.moved_to_trash,
            report.problems
        ),
        (1, 0, 0)
    );
    assert_eq!(
        r.state
            .queue_progress(&r.config.folders)
            .unwrap()
            .completed_moves,
        1
    );
}

#[tokio::test]
async fn monitor_controls_queue_a_read_only_review_and_acknowledge_only_visible_skips() {
    use postnaru::progress::{Feed, Frame};
    use tokio::net::UnixDatagram;
    let r = Rig::with_epoch(0).await;
    let folders = &r.config.folders;
    r.state
        .enqueue_initial("INBOX", 0, 2, START, START)
        .unwrap();
    r.state
        .db
        .execute_batch(
            "UPDATE copies SET stage='held',error='existing-mail-in-spam-or-trash' WHERE uid=2",
        )
        .unwrap();
    let mut frame = Frame::default();
    let (counts, reasons) = r.state.queue_progress_with_reasons(folders).unwrap();
    frame.observe(counts, reasons, None);
    frame.refresh_notices(&r.state, folders).unwrap();
    let feed = Feed::open(&r.config.state_dir).unwrap();
    let path = r.config.state_dir.join("monitor-actions.sock");
    let socket = UnixDatagram::unbound().unwrap();
    let token = r.state.skip_notice_token(folders).unwrap().unwrap();
    let mut review = false;
    let dismiss = format!("D{token}");
    for (request, wants_review, visible) in [
        ("Dinvalid", false, 1),
        ("R", true, 1),
        (dismiss.as_str(), true, 0),
    ] {
        socket.send_to(request.as_bytes(), &path).await.unwrap();
        Feed::actions_ready(Some(&feed)).await.unwrap();
        feed.accept_actions(&r.state, folders, &mut frame, &mut review)
            .unwrap();
        assert_eq!(review, wants_review);
        assert_eq!(r.state.queue_progress(folders).unwrap().held, visible);
    }
    assert_eq!(
        r.count(
            "copies",
            "stage='held' AND error='existing-mail-in-spam-or-trash'"
        ),
        1
    );
    drop(feed);
    assert!(!path.exists());
}

#[tokio::test]
async fn discarded_original_holds_only_its_receipt_even_after_an_explicit_retry() {
    let mut r = Rig::inactive_with_transport(GmailTransport::Imap);
    r.config.initial_import = InitialImport::Unread;
    r.source.add("INBOX", mail(false, START - 5));
    let mut other = mail(false, START - 2);
    other.raw.extend_from_slice(b"other");
    r.source.add("INBOX", other);
    r.gmail.existing("discarded", MIME, true);
    r.gmail.mail.get_mut("discarded").unwrap().trash = true;
    r.activate(START).await.unwrap();
    r.state.set("sync_existing_read", "1").unwrap();
    r.state
        .db
        .execute(
            "UPDATE copies SET stage='retry_requested',digest=? WHERE uid=1",
            [hash(MIME)],
        )
        .unwrap();
    let mut progress = Vec::new();
    let report = engine::cycle_with_progress(
        &mut r.state,
        &mut r.source,
        &mut r.gmail,
        &r.config,
        START + 1,
        5,
        |state, folders, issue| {
            progress.push((state.queue_progress(folders)?.to_string(), issue));
            Ok(())
        },
    )
    .await
    .unwrap();
    assert_eq!((report.copied, report.held, report.problems), (1, 1, 0));
    assert_eq!(
        progress.last().unwrap().0,
        "완료 1통 · 자동 재확인 0통 · 자동 처리 제외 1통 · 처리 대기 0통"
    );
    assert!(
        progress
            .iter()
            .any(|(_, e)| *e == Some(Error("existing-mail-in-spam-or-trash")))
    );
    assert_eq!(r.state.get("last_error").unwrap().as_deref(), Some(""));
    r.gmail.mail.get_mut("discarded").unwrap().trash = false;
    r.reopen();
    assert_eq!(r.cycle(START + 3600).await.unwrap().problems, 0);
    assert_eq!(r.count("copies", "stage='held' AND attempts=0"), 1);
    assert!(r.gmail.linked_labels.is_empty());
    assert!(r.source.writes.is_empty());
    assert_eq!(r.gmail.inserts, 1);
}

#[tokio::test]
async fn monitor_counts_every_persisted_exclusion_in_the_selected_folders_after_restart() {
    let mut r = Rig::new().await;
    let epoch = r.state.folder("INBOX").unwrap().unwrap().epoch;
    for uid in 1..=131 {
        r.state
            .enqueue_initial("INBOX", epoch, uid, START, START)
            .unwrap();
    }
    r.state.add_folder("Other", epoch, 1, START).unwrap();
    r.state
        .enqueue_initial("Other", epoch, 1, START, START)
        .unwrap();
    r.state
        .db
        .execute_batch(
            "UPDATE copies SET stage='held', error='existing-mail-in-spam-or-trash';
         UPDATE copies SET error='unrecognized-private-text' WHERE folder='Other'",
        )
        .unwrap();
    r.reopen();
    let (counts, reasons) = r
        .state
        .queue_progress_with_reasons(&r.config.folders)
        .unwrap();
    assert_eq!((counts.held, counts.retrying, counts.waiting), (131, 0, 0));
    assert_eq!(reasons.len(), 1);
    assert_eq!(
        reasons["Gmail 스팸함이나 휴지통에 있던 메일과 중복될 수 있어 가져오지 않았습니다."],
        131
    );
    let (counts, reasons) = r
        .state
        .queue_progress_with_reasons(&["Other".into()])
        .unwrap();
    assert_eq!(counts.held, 1);
    assert_eq!(reasons["저장된 기록에서 사유를 확인할 수 없음"], 1);
}

#[tokio::test]
async fn exclusion_reasons_match_the_action_on_each_message_even_when_event_totals_coincide() {
    let mut r = Rig::new().await;
    let epoch = r.state.folder("INBOX").unwrap().unwrap().epoch;
    for uid in 1..=6 {
        r.state
            .enqueue_initial("INBOX", epoch, uid, START, START)
            .unwrap();
    }
    // 1: two move receipts for one mail. 2: read. 3: both. 4: no receipt.
    // 5: the separate Gmail match. 6: a completed mail with its own move to check.
    r.state
        .db
        .execute_batch(
            "
        UPDATE copies SET stage='held', error='trash-write-uncertain';
        UPDATE copies SET error='existing-mail-in-spam-or-trash' WHERE uid=5;
        UPDATE copies SET stage='done', error=NULL WHERE uid=6;
        INSERT INTO events(copy_id, created, stage, action)
          SELECT id, 1, 'uncertain', 'trash-move' FROM copies WHERE uid IN (1,3,6);
        INSERT INTO events(copy_id, created, stage, action)
          SELECT id, 2, 'uncertain', 'trash-move' FROM copies WHERE uid=1;
        INSERT INTO events(copy_id, created, stage, action)
          SELECT id, 3, 'uncertain', 'trash-read' FROM copies WHERE uid IN (2,3);
    ",
        )
        .unwrap();
    r.reopen();
    let (counts, reasons) = r
        .state
        .queue_progress_with_reasons(&r.config.folders)
        .unwrap();
    assert_eq!((counts.completed, counts.held), (1, 5));
    assert_eq!((counts.naver.move_check, counts.naver.read_check), (3, 2));
    assert_eq!(
        reasons["네이버 휴지통에 있는지 아직 확인하지 못했습니다."],
        1
    );
    assert_eq!(
        reasons["네이버에서 읽음으로 표시하려 했지만 결과를 확인하지 못했습니다."],
        1
    );
    assert_eq!(reasons["네이버 휴지통 처리 결과를 확인할 수 없음"], 2);
    assert_eq!(
        reasons["Gmail 스팸함이나 휴지통에 있던 메일과 중복될 수 있어 가져오지 않았습니다."],
        1
    );
    let remaining = counts.naver.outside_exclusions(&reasons);
    assert_eq!((remaining.move_check, remaining.read_check), (2, 1));
}

#[tokio::test]
async fn cycle_summary_distinguishes_new_holds_from_older_holds_and_outstanding_checks() {
    let mut r = Rig::inactive_with_transport(GmailTransport::Imap);
    r.config.initial_import = InitialImport::Unread;
    for n in 1..=34 {
        let mut message = mail(false, START - n);
        message.raw = format!("Message-ID: <{n}@example.invalid>\r\n\r\nTest\r\n").into_bytes();
        if n > 9 {
            let id = format!("discarded-{n}");
            r.gmail.existing(&id, &message.raw, false);
            r.gmail.mail.get_mut(&id).unwrap().trash = true;
        }
        r.source.add("INBOX", message);
    }
    r.activate(START).await.unwrap();
    r.state
        .db
        .execute(
            "UPDATE copies SET stage='held',error='existing-mail-in-spam-or-trash' WHERE uid<=2",
            [],
        )
        .unwrap();
    r.state.db.execute(
        "UPDATE copies SET error='network-timeout',attempts=1,retry_at=? WHERE uid BETWEEN 3 AND 9",
        [START + 600],
    ).unwrap();

    let report = r.cycle(START + 1).await.unwrap();
    assert_eq!(
        report.to_string(),
        "이번 처리 · 자동 처리에서 25통 제외\n  제외 사유 · 25통 · Gmail 스팸함이나 휴지통에 있던 메일과 중복될 수 있어 가져오지 않았습니다.\n동기화 기록에 남은 확인 항목 7건 (이전 기록 포함)"
    );
    assert_eq!(
        serde_json::to_value(&report).unwrap(),
        serde_json::json!({"copied":0,"linked":0,"recovered":0,"read_events":0,"held":25,"problems":7})
    );
    let overall = r.state.queue_progress(&r.config.folders).unwrap();
    assert_eq!((overall.held, overall.retrying), (27, 7));
    assert_eq!(
        r.cycle(START + 2).await.unwrap().to_string(),
        "이번 처리 · 새로 처리한 메일이 없습니다.\n동기화 기록에 남은 확인 항목 7건 (이전 기록 포함)"
    );
    assert_eq!(r.gmail.inserts, 0);
    assert!(r.source.writes.is_empty());
}

#[tokio::test]
async fn read_checks_report_real_work_even_when_mail_totals_stay_the_same() {
    use engine::Work::{Account, DiscoverMailboxes, GmailRead, Mail, Mailboxes, NaverRead};
    let mut r = Rig::new().await;
    r.source.add("INBOX", mail(false, START + 1));
    r.source.add("INBOX", mail(false, START + 2));
    let mut steps = Vec::new();
    for time in [START + 3, START + 90] {
        steps.clear();
        let report = engine::cycle_with_updates(
            &mut r.state,
            &mut r.source,
            &mut r.gmail,
            &r.config,
            time,
            5,
            |_, update| {
                if let engine::CycleUpdate::Working(work) = update {
                    steps.push(work);
                }
                Ok(())
            },
        )
        .await
        .unwrap();
        if time == START + 3 {
            assert_eq!(report.copied, 2);
            assert_eq!(
                steps,
                [
                    DiscoverMailboxes,
                    Account,
                    Mailboxes,
                    Mail,
                    Mail,
                    GmailRead,
                    GmailRead
                ]
            );
            r.gmail.mail.get_mut("new1").unwrap().seen = true;
        } else {
            assert_eq!((report.copied, report.read_events), (0, 1));
            assert_eq!(
                steps,
                [
                    DiscoverMailboxes,
                    Account,
                    Mailboxes,
                    GmailRead,
                    GmailRead,
                    NaverRead
                ]
            );
        }
    }
}

#[tokio::test]
async fn lookup_and_label_timeouts_back_off_while_another_ready_receipt_finishes() {
    let mut r = Rig::inactive_with_transport(GmailTransport::Imap);
    r.config.initial_import = InitialImport::Unread;
    r.config.max_copies_per_cycle = 1;
    r.source.add("INBOX", mail(false, START - 2));
    let mut other = mail(false, START - 1);
    other.raw.extend_from_slice(b"other");
    r.source.add("INBOX", other);
    r.gmail.existing("original", MIME, false);
    r.activate(START).await.unwrap();
    r.gmail.original_search_error = Some(Error("network-timeout"));
    assert_eq!(r.cycle(START + 1).await.unwrap().problems, 1);
    assert_eq!(
        r.count(
            "copies",
            "uid=1 AND error='gmail-original-search-timeout' AND attempts=1"
        ),
        1
    );
    assert_eq!(r.gmail.inserts, 0);
    r.gmail.original_search_error = None;
    assert_eq!(r.cycle(START + 60).await.unwrap().copied, 1);
    assert_eq!(r.count("copies", "uid=2 AND stage='done'"), 1);
    r.gmail.label_error = Some(Error("network-timeout"));
    assert_eq!(r.cycle(START + 70).await.unwrap().problems, 1);
    assert_eq!(
        r.count(
            "copies",
            "uid=1 AND stage='linking' AND gmail_id='original' AND error='gmail-label-timeout'"
        ),
        1
    );
    r.reopen();
    r.gmail.label_error = None;
    assert_eq!(r.cycle(START + 71).await.unwrap().linked, 0);
    assert_eq!(r.cycle(START + 300).await.unwrap().linked, 1);
    assert_eq!(r.gmail.inserts, 1);
}

#[tokio::test]
async fn one_existing_gmail_message_cannot_be_bound_to_two_naver_receipts() {
    let mut r = Rig::inactive_with_transport(GmailTransport::Imap);
    r.config.initial_import = InitialImport::Unread;
    r.config.gmail_label_override = Some(String::new());
    r.source.add("INBOX", mail(false, START - 2));
    r.source.add("INBOX", mail(false, START - 1));
    r.gmail.existing("prior", MIME, false);
    r.activate(START).await.unwrap();
    let report = r.cycle(START + 1).await.unwrap();
    assert_eq!((report.linked, report.problems, r.gmail.inserts), (1, 1, 0));
    assert_eq!(
        report.to_string(),
        "이번 처리 · 기존 Gmail 메일과 연결 1통 · 자동 처리에서 1통 제외\n  이번에 마치지 못한 확인 1건\n동기화 기록에 남은 확인 항목 1건 (이전 기록 포함)"
    );
    assert_eq!(
        r.count("copies", "stage='held' AND error='existing-already-linked'"),
        1
    );
    assert!(r.gmail.linked_labels.is_empty());
    assert!(r.source.writes.is_empty());
}

#[tokio::test]
async fn a_lost_label_reply_uses_the_cycle_budget_before_the_next_unconfirmed_receipt() {
    let mut r = Rig::inactive_with_transport(GmailTransport::Imap);
    r.config.initial_import = InitialImport::Unread;
    r.config.max_copies_per_cycle = 1;
    for (uid, id) in [(1, "first"), (2, "second")] {
        let mut item = mail(false, START - uid);
        item.raw.extend_from_slice(id.as_bytes());
        r.gmail.existing(id, &item.raw, false);
        r.source.add("INBOX", item);
    }
    r.activate(START).await.unwrap();
    for (key, item) in &r.source.mail {
        r.state
            .db
            .execute(
                "UPDATE copies SET stage='in_flight',digest=? WHERE uid=?",
                rusqlite::params![hash(&item.raw), key.1],
            )
            .unwrap();
    }
    r.gmail.label_error = Some(Error("network"));
    let report = r.cycle(START + 1).await.unwrap();
    assert_eq!((report.linked, report.problems, r.gmail.inserts), (0, 2, 0));
    assert_eq!(r.gmail.linked_labels.len(), 1);
    assert_eq!(r.count("copies", "stage='linking'"), 1);
    assert_eq!(r.count("copies", "stage='in_flight'"), 1);
}

#[tokio::test]
async fn old_unread_and_existing_gmail_are_untouched() {
    for transport in [GmailTransport::Api, GmailTransport::Imap] {
        let mut r = Rig::inactive_with_transport(transport);
        r.source.add("INBOX", mail(false, START - 500));
        r.gmail.existing("old", MIME, false);
        let original = r.gmail.mail["old"].raw.clone();
        r.activate(START).await.unwrap();
        r.cycle(START + 1).await.unwrap();
        assert_eq!(r.gmail.inserts, 0);
        assert_eq!(r.gmail.labels, 0);
        assert!(!r.source.mail[&("INBOX".into(), 1)].seen);
        r.source.add("INBOX", mail(false, START + 2));
        let report = r.cycle(START + 3).await.unwrap();
        assert_eq!((r.gmail.inserts, report.linked), (1, 0));
        assert!(!r.gmail.mail["old"].seen);
        assert_eq!(r.gmail.mail["old"].raw, original);
        assert_eq!(r.count("copies", "gmail_id='old'"), 0);
        assert!(r.gmail.linked_labels.is_empty());
        assert!(r.source.writes.is_empty());
    }
}

#[tokio::test]
async fn narrowing_onboarding_does_not_adopt_an_unconfirmed_arrival_outside_the_new_scope() {
    let mut r = Rig::inactive_with_transport(GmailTransport::Imap);
    let now = postnaru::now();
    r.activate(now - 100).await.unwrap();
    r.source.add("INBOX", mail(false, now - 80));
    r.gmail.lose_write_without_delivery = true;
    r.cycle(now - 70).await.unwrap();
    assert_eq!(r.count("copies", "stage='in_flight'"), 1);
    r.gmail.existing("prior", MIME, true);
    r.gmail.lose_write_without_delivery = false;

    State::reset_onboarding(&r.config.state_dir, &r.config).unwrap();
    r.first_start("\n1\n→\n").await.0.unwrap();
    r.reopen();
    let report = r.cycle(now + 100).await.unwrap();
    assert_eq!((report.copied, report.linked, report.recovered), (0, 0, 0));
    assert_eq!(
        r.count("copies", "stage='marker_only' AND gmail_id IS NULL"),
        1
    );
    assert!(r.gmail.linked_labels.is_empty());

    State::reset_onboarding(&r.config.state_dir, &r.config).unwrap();
    r.first_start("\n2\n→\n").await.0.unwrap();
    let report = r.cycle(now + 200).await.unwrap();
    assert_eq!((report.copied, report.linked, report.problems), (0, 1, 0));
    assert_eq!(r.gmail.linked_labels["prior"], "PostNaru");
    assert!(r.source.writes.is_empty());
}

#[tokio::test]
async fn baseline_snapshot_race_and_new_folder_boundary() {
    let mut r = Rig::new().await;
    r.source.add("Later", mail(false, START - 50));
    r.source.after_snapshot = Some(mail(false, START + 2));
    r.config.folders.push("Later".into());
    r.cycle(START + 1).await.unwrap();
    assert!(r.state.folder("Later").unwrap().is_none());
    // A new arrival between snapshot and its durable write must remain in the range.
    r.source.after_snapshot = Some(mail(false, START + 4));
    engine::add_folder(&r.state, &mut r.source, "Later", START + 3)
        .await
        .unwrap();
    r.reopen();
    r.cycle(START + 5).await.unwrap();
    assert_eq!(r.count("copies", "folder='Later' AND uid=1"), 0);
    assert_eq!(
        r.count("copies", "folder='Later' AND uid=2 AND stage='done'"),
        1
    );
}

#[tokio::test]
async fn downtime_arrivals_and_failed_fetch_survive_cursor_progress() {
    let mut r = Rig::new().await;
    r.source.add("INBOX", mail(false, START + 20));
    r.source.add("INBOX", mail(false, START + 21));
    r.reopen();
    r.cycle(START + 30).await.unwrap();
    assert_eq!(r.gmail.inserts, 2);
    r.reopen();
    r.cycle(START + 90).await.unwrap();
    assert_eq!(r.gmail.inserts, 2);
}

#[tokio::test]
async fn initial_seen_is_a_baseline_not_a_read_event() {
    let mut r = Rig::new().await;
    r.source.add("INBOX", mail(true, START + 1));
    r.cycle(START + 2).await.unwrap();
    assert!(r.gmail.mail["new1"].seen);
    assert!(r.source.writes.is_empty());
    assert_eq!(r.count("events", "1"), 0);
    r.source.mail.get_mut(&("INBOX".into(), 2)).unwrap().seen = false;
    r.cycle(START + 60).await.unwrap();
    assert!(!r.source.mail[&("INBOX".into(), 2)].seen);
}

#[tokio::test]
async fn changing_or_disabling_the_label_preserves_existing_mail_and_read_tracking() {
    let mut r = Rig::new().await;
    for (i, setting) in [None, Some("Naver"), Some("")].into_iter().enumerate() {
        r.state
            .set_copy_label(&r.config, setting.unwrap_or("PostNaru"))
            .unwrap();
        r.reopen();
        let timestamp = START + i as i64 + 1;
        r.source.add("INBOX", mail(false, timestamp));
        assert_eq!(r.cycle(timestamp).await.unwrap().copied, 1);
    }
    assert_eq!(r.gmail.labels, 2);
    assert_eq!(
        r.gmail.insert_labels,
        [Some("PostNaru".into()), Some("Naver".into()), None]
    );
    r.state.set_copy_label(&r.config, "PostNaru").unwrap();
    r.reopen();
    for message in r.gmail.mail.values_mut() {
        message.seen = true;
    }
    let report = r.cycle(START + 60).await.unwrap();
    assert_eq!(
        (report.copied, report.read_events, report.problems),
        (0, 3, 0)
    );
    assert_eq!(
        r.source.writes,
        [
            ("INBOX".into(), 2),
            ("INBOX".into(), 3),
            ("INBOX".into(), 4)
        ]
    );
    assert_eq!((r.gmail.inserts, r.gmail.labels), (3, 2));
}

#[tokio::test]
async fn per_message_read_is_one_way_and_not_replayed() {
    let mut r = Rig::new().await;
    r.source.add("INBOX", mail(false, START + 1));
    r.source.add("INBOX", mail(false, START + 2));
    r.cycle(START + 3).await.unwrap();
    assert!(r.source.writes.is_empty());
    r.gmail.mail.get_mut("new2").unwrap().seen = true;
    r.cycle(START + 4).await.unwrap();
    assert_eq!(r.source.writes, vec![("INBOX".into(), 3)]);
    assert!(!r.source.mail[&("INBOX".into(), 2)].seen);
    r.source.mail.get_mut(&("INBOX".into(), 3)).unwrap().seen = false;
    r.reopen();
    r.cycle(START + 5).await.unwrap();
    assert!(!r.source.mail[&("INBOX".into(), 3)].seen);
    r.gmail.mail.get_mut("new2").unwrap().seen = false;
    r.cycle(START + 6).await.unwrap();
    assert_eq!(r.source.writes.len(), 1);
    r.gmail.mail.get_mut("new2").unwrap().seen = true;
    r.cycle(START + 7).await.unwrap();
    assert_eq!(r.source.writes.len(), 2);
}

#[tokio::test]
async fn trash_deletion_and_archival_do_not_recreate_or_propagate() {
    let mut r = Rig::new().await;
    r.source.add("INBOX", mail(false, START + 1));
    r.cycle(START + 2).await.unwrap();
    r.gmail.mail.get_mut("new1").unwrap().trash = true;
    r.gmail.mail.get_mut("new1").unwrap().seen = true;
    r.cycle(START + 3).await.unwrap();
    assert!(r.source.writes.is_empty());
    r.gmail.mail.get_mut("new1").unwrap().trash = false;
    r.cycle(START + 4).await.unwrap();
    assert!(r.source.writes.is_empty());
    r.gmail.mail.remove("new1");
    r.cycle(START + 5).await.unwrap();
    r.reopen();
    r.cycle(START + 60).await.unwrap();
    assert_eq!(r.gmail.inserts, 1);
    assert_eq!(r.count("copies", "stage='gone'"), 1);
    assert!(!r.source.mail[&("INBOX".into(), 2)].seen);
}

#[tokio::test]
async fn duplicate_or_absent_message_ids_do_not_merge_normal_arrivals() {
    let mut r = Rig::new().await;
    r.source.add("INBOX", mail(false, START + 1));
    r.source.add("INBOX", mail(false, START + 2));
    let missing = String::from_utf8(MIME.to_vec())
        .unwrap()
        .replace("Message-ID: <repeated@example.invalid>\r\n", "")
        .into_bytes();
    r.source.add(
        "INBOX",
        Mail {
            raw: missing.clone(),
            seen: false,
            internal_date: START + 3,
        },
    );
    r.source.add(
        "INBOX",
        Mail {
            raw: missing,
            seen: false,
            internal_date: START + 4,
        },
    );
    r.cycle(START + 5).await.unwrap();
    assert_eq!(r.gmail.inserts, 4);
    // Identical bytes AND receive timestamp are ambiguous, retained for review, never silently deduplicated.
    r.source.add("INBOX", mail(false, START + 2));
    r.cycle(START + 6).await.unwrap();
    assert_eq!(r.gmail.inserts, 4);
    assert_eq!(
        r.count("copies", "stage='held' AND error='ambiguous-arrival'"),
        1
    );
}

#[tokio::test]
async fn moved_old_mail_and_boundary_second_are_held() {
    let mut r = Rig::new().await;
    r.source.add("INBOX", mail(false, START - 100));
    r.source.add("INBOX", mail(false, START));
    r.cycle(START + 1).await.unwrap();
    assert_eq!(r.gmail.inserts, 0);
    assert_eq!(r.count("copies", "stage='held'"), 2);
}

#[tokio::test]
async fn interrupted_copy_finishes_only_its_saved_label_after_restart() {
    let mut r = Rig::inactive_with_transport(GmailTransport::Imap);
    r.config.gmail_label_override = Some("Naver".into());
    r.activate(START).await.unwrap();
    r.source.add("INBOX", mail(false, START + 1));
    r.gmail.lose_response = true;
    r.cycle(START + 2).await.unwrap();
    r.gmail.mail.get_mut("new1").unwrap().missing_label = true;
    let t = START + 4000;
    let scanned = r.cycle(t).await.unwrap();
    assert_eq!(scanned.recovered, 0);
    assert_eq!(
        r.count("copies", "stage='label_pending' AND gmail_id='new1'"),
        1
    );
    r.reopen();
    r.gmail.label_error = Some(Error("network-timeout"));
    r.cycle(t + 1).await.unwrap();
    assert_eq!(
        r.count(
            "copies",
            "stage='label_pending' AND error='gmail-label-timeout'"
        ),
        1
    );
    r.gmail.label_error = None;
    r.config.gmail_label_override = Some("Changed".into());
    assert_eq!(r.cycle(t + 4000).await.unwrap().recovered, 1);
    assert_eq!(r.gmail.linked_labels["new1"], "Naver");
    assert_eq!(r.count("copies", "stage='done' AND gmail_id='new1'"), 1);
    assert_eq!(r.gmail.inserts, 1);
    assert!(r.source.writes.is_empty());
    r.gmail.mail.get_mut("new1").unwrap().seen = true;
    assert_eq!(r.cycle(t + 4001).await.unwrap().read_events, 1);
    assert_eq!(r.cycle(t + 4002).await.unwrap().read_events, 0);
}

#[tokio::test]
async fn marker_only_receipt_never_reserves_a_label_write() {
    let mut r = Rig::inactive_with_transport(GmailTransport::Imap);
    r.config.gmail_label_override = Some("Naver".into());
    r.activate(START).await.unwrap();
    r.source.add("INBOX", mail(false, START + 1));
    r.gmail.lose_response = true;
    r.cycle(START + 2).await.unwrap();
    r.gmail.mail.get_mut("new1").unwrap().missing_label = true;
    r.state
        .db
        .execute(
            "UPDATE copies SET stage='marker_only' WHERE stage='in_flight'",
            [],
        )
        .unwrap();
    r.cycle(START + 4000).await.unwrap();
    assert_eq!(
        r.count(
            "copies",
            "stage='marker_only' AND error='copy-label-unverified' AND gmail_id IS NULL"
        ),
        1
    );
    assert_eq!(r.gmail.inserts, 1);
    assert!(r.gmail.linked_labels.is_empty());
}

#[tokio::test]
async fn lost_insert_response_recovers_without_reinsertion() {
    for (before, after) in [("Original", ""), ("", "NewLabel")] {
        let mut r = Rig::new().await;
        r.state.set_copy_label(&r.config, before).unwrap();
        r.source.add("INBOX", mail(false, START + 1));
        r.gmail.lose_response = true;
        r.cycle(START + 2).await.unwrap();
        assert_eq!(r.count("copies", "stage='in_flight'"), 1);
        r.state.set_copy_label(&r.config, after).unwrap();
        r.reopen();
        assert_eq!(r.cycle(START + 100).await.unwrap().recovered, 1);
        assert_eq!(r.gmail.recovery_labels, r.gmail.insert_labels);
        assert_eq!(r.gmail.inserts, 1);
        assert_eq!(r.count("copies", "stage='done'"), 1);
    }
}

#[tokio::test]
async fn v1_upgrade_keeps_completed_mail_and_the_original_label_of_uncertain_inserts() {
    let mut r = Rig::new().await;
    r.config.gmail_label = "Old-Label".into();
    r.state.set_copy_label(&r.config, "Old-Label").unwrap();
    r.source.add("INBOX", mail(false, START + 1));
    r.cycle(START + 2).await.unwrap();
    r.gmail.lose_response = true;
    r.source.add("INBOX", mail(false, START + 3));
    r.cycle(START + 4).await.unwrap();
    // Recreate the schema and binding an older release left on disk.
    r.state
        .db
        .execute("ALTER TABLE copies DROP COLUMN gmail_label", [])
        .unwrap();
    let legacy =
        hash(b"naver-imap\0synthetic@naver.com\0gmail-api\0synthetic@gmail.com\0Old-Label");
    r.state
        .db
        .execute_batch(
            "ALTER TABLE copies DROP COLUMN trash_state; ALTER TABLE events DROP COLUMN action",
        )
        .unwrap();
    r.state.set("schema", "1").unwrap();
    r.state.set("binding", &legacy).unwrap();
    r.config.gmail_label_override = Some(String::new());

    let readonly = State::open(&r.config.state_dir, &r.config, true).unwrap();
    assert_eq!(readonly.get("schema").unwrap().as_deref(), Some("1"));
    assert_eq!(readonly.status(false).unwrap().copies.len(), 2);
    assert_eq!(
        readonly
            .queue_progress(&r.config.folders)
            .unwrap()
            .naver
            .read_check,
        0
    );
    drop(readonly);
    assert_eq!(
        State::for_activation(&r.config.state_dir, &r.config).err(),
        Some(Error("state-already-exists"))
    );
    assert_eq!(r.state.get("schema").unwrap().as_deref(), Some("1"));
    let mut other = r.config.clone();
    other.naver_account = "other@naver.com".into();
    assert!(State::open(&r.config.state_dir, &other, false).is_err());
    r.state
        .db
        .execute_batch(
            "CREATE TRIGGER fail_upgrade BEFORE UPDATE ON meta WHEN NEW.key='schema'
        BEGIN SELECT RAISE(ABORT,'injected'); END;",
        )
        .unwrap();
    assert!(State::open(&r.config.state_dir, &r.config, false).is_err());
    assert_eq!(
        r.state.get("binding").unwrap().as_deref(),
        Some(legacy.as_str())
    );
    assert_eq!(
        r.count("pragma_table_info('copies')", "name='gmail_label'"),
        0
    );
    r.state.db.execute("DROP TRIGGER fail_upgrade", []).unwrap();

    r.reopen();
    assert_eq!(r.state.get("schema").unwrap().as_deref(), Some("3"));
    assert_eq!(r.state.folder("INBOX").unwrap().unwrap().activated, START);
    r.gmail.mail.get_mut("new1").unwrap().seen = true;
    let report = r.cycle(START + 100).await.unwrap();
    assert_eq!(
        (
            report.copied,
            report.recovered,
            report.read_events,
            report.problems
        ),
        (0, 1, 1, 0)
    );
    assert_eq!(r.gmail.recovery_labels, [Some("Old-Label".into())]);
    assert_eq!(r.count("copies", "stage='done'"), 2);
    assert_eq!(r.gmail.inserts, 2);
}

#[tokio::test]
async fn capability_failure_allows_a_fresh_send_only_before_append() {
    let mut r = Rig::inactive_with_transport(GmailTransport::Imap);
    let now = postnaru::now();
    r.activate(now).await.unwrap();
    r.source.add("INBOX", mail(false, now + 1));

    let error = Error("gmail-imap-extension-missing");
    r.gmail.reject_before_insert = Some(error);
    r.cycle(now + 2).await.unwrap();
    assert_eq!(r.gmail.inserts, 0);
    assert_eq!(
        r.count(
            "copies",
            "stage='prepared' AND error='gmail-imap-extension-missing'"
        ),
        1
    );

    r.reopen();
    r.gmail.reject_before_insert = None;
    r.gmail.error = Some(error); // The same failure, this time in get() after a successful APPEND.
    r.cycle(now + 4000).await.unwrap();
    assert_eq!(r.gmail.inserts, 1);
    assert_eq!(
        r.count(
            "copies",
            "stage='in_flight' AND error='gmail-imap-extension-missing'"
        ),
        1
    );

    r.reopen();
    r.gmail.error = None;
    assert_eq!(r.cycle(now + 8000).await.unwrap().recovered, 1);
    assert_eq!(r.gmail.inserts, 1);
}

#[tokio::test]
async fn zero_or_multiple_recovery_matches_never_resend_or_adopt() {
    let mut r = Rig::new().await;
    r.source.add("INBOX", mail(false, START + 1));
    r.gmail.lose_write_without_delivery = true;
    r.cycle(START + 2).await.unwrap();
    r.gmail.lose_write_without_delivery = false;
    r.reopen();
    r.cycle(START + 100).await.unwrap();
    assert_eq!(r.gmail.inserts, 0);
    assert_eq!(r.count("copies", "stage='in_flight'"), 1);
    let j = r
        .state
        .jobs("stage='in_flight'", i64::MAX)
        .unwrap()
        .pop()
        .unwrap();
    let raw = marked(MIME, &j.operation).unwrap();
    for id in ["a", "b"] {
        r.gmail.mail.insert(
            id.into(),
            Message {
                id: id.into(),
                seen: false,
                trash: false,
                deleted: false,
                spam: false,
                sent: false,
                missing_label: false,
                raw: Some(raw.clone()),
            },
        );
    }
    r.cycle(START + 1000).await.unwrap();
    assert_eq!(r.count("copies", "stage='in_flight'"), 1);
}

#[tokio::test]
async fn database_failure_after_remote_insert_is_recoverable() {
    let mut r = Rig::new().await;
    r.source.add("INBOX", mail(false, START + 1));
    r.gmail.fail_commit = Some(r.config.state_dir.join("postnaru.db"));
    assert_eq!(
        r.cycle(START + 2).await.err(),
        Some(Error("state-write-or-read-failed"))
    );
    assert_eq!(r.gmail.inserts, 1);
    r.state
        .db
        .execute_batch("DROP TRIGGER fail_copy_commit;")
        .unwrap();
    r.reopen();
    r.cycle(START + 100).await.unwrap();
    assert_eq!(r.gmail.inserts, 1);
    assert_eq!(r.count("copies", "stage='done'"), 1);
}

#[tokio::test]
async fn queue_and_cursor_commit_atomically() {
    let mut r = Rig::new().await;
    r.source.add("INBOX", mail(false, START + 1));
    let before = r.state.folder("INBOX").unwrap().unwrap().next_uid;
    r.state.db.execute_batch("CREATE TRIGGER fail_queue BEFORE INSERT ON copies BEGIN SELECT RAISE(ABORT,'injected'); END;").unwrap();
    assert!(r.cycle(START + 2).await.is_err());
    assert_eq!(r.state.folder("INBOX").unwrap().unwrap().next_uid, before);
    r.state
        .db
        .execute_batch("DROP TRIGGER fail_queue;")
        .unwrap();
    r.cycle(START + 3).await.unwrap();
    assert_eq!(r.gmail.inserts, 1);
}

#[tokio::test]
async fn read_retry_survives_restart_and_requires_a_fresh_gmail_read() {
    for next_state in [
        "still read",
        "unread",
        "trash",
        "deleted",
        "gone",
        "lookup unavailable",
    ] {
        let mut r = Rig::with_epoch(0).await;
        r.source.add("INBOX", mail(false, START + 1));
        r.cycle(START + 2).await.unwrap();
        r.gmail.mail.get_mut("new1").unwrap().seen = true;
        r.source.fail_before_write = Some(Error("network-timeout"));
        let report = r.cycle(START + 3).await.unwrap();
        assert_eq!((report.problems, report.read_events), (1, 0));
        assert_eq!(
            r.count(
                "events",
                "stage='pending' AND error='naver-before-write-timeout'"
            ),
            1
        );
        assert!(r.source.writes.is_empty());
        r.reopen();
        let counts = r.state.queue_progress(&r.config.folders).unwrap();
        assert_eq!(
            (
                counts.completed,
                counts.naver.read_pending,
                counts.naver.read_check
            ),
            (1, 1, 0)
        );
        assert_eq!(
            r.state
                .queue_progress(&["Other".into()])
                .unwrap()
                .naver
                .read_pending,
            0
        );
        assert_eq!(r.cycle(START + 5).await.unwrap().read_events, 0);
        let message = r.gmail.mail.get_mut("new1").unwrap();
        match next_state {
            "unread" => message.seen = false,
            "trash" => message.trash = true,
            "deleted" => message.deleted = true,
            "gone" => {
                r.gmail.mail.remove("new1");
            }
            "lookup unavailable" => r.gmail.error = Some(Error("network")),
            _ => (),
        }
        let result = r.cycle(START + 100).await.unwrap();
        let still_read = next_state == "still read";
        assert_eq!(result.read_events, usize::from(still_read));
        assert_eq!(r.source.mail[&("INBOX".into(), 2)].seen, still_read);
        if next_state == "lookup unavailable" {
            assert_eq!(r.count("events", "stage='pending'"), 1);
            r.gmail.error = None;
            assert_eq!(r.cycle(START + 200).await.unwrap().read_events, 1);
        } else if !still_read {
            assert_eq!(r.count("events", "stage='skipped'"), 1);
        }
        assert_eq!(r.cycle(START + 400).await.unwrap().read_events, 0);
        assert_eq!(
            r.source.writes.len(),
            usize::from(still_read || next_state == "lookup unavailable")
        );
        assert_eq!(
            r.state
                .queue_progress(&r.config.folders)
                .unwrap()
                .naver
                .read_pending,
            0
        );
        assert_eq!(r.gmail.inserts, 1);
    }
}

#[tokio::test]
async fn trash_move_retries_only_unsent_requests_with_the_same_policy_and_original() {
    for after_failure in ["retry", "restore", "keep", "source changed", "lost reply"] {
        let mut r = Rig::with_epoch(0).await;
        r.state.set("trash_policy", "trash-move").unwrap();
        r.source.add("INBOX", mail(false, START + 1));
        r.cycle(START + 2).await.unwrap();
        r.gmail.mail.get_mut("new1").unwrap().trash = true;
        let lost = after_failure == "lost reply";
        if lost {
            r.source.lost_store = true;
        } else {
            r.source.fail_before_write = Some(Error("network"));
        }
        let failed = r.cycle(START + 3).await.unwrap();
        assert_eq!((failed.moved_to_trash, failed.problems), (0, 1));
        r.reopen();
        let updates = r.state.queue_progress(&r.config.folders).unwrap().naver;
        assert_eq!(
            (updates.move_pending, updates.move_check),
            (usize::from(!lost), usize::from(lost))
        );
        let key = ("INBOX".into(), 2);
        match after_failure {
            "restore" => r.gmail.mail.get_mut("new1").unwrap().trash = false,
            "keep" => r.state.set("trash_policy", "keep").unwrap(),
            "source changed" => r.source.mail.get_mut(&key).unwrap().internal_date -= 1,
            // Simulate a manual undo after the server moved the message but its reply was lost.
            "lost reply" => {
                let original = r.source.mail.remove(&("Trash".into(), 1)).unwrap();
                r.source.mail.insert(key.clone(), original);
            }
            _ => (),
        }
        assert_eq!(
            r.cycle(START + 100).await.unwrap().moved_to_trash,
            usize::from(after_failure == "retry")
        );
        assert_eq!(r.source.mail.contains_key(&key), after_failure != "retry");
        assert_eq!(r.cycle(START + 200).await.unwrap().moved_to_trash, 0);
        assert_eq!(r.count("events", "stage='uncertain'"), i64::from(lost));
        assert_eq!(
            r.state
                .queue_progress(&r.config.folders)
                .unwrap()
                .naver
                .move_pending,
            0
        );
        assert_eq!(r.gmail.inserts, 1);
    }
}

#[tokio::test]
async fn failing_to_record_dispatch_leaves_the_read_pending_and_sends_nothing() {
    let mut r = Rig::new().await;
    r.source.add("INBOX", mail(false, START + 1));
    r.cycle(START + 2).await.unwrap();
    r.gmail.mail.get_mut("new1").unwrap().seen = true;
    r.state.db.execute_batch("CREATE TRIGGER fail_dispatch BEFORE UPDATE ON events WHEN NEW.stage='in_flight' BEGIN SELECT RAISE(ABORT,'injected'); END;").unwrap();
    assert_eq!(
        r.cycle(START + 3).await.err(),
        Some(Error("state-write-or-read-failed"))
    );
    assert_eq!(r.count("events", "stage='pending'"), 1);
    assert!(r.source.writes.is_empty());
    r.state
        .db
        .execute_batch("DROP TRIGGER fail_dispatch")
        .unwrap();
    r.reopen();
    assert_eq!(r.cycle(START + 4).await.unwrap().read_events, 1);
    assert_eq!(r.source.writes.len(), 1);
}

#[tokio::test]
async fn uncertain_read_store_is_never_replayed_even_after_manual_unread() {
    for db_failure in [false, true] {
        let mut r = Rig::new().await;
        r.source.add("INBOX", mail(false, START + 1));
        r.cycle(START + 2).await.unwrap();
        r.gmail.mail.get_mut("new1").unwrap().seen = true;
        if db_failure {
            r.source.fail_store_commit = Some(r.config.state_dir.join("postnaru.db"));
        } else {
            r.source.lost_store = true;
        }
        let result = r.cycle(START + 3).await;
        if db_failure {
            assert!(result.is_err());
            r.state
                .db
                .execute_batch("DROP TRIGGER fail_read_commit;")
                .unwrap();
        } else {
            result.unwrap();
        }
        r.source.mail.get_mut(&("INBOX".into(), 2)).unwrap().seen = false;
        r.reopen();
        r.cycle(START + 100).await.unwrap();
        assert_eq!(r.source.writes.len(), 1);
        assert!(!r.source.mail[&("INBOX".into(), 2)].seen);
        assert_eq!(r.count("events", "stage='uncertain'"), 1);
        let counts = r.state.queue_progress(&r.config.folders).unwrap();
        assert_eq!(
            (
                counts.completed,
                counts.naver.read_check,
                counts.naver.read_pending
            ),
            (1, 1, 0)
        );
    }
}

#[tokio::test]
async fn uidvalidity_loss_or_source_mutation_never_retargets_read() {
    for epoch in [0, 1] {
        for change in ["epoch", "missing", "bytes", "date"] {
            let mut r = Rig::with_epoch(epoch).await;
            r.source.add("INBOX", mail(false, START + 1));
            r.cycle(START + 2).await.unwrap();
            r.gmail.mail.get_mut("new1").unwrap().seen = true;
            match change {
                "epoch" => r.source.folders.get_mut("INBOX").unwrap().0 = 1 - epoch,
                "missing" => {
                    r.source.mail.remove(&("INBOX".into(), 2));
                }
                "date" => {
                    r.source
                        .mail
                        .get_mut(&("INBOX".into(), 2))
                        .unwrap()
                        .internal_date += 1
                }
                _ => r
                    .source
                    .mail
                    .get_mut(&("INBOX".into(), 2))
                    .unwrap()
                    .raw
                    .push(b'!'),
            }
            r.cycle(START + 3).await.unwrap();
            assert!(r.source.writes.is_empty());
            let stage = if change == "missing" {
                "skipped"
            } else {
                "held"
            };
            assert_eq!(r.count("events", &format!("stage='{stage}'")), 1);
        }
    }
}

#[tokio::test]
async fn zero_epoch_new_mail_and_one_way_read_survive_restart() {
    let mut r = Rig::with_epoch(0).await;
    let uid = r.source.add("INBOX", mail(false, START + 1));
    r.cycle(START + 2).await.unwrap();
    assert_eq!(r.gmail.inserts, 1);
    assert_eq!(r.state.folder("INBOX").unwrap().unwrap().epoch, 0);
    r.reopen();
    r.gmail.mail.get_mut("new1").unwrap().seen = true;
    assert_eq!(r.cycle(START + 3).await.unwrap().read_events, 1);
    assert_eq!(r.source.writes, vec![("INBOX".into(), uid)]);
    assert!(!r.source.mail[&("INBOX".into(), 1)].seen);
    r.source.mail.get_mut(&("INBOX".into(), uid)).unwrap().seen = false;
    r.reopen();
    r.cycle(START + 4).await.unwrap();
    assert_eq!(r.gmail.inserts, 1);
    assert_eq!(r.source.writes.len(), 1);
    assert!(!r.source.mail[&("INBOX".into(), uid)].seen);
}

#[tokio::test]
async fn sparse_uids_in_a_small_mailbox_are_discovered_in_one_cycle() {
    let mut r = Rig::with_epoch(0).await;
    r.source.folders.get_mut("INBOX").unwrap().1 = 80_000;
    r.source.add("INBOX", mail(false, START + 1));
    r.source.add("INBOX", mail(false, START + 2));
    r.source.after_snapshot = Some(mail(false, START + 3));
    assert_eq!(r.cycle(START + 4).await.unwrap().copied, 2);
    assert_eq!(r.state.folder("INBOX").unwrap().unwrap().next_uid, 80_002);
    assert_eq!(r.cycle(START + 5).await.unwrap().copied, 1);
}

#[tokio::test]
async fn uidnext_regression_above_discovery_cursor_blocks_writes_after_restart() {
    for epoch in [0, 1] {
        let mut r = Rig::with_epoch(epoch).await;
        r.source.add("INBOX", mail(false, START + 1));
        r.source.folders.get_mut("INBOX").unwrap().1 = 502;
        for _ in 0..499 {
            r.source.add("INBOX", mail(false, START + 1));
        }
        r.cycle(START + 2).await.unwrap();
        assert_eq!(r.state.folder("INBOX").unwrap().unwrap().next_uid, 502);
        r.reopen();
        r.source.mail.retain(|(_, uid), _| *uid < 900);
        r.source.folders.get_mut("INBOX").unwrap().1 = 900;
        r.source.add("INBOX", mail(false, START + 3));
        r.gmail.mail.get_mut("new1").unwrap().seen = true;
        r.cycle(START + 4).await.unwrap();
        assert!(r.state.folder("INBOX").unwrap().unwrap().blocked);
        assert_eq!(r.gmail.inserts, 1);
        assert_eq!(r.gmail.labels, 1);
        assert!(r.source.writes.is_empty());
        assert_eq!(r.count("events", "stage='held'"), 1);
        r.reopen();
        r.source.folders.get_mut("INBOX").unwrap().1 = 1001;
        r.cycle(START + 100).await.unwrap();
        assert_eq!(r.gmail.inserts, 1);
        assert!(r.source.writes.is_empty());
    }
}

#[tokio::test]
async fn prepared_copy_rejects_reused_uid_with_same_bytes_and_changed_receive_time() {
    let mut r = Rig::with_epoch(0).await;
    let uid = r.source.add("INBOX", mail(false, START + 1));
    r.gmail.label_error = Some(Error("network"));
    r.cycle(START + 2).await.unwrap();
    assert_eq!(r.count("copies", "stage='prepared'"), 1);
    r.reopen();
    r.gmail.label_error = None;
    r.source
        .mail
        .get_mut(&("INBOX".into(), uid))
        .unwrap()
        .internal_date += 1;
    r.cycle(START + 100).await.unwrap();
    assert_eq!(
        r.count("copies", "stage='held' AND error='source-content-changed'"),
        1
    );
    assert_eq!(r.gmail.inserts, 0);
    assert_eq!(r.gmail.labels, 1);
    assert!(r.source.writes.is_empty());
}

#[tokio::test]
async fn failed_snapshot_defers_zero_epoch_writes_until_uidnext_can_be_checked() {
    let mut r = Rig::with_epoch(0).await;
    r.source.add("INBOX", mail(false, START + 1));
    r.cycle(START + 2).await.unwrap();
    r.gmail.mail.get_mut("new1").unwrap().seen = true;
    r.source.error = Some(Error("network"));
    r.cycle(START + 3).await.unwrap();
    assert!(r.source.writes.is_empty());
    assert_eq!(r.count("events", "stage='pending'"), 1);
    r.source.error = None;
    r.reopen();
    r.cycle(START + 100).await.unwrap();
    assert_eq!(r.source.writes.len(), 1);
    assert_eq!(r.count("events", "stage='done'"), 1);
}

#[tokio::test]
async fn a_broken_folder_does_not_stop_an_independent_folder() {
    let mut r = Rig::new().await;
    r.config.folders.push("Second".into());
    engine::add_folder(&r.state, &mut r.source, "Second", START)
        .await
        .unwrap();
    r.source.folders.get_mut("INBOX").unwrap().0 = 2;
    r.source.add("Second", mail(false, START + 1));
    r.cycle(START + 2).await.unwrap();
    assert_eq!(r.gmail.inserts, 1);
    assert!(r.state.folder("INBOX").unwrap().unwrap().blocked);
}

#[tokio::test]
async fn state_loss_corruption_and_account_change_fail_closed() {
    let r = Rig::new().await;
    let mut other = r.config.clone();
    other.gmail_account = "other@gmail.com".into();
    assert!(State::open(&r.config.state_dir, &other, false).is_err());
    assert!(State::already_active(&r.config.state_dir, &other).is_err());
    assert!(State::open(&r.dir.path().join("absent"), &r.config, false).is_err());
    assert!(!State::already_active(&r.dir.path().join("absent"), &r.config).unwrap());
    assert!(!r.dir.path().join("absent").exists());
    let corrupt = r.dir.path().join("corrupt");
    state::prepare_dir(&corrupt).unwrap();
    std::fs::write(corrupt.join("identity"), "synthetic").unwrap();
    assert_eq!(
        State::already_active(&corrupt, &r.config),
        Err(Error("state-missing-restore-required"))
    );
    std::fs::write(corrupt.join("postnaru.db"), "not sqlite").unwrap();
    assert!(State::open(&corrupt, &r.config, false).is_err());
    assert!(State::already_active(&corrupt, &r.config).is_err());
    assert!(State::create(&r.config.state_dir, &r.config).is_err());
}

#[tokio::test]
async fn process_lock_config_check_and_backup_restore() {
    let r = Rig::new().await;
    let guard = state::lock(&r.config.state_dir).unwrap();
    assert!(state::is_running(&r.config.state_dir).unwrap());
    assert!(state::lock(&r.config.state_dir).is_err());
    drop(guard);
    assert!(!state::is_running(&r.config.state_dir).unwrap());
    let config_path = r.dir.path().join("config.toml");
    std::fs::write(&config_path, toml::to_string(&r.config).unwrap()).unwrap();
    let run = |args: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_postnaru"))
            .arg("--config")
            .arg(&config_path)
            .args(args)
            .output()
            .unwrap()
    };
    assert!(run(&["check-config"]).status.success());
    let guard = state::lock(&r.config.state_dir).unwrap();
    let resume = run(&["activate", "--if-needed"]);
    assert!(resume.status.success());
    assert_eq!(
        resume.stdout,
        b"{\"activation\":\"already-active\",\"remote_writes\":0}\n"
    );
    drop(guard);
    assert!(!r.config.naver_password_file.as_ref().unwrap().exists());
    let backup = r.dir.path().join("backup");
    assert!(
        run(&["backup", "--output", backup.to_str().unwrap()])
            .status
            .success()
    );
    let restored = State::open(&backup, &r.config, false).unwrap();
    assert_eq!(restored.folder("INBOX").unwrap().unwrap().next_uid, 2);
    let mut config = r.config.clone();
    config.state_dir = backup.clone();
    std::fs::write(&config_path, toml::to_string(&config).unwrap()).unwrap();
    for legacy in [false, true] {
        if legacy {
            std::fs::remove_file(backup.join("instance.lock")).unwrap();
        }
        let result = run(&["status"]);
        assert!(result.status.success());
        let status: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
        assert_eq!(status["running"], false);
        let human = run(&["status", "--human"]);
        assert!(human.status.success());
        assert!(String::from_utf8(human.stdout).unwrap().contains("중지됨"));
        assert_eq!(backup.join("instance.lock").exists(), !legacy);
        assert!(!run(&["health", "--liveness"]).status.success());
    }
    std::fs::write(&config_path, toml::to_string(&r.config).unwrap()).unwrap();
    assert!(
        !run(&["backup", "--output", backup.to_str().unwrap()])
            .status
            .success()
    );
}

#[tokio::test]
async fn large_nested_mime_is_byte_preserved_and_oversize_is_visible() {
    let mut r = Rig::new().await;
    let mut raw = MIME.to_vec();
    raw.extend(vec![b'x'; 10 * 1024 * 1024]);
    r.source.add(
        "INBOX",
        Mail {
            raw: raw.clone(),
            seen: false,
            internal_date: START + 1,
        },
    );
    r.cycle(START + 2).await.unwrap();
    let stored = r.gmail.mail["new1"].raw.as_ref().unwrap();
    assert!(stored.ends_with(&raw));
    assert_eq!(r.source.mail[&("INBOX".into(), 2)].raw, raw);
    r.config.max_message_bytes = 1024;
    r.source.add(
        "INBOX",
        Mail {
            raw,
            seen: false,
            internal_date: START + 3,
        },
    );
    r.cycle(START + 4).await.unwrap();
    assert_eq!(r.count("copies", "error='message-too-large'"), 1);
}

#[tokio::test]
async fn authentication_rate_limit_and_network_retry_are_persistent() {
    for code in ["authentication", "rate-limit", "network", "capacity"] {
        let mut r = Rig::new().await;
        r.source.add("INBOX", mail(false, START + 1));
        r.cycle(START + 2).await.unwrap();
        r.gmail.error = Some(Error(code));
        let report = r.cycle(START + 3).await.unwrap();
        assert_eq!(report.account_error, (code != "network").then_some(code));
        assert_eq!(
            r.count(
                "copies",
                &format!("error='{code}' AND attempts=1 AND retry_at>{}", START + 3)
            ),
            1
        );
        r.reopen();
        r.gmail.error = None;
        r.cycle(START + 4).await.unwrap();
        assert_eq!(r.count("copies", "attempts=1"), 1);
        r.cycle(START + 4000).await.unwrap();
        assert_eq!(r.count("copies", "error IS NULL"), 1);
    }
}

#[tokio::test]
async fn wrong_gmail_account_prevents_all_remote_writes() {
    let mut r = Rig::new().await;
    r.source.add("INBOX", mail(false, START + 1));
    r.gmail.identity = "wrong@gmail.com".into();
    assert_eq!(
        r.cycle(START + 2).await.err(),
        Some(Error("gmail-account-mismatch"))
    );
    assert_eq!(r.gmail.inserts, 0);
    assert_eq!(r.gmail.labels, 0);
    assert!(r.source.writes.is_empty());
}

#[tokio::test]
async fn failed_item_stays_queued_while_a_later_item_completes() {
    let mut r = Rig::new().await;
    r.source.add("INBOX", mail(false, START + 1));
    r.source.add("INBOX", mail(false, START + 2));
    r.source.fail_fetch_uid = Some(2);
    r.cycle(START + 3).await.unwrap();
    assert_eq!(r.gmail.inserts, 1);
    assert_eq!(r.count("copies", "stage='pending' AND uid=2"), 1);
    assert_eq!(r.state.folder("INBOX").unwrap().unwrap().next_uid, 4);
    r.reopen();
    r.source.fail_fetch_uid = None;
    r.cycle(START + 100).await.unwrap();
    assert_eq!(r.gmail.inserts, 2);
}

#[tokio::test]
async fn sqlite_capacity_failure_stops_before_remote_writes() {
    let mut r = Rig::new().await;
    r.state.db.pragma_update(None, "max_page_count", 1).unwrap();
    for n in 1..=500 {
        r.source.add("INBOX", mail(false, START + n));
    }
    assert_eq!(
        r.cycle(START + 1000).await.err(),
        Some(Error("storage-full"))
    );
    assert_eq!(r.gmail.inserts, 0);
    assert_eq!(r.count("copies", "1"), 0);
    assert_eq!(r.state.folder("INBOX").unwrap().unwrap().next_uid, 2);
}

#[tokio::test]
async fn cancellation_after_durable_intent_never_blindly_resends() {
    let mut r = Rig::new().await;
    r.source.add("INBOX", mail(false, START + 1));
    r.gmail.hang_insert = true;
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(30), r.cycle(START + 2))
            .await
            .is_err()
    );
    assert_eq!(r.count("copies", "stage='in_flight'"), 1);
    assert_eq!(r.gmail.inserts, 0);
    r.reopen();
    r.gmail.hang_insert = false;
    r.cycle(START + 100).await.unwrap();
    assert_eq!(r.gmail.inserts, 0);
    assert_eq!(r.count("copies", "stage='in_flight'"), 1);
}

#[tokio::test]
async fn sent_merge_keeps_one_stable_id_and_retries_only_its_label() {
    for lose_label_reply in [false, true] {
        let mut r = Rig::inactive_with_transport(GmailTransport::Imap);
        r.activate(START).await.unwrap();
        let sent = b"From: synthetic@gmail.com\r\nTo: synthetic@naver.com\r\nMessage-ID: <loop@example.invalid>\r\nDate: Mon, 1 Jun 2026 00:00:00 +0000\r\nContent-Type: text/plain\r\n\r\ntext";
        let delivered = [b"Received: trace\r\n".as_slice(), sent, b"\r\n"].concat();
        r.source.add(
            "INBOX",
            Mail {
                raw: delivered.clone(),
                seen: false,
                internal_date: START + 1,
            },
        );
        r.gmail.existing("stable", &delivered, false);
        let existing = r.gmail.mail.get_mut("stable").unwrap();
        existing.raw = Some(sent.to_vec());
        existing.sent = true;
        r.gmail.merge_sent = true;
        r.gmail.link_label_error = lose_label_reply.then_some(Error("network"));
        r.cycle(START + 2).await.unwrap();
        if lose_label_reply {
            assert_eq!(
                r.count("copies", "stage='linking' AND gmail_id='stable'"),
                1
            );
            r.gmail.link_label_error = None;
            r.reopen();
            r.cycle(START + 3600).await.unwrap();
        }
        assert_eq!(
            r.count(
                "copies",
                "stage='done' AND gmail_id='stable' AND error IS NULL"
            ),
            1
        );
        assert_eq!(r.gmail.linked_labels["stable"], "PostNaru");
        assert_eq!((r.gmail.inserts, r.gmail.mail.len()), (1, 1));
    }
}

#[tokio::test]
async fn unresolved_sent_delivery_requires_a_matching_receipt_in_both_trash_folders() {
    let mut r = Rig::inactive_with_transport(GmailTransport::Imap);
    r.activate(START).await.unwrap();
    let raw=b"From: synthetic@gmail.com\r\nTo: synthetic@naver.com\r\nMessage-ID: <manual@example.invalid>\r\nDate: Mon, 1 Jun 2026 00:00:00 +0000\r\n\r\ntext";
    let item = Mail {
        raw: raw.to_vec(),
        seen: false,
        internal_date: START + 1,
    };
    let uid = r.source.add("INBOX", item.clone());
    r.gmail.merge_sent = true;
    r.cycle(START + 2).await.unwrap();
    r.source.mail.remove(&("INBOX".into(), uid));
    r.gmail.existing("manually-trashed", raw, true);
    let gmail = r.gmail.mail.get_mut("manually-trashed").unwrap();
    gmail.sent = true;
    gmail.trash = true;
    r.cycle(START + 3600).await.unwrap();
    assert_eq!(r.count("copies", "stage='in_flight'"), 1);
    r.source.mail.insert(("Trash".into(), uid), item);
    r.cycle(START + 7200).await.unwrap();
    assert_eq!(
        r.count(
            "copies",
            "stage='held' AND error='existing-mail-in-spam-or-trash'"
        ),
        1
    );
    assert_eq!(r.gmail.inserts, 1);
    assert!(r.gmail.linked_labels.is_empty() && r.source.writes.is_empty());
}

#[tokio::test]
async fn zero_epoch_tail_needs_both_receipts_and_catches_a_reused_uid_after_restart() {
    for reused in [false, true] {
        let mut r = Rig::with_epoch(0).await;
        r.state.set("trash_policy", "trash-move").unwrap();
        r.source.add("INBOX", mail(false, START + 1));
        let uid = r.source.add("INBOX", mail(false, START + 2));
        r.cycle(START + 3).await.unwrap();
        r.gmail.mail.get_mut("new2").unwrap().trash = true;
        r.cycle(START + 4).await.unwrap();
        assert_eq!(r.count("copies", "stage='trash_done'"), 1);
        // This server retains the source UID in Trash and lowers INBOX UIDNEXT to the remaining tail.
        let receipt = r.source.mail.remove(&("Trash".into(), 1)).unwrap();
        r.source.folders.get_mut("INBOX").unwrap().1 = uid;
        r.cycle(START + 5).await.unwrap();
        assert!(r.state.folder("INBOX").unwrap().unwrap().blocked);
        r.source.mail.insert(("Trash".into(), uid), receipt);
        r.reopen();
        r.cycle(START + 6).await.unwrap();
        assert!(!r.state.folder("INBOX").unwrap().unwrap().blocked);
        r.reopen();
        if !reused {
            r.source.folders.get_mut("INBOX").unwrap().1 += 4;
        }
        r.source.add("INBOX", mail(false, START + 7));
        r.cycle(START + 8).await.unwrap();
        assert_eq!(r.state.folder("INBOX").unwrap().unwrap().blocked, reused);
        assert_eq!(r.gmail.inserts, if reused { 2 } else { 3 });
    }
}

#[tokio::test]
async fn future_only_trash_remembers_unbound_mail_across_restart() {
    for (trashed_at_setup, legacy) in [(true, false), (false, false), (true, true)] {
        let t = postnaru::now();
        let mut r = Rig::inactive_with_transport(GmailTransport::Imap);
        r.activate(t - 120).await.unwrap();
        let uid = r.source.add("INBOX", mail(false, t - 90));
        r.gmail.lose_response = true;
        r.cycle(t - 60).await.unwrap();
        assert_eq!(
            r.count("copies", "stage='in_flight' AND gmail_id IS NULL"),
            1
        );

        r.gmail.mail.get_mut("new1").unwrap().trash = trashed_at_setup;
        r.wizard("\n1\nt4\n\n→\n", true).await.0.unwrap();
        assert_eq!(r.count("events", "action='trash-move'"), 0);
        if legacy {
            r.state
                .db
                .execute("DELETE FROM meta WHERE key='trash_baseline'", [])
                .unwrap();
        }
        r.reopen();
        r.gmail.mail.get_mut("new1").unwrap().trash = true;
        let cycle = r.cycle(t + 4000).await.unwrap();
        assert_eq!(cycle.recovered, 1);
        assert_eq!(cycle.moved_to_trash, usize::from(!trashed_at_setup));
        if trashed_at_setup {
            assert!(r.source.mail.contains_key(&("INBOX".into(), uid)));
            assert_eq!(r.cycle(t + 4001).await.unwrap().moved_to_trash, 0);
            r.gmail.mail.get_mut("new1").unwrap().trash = false;
            r.cycle(t + 4002).await.unwrap();
            r.gmail.mail.get_mut("new1").unwrap().trash = true;
            assert_eq!(r.cycle(t + 4003).await.unwrap().moved_to_trash, 1);
        }
        assert_eq!(
            r.source
                .mail
                .keys()
                .filter(|(folder, _)| folder == "Trash")
                .count(),
            1
        );
    }
}

#[tokio::test]
async fn pre_append_failures_retry_after_restart_and_post_dispatch_never_resends() {
    for error in [
        "network",
        "tls",
        "authentication",
        "imap-rejected",
        "imap-missing-uid-metadata",
    ] {
        let mut r = Rig::inactive_with_transport(GmailTransport::Imap);
        r.activate(START).await.unwrap();
        r.source.add("INBOX", mail(false, START + 1));
        r.gmail.reject_before_insert = Some(Error(error));
        r.cycle(START + 2).await.unwrap();
        assert_eq!(r.gmail.inserts, 0);
        assert_eq!(
            r.count("copies", "stage='prepared' AND gmail_id IS NULL"),
            1
        );
        r.reopen();
        r.gmail.reject_before_insert = None;
        r.gmail.lose_response = true;
        r.cycle(START + 4000).await.unwrap();
        assert_eq!(r.count("copies", "stage='in_flight'"), 1);
        r.reopen();
        assert_eq!(r.cycle(START + 8000).await.unwrap().recovered, 1);
        assert_eq!(r.gmail.inserts, 1);
    }
}

#[tokio::test]
async fn rejected_uid_search_preserves_the_next_mail_until_a_complete_reply() {
    let mut r = Rig::new().await;
    let uid = r.source.add("INBOX", mail(false, START + 1));
    for error in ["imap-rejected", "reconciliation-incomplete", "network"] {
        r.source.search_error = Some(Error(error));
        assert!(r.cycle(START + 2).await.unwrap().problems > 0);
        assert_eq!(r.state.folder("INBOX").unwrap().unwrap().next_uid, uid);
        assert_eq!(r.count("copies", "1=1"), 0);
    }
    r.source.search_error = None;
    r.reopen();
    assert_eq!(r.cycle(START + 60).await.unwrap().copied, 1);
    assert_eq!(r.gmail.inserts, 1);
}

#[tokio::test]
async fn label_edit_keeps_new_only_queue_and_discovery_cursor() {
    let t = postnaru::now();
    let mut r = Rig::inactive_with_transport(GmailTransport::Imap);
    r.config.max_copies_per_cycle = 1;
    r.activate(t - 120).await.unwrap();
    for seconds in [100, 90, 80] {
        r.source.add("INBOX", mail(false, t - seconds));
    }
    assert_eq!(r.cycle(t - 70).await.unwrap().copied, 1);
    r.gmail.reject_before_insert = Some(Error("network"));
    r.cycle(t - 60).await.unwrap();
    r.gmail.reject_before_insert = None;
    assert_eq!(r.count("copies", "stage='pending'"), 1);
    assert_eq!(r.count("copies", "stage='prepared'"), 1);
    let cursor = r.state.folder("INBOX").unwrap().unwrap();
    r.source.add("INBOX", mail(false, t - 20));
    let (cancel, warning) = r.wizard("\n3\n1\nq", true).await;
    assert_eq!(cancel.unwrap_err().0, "onboarding-cancelled");
    assert!(warning.contains("기존 대기 메일 2통"));
    let (start, screen) = r.wizard("\n1\nL↓\nReviewLabel\n→\n", true).await;
    start.unwrap();
    assert!(screen.contains("이번에 처리할 메일 합계 2통"));
    r.reopen();
    let saved = r.state.folder("INBOX").unwrap().unwrap();
    assert_eq!(
        (saved.next_uid, saved.activated),
        (cursor.next_uid, cursor.activated)
    );
    for i in 0..4 {
        r.cycle(t + 4000 + i).await.unwrap();
    }
    assert_eq!(r.gmail.inserts, 4);
    assert_eq!(
        r.gmail
            .insert_labels
            .iter()
            .filter(|l| l.as_deref() == Some("ReviewLabel"))
            .count(),
        3
    );
}

#[tokio::test]
async fn missing_naver_original_finishes_its_read_request_and_keeps_health_current() {
    let mut r = Rig::new().await;
    let uid = r.source.add("INBOX", mail(false, START + 1));
    assert_eq!(r.cycle(START + 2).await.unwrap().copied, 1);
    r.gmail.mail.get_mut("new1").unwrap().seen = true;
    r.source.mail.remove(&("INBOX".into(), uid));
    assert_eq!(r.cycle(START + 3).await.unwrap().problems, 0);
    assert_eq!(
        r.count(
            "events",
            "action='read' AND stage='skipped' AND error='source-missing'"
        ),
        1
    );
    // An old, definitively missing read receipt is retired; dispatch uncertainty stays actionable.
    r.state
        .db
        .execute("UPDATE events SET stage='held'", [])
        .unwrap();
    r.source.add("INBOX", mail(false, START + 4));
    r.reopen();
    let next = r.cycle(START + 5).await.unwrap();
    assert_eq!((next.copied, next.problems), (1, 0));
    assert_eq!(r.state.get("last_error").unwrap().as_deref(), Some(""));
    assert_eq!(r.count("events", "stage='held'"), 0);
    assert!(r.source.writes.is_empty());
}

#[tokio::test]
async fn new_only_preview_counts_unread_without_fetching_ten_thousand_timestamps() {
    let mut r = Rig::inactive_with_transport(GmailTransport::Imap);
    for i in 0..10_000 {
        r.source.add("INBOX", mail(i % 4 == 0, START - i));
    }
    let rows = engine::preview(&mut r.source, &r.config, START)
        .await
        .unwrap();
    assert_eq!((rows[0].unread, rows[0].selected), (7500, 0));
    assert_eq!((r.source.unread_calls, r.source.history_calls), (1, 0));
    r.config.initial_import = InitialImport::Count(5);
    let rows = engine::preview(&mut r.source, &r.config, START)
        .await
        .unwrap();
    assert_eq!((rows[0].unread, rows[0].selected), (7500, 5));
    assert_eq!(r.source.history_calls, 1);
    assert!(r.source.writes.is_empty());
    assert_eq!(r.count("copies", "1"), 0);
}

#[tokio::test]
async fn isolated_hold_keeps_poll_healthy_but_does_not_hide_folder_or_write_failures() {
    let mut r = Rig::new().await;
    let mut oversized = mail(false, START + 1);
    r.config.max_message_bytes = 1024;
    oversized.raw.resize(1025, 0);
    r.source.add("INBOX", oversized);
    r.source.add("INBOX", mail(false, START + 2));
    let path = r.dir.path().join("config.toml");
    std::fs::write(&path, toml::to_string(&r.config).unwrap()).unwrap();
    let _lock = state::lock(&r.config.state_dir).unwrap();
    let healthy = || {
        std::process::Command::new(env!("CARGO_BIN_EXE_postnaru"))
            .env_clear()
            .arg("--config")
            .arg(&path)
            .arg("health")
            .output()
            .unwrap()
            .status
            .success()
    };
    let now = postnaru::now();
    let report = r.cycle(now).await.unwrap();
    assert_eq!((report.held, report.copied, report.problems), (1, 1, 1));
    assert_eq!(
        r.count("copies", "stage='held' AND error='message-too-large'"),
        1
    );
    assert_eq!(r.state.get("last_error").unwrap().as_deref(), Some(""));
    assert!(r.state.get("last_success").unwrap().is_some());
    assert!(healthy());
    r.reopen();
    assert_eq!(r.cycle(now).await.unwrap().problems, 1);
    assert_eq!(r.state.get("last_error").unwrap().as_deref(), Some(""));
    r.source.error = Some(Error("network"));
    r.cycle(now).await.unwrap();
    assert_eq!(
        r.state.get("last_error").unwrap().as_deref(),
        Some("cycle-has-pending-problems")
    );
    assert!(!healthy());
    r.source.error = None;
    r.gmail.mail.get_mut("new1").unwrap().seen = true;
    r.source.lost_store = true;
    r.cycle(now).await.unwrap();
    assert_eq!(r.count("events", "stage='uncertain'"), 1);
    assert_eq!(
        r.state.get("last_error").unwrap().as_deref(),
        Some("cycle-has-pending-problems")
    );
    assert!(!healthy());
    assert_eq!(r.source.writes.len(), 1);
}

#[tokio::test]
async fn conversation_changes_propagate_only_the_individual_messages_gmail_marked_read() {
    for both in [false, true] {
        let mut r = Rig::new().await;
        r.source.add("INBOX", mail(false, START + 1));
        r.source.add("INBOX", mail(false, START + 2));
        assert_eq!(r.cycle(START + 3).await.unwrap().copied, 2);
        r.gmail.mail.get_mut("new1").unwrap().seen = true;
        r.gmail.mail.get_mut("new2").unwrap().seen = both;
        assert_eq!(
            r.cycle(START + 4).await.unwrap().read_events,
            1 + usize::from(both)
        );
        assert!(r.source.mail[&("INBOX".into(), 2)].seen);
        assert_eq!(r.source.mail[&("INBOX".into(), 3)].seen, both);
        assert_eq!(r.cycle(START + 5).await.unwrap().read_events, 0);
    }
}

#[tokio::test]
async fn compound_search_misses_and_rejections_are_checked_individually_without_resending() {
    for reply in [Ok(None), Err(Error("imap-rejected"))] {
        let mut r = Rig::new().await;
        r.source.add("INBOX", mail(false, START + 1));
        r.source.add("INBOX", mail(false, START + 2));
        assert_eq!(r.cycle(START + 3).await.unwrap().copied, 2);
        r.gmail.flag_batch = 64;
        r.gmail.mail.get_mut("new1").unwrap().seen = true;
        r.gmail.first_flag_reply = Some(reply);
        let report = r.cycle(START + 90).await.unwrap();
        assert_eq!(
            (report.read_events, report.problems, r.gmail.inserts),
            (1, 0, 2)
        );
        assert_eq!(r.source.writes, vec![("INBOX".into(), 2)]);
        assert_eq!(r.count("copies", "stage='gone'"), 0);
        r.gmail.mail.remove("new2");
        r.cycle(START + 151).await.unwrap();
        assert_eq!(r.count("copies", "stage='gone' AND gmail_id='new2'"), 1);
        assert_eq!(r.source.writes.len(), 1);
        assert_eq!(r.gmail.inserts, 2);
    }
}

#[tokio::test]
async fn zero_epoch_tail_recovers_after_first_move_or_manual_trash_without_a_linked_predecessor() {
    for (empty, automatic) in [(false, true), (false, false), (true, true), (true, false)] {
        let mut r = Rig::inactive_with_transport(GmailTransport::Imap);
        r.source.folders.insert("INBOX".into(), (0, 1));
        if !empty {
            r.source.add("INBOX", mail(false, START - 50));
        }
        r.activate(START).await.unwrap();
        let uid = r.source.add("INBOX", mail(false, START + 1));
        assert_eq!(r.cycle(START + 2).await.unwrap().copied, 1);
        if automatic {
            r.state.set("trash_policy", "trash-move").unwrap();
            r.gmail.mail.get_mut("new1").unwrap().trash = true;
            r.cycle(START + 3).await.unwrap();
            assert_eq!(r.count("copies", "stage='trash_done'"), 1);
        } else {
            let removed = r.source.mail.remove(&("INBOX".into(), uid)).unwrap();
            r.source.mail.insert(("Trash".into(), uid), removed);
        }
        r.source.folders.get_mut("INBOX").unwrap().1 = uid;
        r.reopen();
        assert_eq!(
            r.cycle(START + 4).await.unwrap().problems,
            0,
            "{empty} {automatic}"
        );
        assert!(!r.state.folder("INBOX").unwrap().unwrap().blocked);
        r.reopen();
        r.source.folders.get_mut("INBOX").unwrap().1 = uid + 4;
        r.source.add("INBOX", mail(false, START + 5));
        assert_eq!(r.cycle(START + 6).await.unwrap().copied, 1);
        assert_eq!(r.gmail.inserts, 2);
        assert!(r.source.writes.is_empty());
        assert_eq!(
            r.count("events", "action='trash-move' AND stage='done'"),
            i64::from(automatic)
        );
    }
}

#[tokio::test]
async fn zero_epoch_tail_retries_a_blocked_manual_move_even_after_a_new_arrival() {
    let mut r = Rig::with_epoch(0).await;
    r.source.add("INBOX", mail(false, START + 1));
    let uid = r.source.add("INBOX", mail(false, START + 2));
    r.cycle(START + 3).await.unwrap();
    let removed = r.source.mail.remove(&("INBOX".into(), uid)).unwrap();
    r.source.folders.get_mut("INBOX").unwrap().1 = uid;
    let mut wrong = removed.clone();
    wrong.internal_date += 1;
    r.source.mail.insert(("Trash".into(), uid), wrong);
    assert_eq!(r.cycle(START + 4).await.unwrap().problems, 1);
    assert!(r.state.folder("INBOX").unwrap().unwrap().blocked);
    r.source.mail.insert(("Trash".into(), uid), removed);
    r.source.folders.get_mut("INBOX").unwrap().1 = uid + 4;
    r.source.add("INBOX", mail(false, START + 5));
    r.reopen();
    r.cycle(START + 6).await.unwrap();
    assert!(!r.state.folder("INBOX").unwrap().unwrap().blocked);
    r.cycle(START + 7).await.unwrap();
    assert_eq!(r.gmail.inserts, 3);
    assert!(r.source.writes.is_empty());
}

#[tokio::test]
async fn zero_epoch_tail_rechecks_before_confirmed_setup_and_never_resets_history_on_cancel() {
    let mut r = Rig::with_epoch(0).await;
    let uid = r.source.add("INBOX", mail(false, START + 1));
    r.cycle(START + 2).await.unwrap();
    let removed = r.source.mail.remove(&("INBOX".into(), uid)).unwrap();
    r.source.folders.get_mut("INBOX").unwrap().1 = uid;
    r.cycle(START + 3).await.unwrap();
    assert!(r.state.folder("INBOX").unwrap().unwrap().blocked);
    State::reset_onboarding(&r.config.state_dir, &r.config).unwrap();
    r.source.mail.insert(("Trash".into(), uid), removed);
    assert_eq!(
        r.first_start("\n\nq").await.0,
        Err(Error("onboarding-cancelled"))
    );
    assert!(r.state.folder("INBOX").unwrap().unwrap().blocked);
    r.first_start("\n\n→\n").await.0.unwrap();
    assert!(!r.state.folder("INBOX").unwrap().unwrap().blocked);
    assert_eq!(r.count("copies", "stage='done'"), 1);
    assert!(r.source.writes.is_empty());
    assert_eq!(r.gmail.inserts, 1);
}

#[tokio::test]
async fn zero_epoch_tail_rejects_uid_reuse_even_when_reset_skips_the_normal_poll() {
    let mut r = Rig::with_epoch(0).await;
    let uid = r.source.add("INBOX", mail(false, START + 1));
    r.cycle(START + 2).await.unwrap();
    let removed = r.source.mail.remove(&("INBOX".into(), uid)).unwrap();
    r.source.mail.insert(("Trash".into(), uid), removed);
    r.source.folders.get_mut("INBOX").unwrap().1 = uid;
    assert_eq!(r.cycle(START + 3).await.unwrap().problems, 0);

    State::reset_onboarding(&r.config.state_dir, &r.config).unwrap();
    assert_eq!(r.source.add("INBOX", mail(false, START + 4)), uid);
    assert_eq!(
        r.first_start("\n\n→\n").await.0,
        Err(Error("source-uid-reused"))
    );
    assert_eq!(r.state.folder("INBOX").unwrap().unwrap().next_uid, uid);
    assert_eq!(r.count("copies", "stage='done'"), 1);
    assert!(r.source.writes.is_empty());
    assert_eq!(r.gmail.inserts, 1);
}

#[tokio::test]
async fn zero_epoch_tail_rejects_an_ambiguous_or_changed_trash_receipt_and_changed_anchor() {
    for scenario in [
        "two-in-trash",
        "changed-anchor",
        "changed-body",
        "still-present",
        "reused",
    ] {
        let mut r = Rig::with_epoch(0).await;
        r.state.set("trash_policy", "trash-move").unwrap();
        let anchor = r.source.add("INBOX", mail(false, START + 1));
        let uid = r.source.add("INBOX", mail(false, START + 2));
        r.cycle(START + 3).await.unwrap();
        r.gmail.mail.get_mut("new2").unwrap().trash = true;
        assert_eq!(r.cycle(START + 4).await.unwrap().moved_to_trash, 1);
        r.source.folders.get_mut("INBOX").unwrap().1 = uid;
        let old = r.source.mail[&("Trash".into(), 1)].clone();
        match scenario {
            "two-in-trash" => {
                r.source.folders.get_mut("Trash").unwrap().1 = 10;
                r.source.add("Trash", old);
            }
            "changed-anchor" => {
                r.source
                    .mail
                    .get_mut(&("INBOX".into(), anchor))
                    .unwrap()
                    .internal_date += 1
            }
            "changed-body" => r
                .source
                .mail
                .get_mut(&("Trash".into(), 1))
                .unwrap()
                .raw
                .push(b'!'),
            "still-present" => {
                r.source.mail.insert(("INBOX".into(), uid), old);
            }
            "reused" => {
                r.source.mail.remove(&("Trash".into(), 1));
                r.cycle(START + 5).await.unwrap();
                r.source.mail.insert(("Trash".into(), uid), old);
                r.source.add("INBOX", mail(false, START + 6));
            }
            _ => unreachable!(),
        }
        r.reopen();
        assert!(r.cycle(START + 7).await.unwrap().problems > 0, "{scenario}");
        assert!(r.state.folder("INBOX").unwrap().unwrap().blocked);
        assert_eq!(r.gmail.inserts, 2);
        assert!(r.source.writes.is_empty());
        assert_eq!(r.count("events", "action='trash-move' AND stage='done'"), 1);
    }
}

#[test]
fn imap_login_errors_identify_the_right_account_and_stop_repeated_attempts() {
    for (code, setting, other) in [
        (
            "naver-authentication",
            "NAVER_APP_PASSWORD",
            "GMAIL_APP_PASSWORD",
        ),
        (
            "gmail-authentication",
            "GMAIL_APP_PASSWORD",
            "NAVER_APP_PASSWORD",
        ),
    ] {
        let e = Error(code);
        let message = e.progress_message();
        assert!(message.contains(setting) && !message.contains(other));
        assert!(e.blocks_account());
        assert_eq!(e.delay(1), 3600);
    }
}

#[tokio::test]
async fn ahead_of_clock_history_keeps_its_identity_through_restart_and_retry() {
    for option in [
        InitialImport::Unread,
        InitialImport::Count(1),
        InitialImport::Days(2),
        InitialImport::Since(START - 86400),
    ] {
        for exists in [false, true] {
            let mut r = Rig::inactive_with_transport(GmailTransport::Imap);
            r.config.initial_import = option;
            r.source.folders.insert("INBOX".into(), (0, 1));
            r.source.add("INBOX", mail(false, START + 5));
            let p = engine::preview(&mut r.source, &r.config, START)
                .await
                .unwrap();
            assert_eq!((p[0].unread, p[0].selected), (1, 1));
            r.activate(START).await.unwrap();
            if exists {
                r.gmail.existing("prior", MIME, false);
            }
            r.gmail.original_search_error = Some(Error("network"));
            assert_eq!(r.cycle(START + 1).await.unwrap().problems, 1);
            assert_eq!(r.gmail.inserts, 0);
            r.gmail.original_search_error = None;
            r.reopen();
            let q = r.cycle(START + 5000).await.unwrap();
            assert_eq!(
                (q.linked, q.copied, q.problems),
                (usize::from(exists), usize::from(!exists), 0)
            );
            r.reopen();
            r.cycle(START + 6000).await.unwrap();
            assert_eq!(r.gmail.mail.len(), 1);
            assert!(r.source.writes.is_empty());
        }
    }
}

#[tokio::test]
async fn initial_preview_accepts_the_same_messages_in_a_different_order() {
    for range in ["2", "3\n2", "4\n1", "5\n2000-01-01"] {
        let mut r = Rig::inactive_with_transport(GmailTransport::Imap);
        let now = postnaru::now();
        r.source.add("INBOX", mail(false, now - 100));
        r.source.add("INBOX", mail(false, now - 50));
        r.source.reverse_next_history = true;
        let (result, screen) = r.first_start(&format!("\n{range}\n→\nq")).await;
        assert_eq!(result, Ok(()), "{range}");
        assert!(!screen.contains("메일함이 바뀌었습니다."));
        assert_eq!(r.source.history_calls, 2);
        assert_eq!(r.count("copies", "stage='pending'"), 2);
        assert_eq!(r.gmail.inserts, 0);
        assert!(r.source.writes.is_empty());
    }
}

#[tokio::test]
async fn same_count_with_a_different_initial_message_needs_new_consent() {
    for range in ["2", "3\n1"] {
        let mut r = Rig::inactive_with_transport(GmailTransport::Imap);
        let now = postnaru::now();
        r.source.add("INBOX", mail(false, now - 100));
        if range == "2" {
            r.source.add("INBOX", mail(true, now - 50));
            r.source.snapshots_before_change = 2;
            r.source.toggle_seen_on_snapshot = vec![1, 2];
        } else {
            r.source.snapshots_before_change = 1;
            r.source.after_snapshot = Some(mail(false, now - 50));
        }
        let (result, screen) = r.first_start(&format!("\n{range}\n→\nq")).await;
        assert_eq!(result, Err(Error("onboarding-cancelled")));
        assert!(screen.contains("메일함이 바뀌었습니다."));
        assert_eq!(r.count("copies", "1=1") + r.count("folders", "1=1"), 0);
        assert_eq!(r.gmail.inserts, 0);
        assert!(r.source.writes.is_empty());
    }
}

#[tokio::test]
async fn continuing_new_only_finishes_the_original_label_without_a_second_delivery() {
    for answers in ["\n1\n→\n", "\n1\nL↓\nNewLabel\n→\n", "\n1\nL↓↓\n→\n"] {
        let now = postnaru::now();
        let mut r = Rig::inactive_with_transport(GmailTransport::Imap);
        r.source.folders.insert("INBOX".into(), (0, 1));
        r.activate(now - 120).await.unwrap();
        r.source.add("INBOX", mail(false, now - 70));
        r.gmail.lose_response = true;
        r.cycle(now - 60).await.unwrap();
        r.gmail.mail.get_mut("new1").unwrap().missing_label = true;
        assert_eq!(r.count("copies", "stage='in_flight'"), 1);
        r.reopen();
        r.wizard(answers, true).await.0.unwrap();
        assert_eq!(r.count("copies", "stage='in_flight'"), 1);
        r.reopen();
        r.cycle(now + 4000).await.unwrap();
        assert_eq!(r.count("copies", "stage='label_pending'"), 1);
        r.reopen();
        assert_eq!(r.cycle(now + 8000).await.unwrap().recovered, 1);
        assert_eq!(r.gmail.linked_labels["new1"], "PostNaru");
        assert!(!r.gmail.mail["new1"].missing_label);
        r.gmail.mail.get_mut("new1").unwrap().seen = true;
        assert_eq!(r.cycle(now + 9000).await.unwrap().read_events, 1);
        assert_eq!(r.gmail.inserts, 1);
        assert_eq!(r.source.writes, [("INBOX".into(), 1)]);
    }
}

#[tokio::test]
async fn gone_gmail_predecessor_still_requires_the_same_naver_anchor_and_trash_uid() {
    for case in ["unchanged", "body", "date", "renumbered", "pending"] {
        let mut r = Rig::inactive_with_transport(GmailTransport::Imap);
        r.config.folders.push("Other".into());
        r.source.folders.insert("INBOX".into(), (0, 1));
        r.activate(START).await.unwrap();
        r.source.add("INBOX", mail(false, START + 1));
        r.cycle(START + 2).await.unwrap();
        r.gmail.mail.remove("new1");
        r.cycle(START + 3).await.unwrap();
        assert_eq!(r.count("copies", "stage='gone' AND uid=1"), 1);
        r.source.add("INBOX", mail(false, START + 4));
        if case == "pending" {
            r.source.fail_fetch_uid = Some(2);
        }
        r.cycle(START + 5).await.unwrap();
        r.source.fail_fetch_uid = None;
        let moved = r.source.mail.remove(&("INBOX".into(), 2)).unwrap();
        r.source.mail.insert(
            ("Trash".into(), if case == "renumbered" { 22 } else { 2 }),
            moved,
        );
        r.source.folders.get_mut("INBOX").unwrap().1 = 2;
        let anchor = r.source.mail.get_mut(&("INBOX".into(), 1)).unwrap();
        match case {
            "body" => anchor.raw.push(b'!'),
            "date" => anchor.internal_date += 1,
            _ => (),
        }
        r.reopen();
        r.cycle(START + 6).await.unwrap();
        assert_eq!(
            r.state.folder("INBOX").unwrap().unwrap().blocked,
            case != "unchanged",
            "{case}"
        );
        r.reopen();
        r.source.folders.get_mut("INBOX").unwrap().1 = 5;
        r.source.add("INBOX", mail(false, START + 7));
        r.source.add("Other", mail(false, START + 8));
        r.cycle(START + 5000).await.unwrap();
        assert_eq!(
            r.count("copies", "folder='INBOX' AND uid=5 AND stage='done'"),
            i64::from(case == "unchanged")
        );
        assert_eq!(r.count("copies", "folder='Other' AND stage='done'"), 1);
        assert_eq!(r.count("copies", "stage='gone' AND uid=1"), 1);
        assert!(r.source.writes.is_empty());
        assert_eq!(r.count("events", "action='trash-move'"), 0);
    }
}

#[tokio::test]
async fn temporary_pause_keeps_only_unsent_changes_until_verified_recovery() {
    for moving in [false, true] {
        for action in [
            "apply",
            "undo",
            "changed original",
            "lost response",
            "legacy hold",
        ] {
            let start = postnaru::now() - 180;
            let mut r = Rig::inactive_with_transport(GmailTransport::Imap);
            r.source.folders.insert("INBOX".into(), (0, 1));
            r.activate(start).await.unwrap();
            if moving {
                r.state.set("trash_policy", "trash-move").unwrap();
            }
            // UID 1 is the target, UID 2 independently proves mailbox continuity.
            for n in 1..=3 {
                r.source.add("INBOX", mail(false, start + n));
            }
            assert_eq!(r.cycle(start + 4).await.unwrap().copied, 3);
            assert!(r.healthy());
            let target = ("INBOX".to_owned(), 1);
            let latest = r.source.mail.remove(&("INBOX".to_owned(), 3)).unwrap();
            r.source.folders.get_mut("INBOX").unwrap().1 = 3;
            let m = r.gmail.mail.get_mut("new1").unwrap();
            m.trash = moving;
            m.seen = !moving;
            // The latest mail has left INBOX but is not visible in Trash yet.
            for t in [5, 65] {
                r.reopen();
                r.cycle(start + t).await.unwrap();
                assert!(r.state.folder("INBOX").unwrap().unwrap().blocked);
                assert_eq!(r.count("events", "stage='pending'"), 1);
                assert!(!r.healthy());
                assert!(!r.source.mail[&target].seen);
                assert!(r.source.writes.is_empty());
            }
            match action {
                "undo" => {
                    let m = r.gmail.mail.get_mut("new1").unwrap();
                    m.trash = false;
                    m.seen = false;
                }
                "changed original" => r.source.mail.get_mut(&target).unwrap().raw.push(b'!'),
                "lost response" => r.source.lost_store = true,
                "legacy hold" => {
                    r.state
                        .db
                        .execute(
                            "UPDATE events SET stage='held',error='mapping-unavailable'",
                            [],
                        )
                        .unwrap();
                }
                _ => (),
            }
            r.source.mail.insert(("Trash".into(), 3), latest);
            r.reopen();
            let restored = r.cycle(start + 130).await.unwrap();
            assert!(!r.state.folder("INBOX").unwrap().unwrap().blocked);
            assert_eq!(
                restored.read_events,
                usize::from(!moving && action == "apply")
            );
            assert_eq!(
                restored.moved_to_trash,
                usize::from(moving && action == "apply")
            );
            assert_eq!(r.count("events", "stage='pending'"), 0);
            assert_eq!(
                r.count("events", "stage='done'"),
                i64::from(action == "apply")
            );
            if action == "undo" {
                assert_eq!(r.count("events", "stage='skipped'"), 1);
            }
            if action == "lost response" {
                // Simulate the user undoing a write whose response never arrived.
                assert_eq!(r.count("events", "stage='uncertain'"), 1);
                if moving {
                    let original = r.source.mail.remove(&("Trash".into(), 1)).unwrap();
                    r.source.mail.insert(target.clone(), original);
                } else {
                    r.source.mail.get_mut(&target).unwrap().seen = false;
                }
            }
            r.reopen();
            let next = r.cycle(start + 180).await.unwrap();
            assert_eq!(next.read_events + next.moved_to_trash, 0);
            assert_eq!(
                r.source.mail.contains_key(&target),
                !(moving && action == "apply")
            );
            if let Some(mail) = r.source.mail.get(&target) {
                assert_eq!(mail.seen, !moving && action == "apply");
            }
            if matches!(action, "apply" | "undo") {
                assert_eq!(next.problems, 0);
                assert!(r.healthy());
            } else if action == "legacy hold" {
                assert_eq!(
                    r.count("events", "stage='held' AND error='mapping-unavailable'"),
                    1
                );
                assert!(!r.healthy());
            }
            assert_eq!(r.gmail.inserts, 3);
        }
    }
}

#[tokio::test]
async fn pre_dispatch_capability_errors_survive_restart_and_recheck_gmail_before_writing() {
    for err in ["naver-trash-unavailable", "seen-not-permanent"] {
        for revert in [false, true] {
            let moving = err == "naver-trash-unavailable";
            let mut r = Rig::inactive_with_transport(GmailTransport::Imap);
            r.source.folders.insert("INBOX".into(), (0, 1));
            r.activate(START).await.unwrap();
            if moving {
                r.state.set("trash_policy", "trash-move").unwrap();
            }
            r.source.add("INBOX", mail(false, START + 1));
            r.cycle(START + 2).await.unwrap();
            let m = r.gmail.mail.get_mut("new1").unwrap();
            if moving {
                m.trash = true;
            } else {
                m.seen = true;
            }
            r.source.fail_before_write = Some(Error(err));
            for t in [3, 6] {
                r.reopen();
                assert_eq!(r.cycle(START + t).await.unwrap().problems, 1);
                assert_eq!(
                    r.count("events", &format!("stage='pending' AND error='{err}'")),
                    1
                );
                assert_eq!(
                    r.state.get("last_error").unwrap().as_deref(),
                    Some("cycle-has-pending-problems")
                );
                assert!(r.source.writes.is_empty());
                assert!(r.source.mail.contains_key(&("INBOX".into(), 1)));
            }
            if revert {
                let m = r.gmail.mail.get_mut("new1").unwrap();
                m.trash = false;
                m.seen = false;
            }
            r.reopen();
            let recovered = r.cycle(START + 5000).await.unwrap();
            assert_eq!(recovered.problems, 0);
            assert_eq!(r.state.get("last_error").unwrap().as_deref(), Some(""));
            assert_eq!(recovered.moved_to_trash, usize::from(moving && !revert));
            assert_eq!(recovered.read_events, usize::from(!moving && !revert));
            assert_eq!(r.count("events", "stage='done'"), i64::from(!revert));
            assert_eq!(r.count("events", "stage='skipped'"), i64::from(revert));
            r.reopen();
            let again = r.cycle(START + 6000).await.unwrap();
            assert_eq!(again.moved_to_trash + again.read_events, 0);
        }
    }
}

#[tokio::test]
async fn health_command_tracks_capability_failure_and_recovery_with_a_recent_success() {
    for error in ["seen-not-permanent", "naver-trash-unavailable"] {
        let t = postnaru::now() - 100;
        let mut r = Rig::inactive_with_transport(GmailTransport::Imap);
        r.activate(t).await.unwrap();
        if error == "naver-trash-unavailable" {
            r.state.set("trash_policy", "trash-move").unwrap();
        }
        r.source.add("INBOX", mail(false, t + 1));
        r.cycle(t + 2).await.unwrap();
        assert!(r.healthy());
        let m = r.gmail.mail.get_mut("new1").unwrap();
        if error == "naver-trash-unavailable" {
            m.trash = true;
        } else {
            m.seen = true;
        }
        r.source.fail_before_write = Some(Error(error));
        r.cycle(t + 3).await.unwrap();
        assert!(!r.healthy());
        r.reopen();
        r.cycle(t + 7).await.unwrap();
        assert!(!r.healthy());
        r.cycle(t + 100).await.unwrap();
        assert!(r.healthy());
        assert_eq!(r.count("events", "stage='done'"), 1);
    }
}

async fn imap_recovery_rig(t: i64) -> Rig {
    let mut r = Rig::inactive_with_transport(GmailTransport::Imap);
    r.source.folders.insert("INBOX".to_owned(), (0, 1));
    r.activate(t).await.unwrap();
    r
}

async fn recover_choice(r: &mut Rig, input: &str) -> Result<String> {
    let mut out = Vec::new();
    postnaru::recovery::choose(
        &r.state,
        &r.config,
        &mut r.source,
        &mut input.as_bytes(),
        &mut out,
    )
    .await?;
    Ok(String::from_utf8(out).unwrap())
}

#[tokio::test]
async fn refused_appends_recover_after_restart_without_duplicating_later_mail() {
    for refusal in ["gmail-append-not-sent", "gmail-append-rejected"] {
        let mut r = imap_recovery_rig(START).await;
        for i in 1..=30 {
            r.source.add("INBOX", mail(false, START + i));
        }
        r.gmail.append_error = Some(Error(refusal));
        r.cycle(START + 31).await.unwrap();
        r.cycle(START + 32).await.unwrap();
        r.cycle(START + 70).await.unwrap();
        r.cycle(START + 71).await.unwrap();
        assert_eq!(r.count("copies", "stage='prepared' AND attempts=2"), 30);
        assert_eq!(r.gmail.attempts, 60);
        assert_eq!(r.gmail.inserts, 0);
        r.gmail.append_error = None;
        r.reopen();
        r.source.add("INBOX", mail(false, START + 75));
        assert_eq!(r.cycle(START + 76).await.unwrap().copied, 1);
        for time in [100, 160, 220] {
            r.cycle(START + time).await.unwrap();
        }
        assert_eq!(r.gmail.inserts, 31);
        assert_eq!(
            r.gmail.insert_dates.iter().collect::<HashSet<_>>().len(),
            31
        );
        assert_eq!(r.count("copies", "stage='done'"), 31);
        assert_eq!(r.state.get("last_error").unwrap().as_deref(), Some(""));
    }
}

#[tokio::test]
async fn an_excluded_twin_does_not_cancel_the_originals_pending_retry() {
    let mut r = imap_recovery_rig(START).await;
    for _ in 0..2 {
        r.source.add("INBOX", mail(false, START + 1));
    }
    r.gmail.append_error = Some(Error("gmail-append-rejected"));
    r.cycle(START + 3).await.unwrap();
    assert_eq!(r.count("copies", "uid=1 AND stage='prepared'"), 1);
    assert_eq!(r.count("copies", "uid=2 AND error='ambiguous-arrival'"), 1);
    r.gmail.append_error = None;
    r.reopen();
    assert_eq!(r.cycle(START + 100).await.unwrap().copied, 1);
    assert_eq!(r.count("copies", "uid=1 AND stage='done'"), 1);
    recover_choice(&mut r, "1\n복구\n").await.unwrap();
    assert_eq!(r.cycle(START + 110).await.unwrap().copied, 1);
    assert_eq!(r.count("copies", "uid=2 AND stage='file_saved'"), 1);
    assert_eq!(r.gmail.inserts, 2);
    assert!(r.source.writes.is_empty());
}

#[tokio::test]
async fn lost_reply_never_replays_on_empty_lookup_without_per_message_consent() {
    for cause in [
        "network",
        "imap-rejected",
        "gmail-append-response-timeout",
        "gmail-appended-lookup-timeout",
    ] {
        let mut r = imap_recovery_rig(START).await;
        r.source.add("INBOX", mail(false, START + 1));
        r.gmail.append_error = Some(Error(cause));
        r.cycle(START + 2).await.unwrap();
        r.gmail.append_error = None;
        r.reopen();
        // Reproduce the review's 30-day window with a simulated clock.
        let hours = if cause == "network" { 720 } else { 3 };
        for hour in 1..=hours {
            r.cycle(START + hour * 3600).await.unwrap();
        }
        let now = START + hours * 3600;
        assert_eq!(r.gmail.attempts, 1);
        assert_eq!(
            r.state
                .queue_progress(&r.config.folders)
                .unwrap()
                .unconfirmed,
            1
        );
        recover_choice(&mut r, "1\n\n").await.unwrap();
        assert_eq!(r.count("copies", "stage='in_flight'"), 1);
        let screen = recover_choice(&mut r, "1\n복구\n").await.unwrap();
        assert!(screen.contains("중복") && screen.contains("한 통"));
        assert_eq!(r.gmail.attempts, 1);
        r.reopen();
        r.gmail.error = Some(Error("reconciliation-incomplete"));
        r.cycle(now + 1).await.unwrap();
        assert_eq!(r.gmail.attempts, 1);
        r.gmail.error = None;
        r.cycle(now + 3600).await.unwrap();
        r.cycle(now + 7200).await.unwrap();
        assert_eq!(r.gmail.inserts, 1);
        assert_eq!(r.gmail.attempts, 2);
    }
}

#[tokio::test]
async fn recover_checks_late_gmail_delivery_and_source_changes_before_resending() {
    for mode in [
        "original",
        "marker",
        "changed",
        "date",
        "spam",
        "lost_again",
    ] {
        let mut r = imap_recovery_rig(START).await;
        r.source.add("INBOX", mail(false, START + 1));
        r.gmail.lose_response = mode == "marker";
        r.gmail.lose_write_without_delivery = mode != "marker";
        r.cycle(START + 2).await.unwrap();
        recover_choice(&mut r, "1\n복구\n").await.unwrap();
        r.gmail.lose_write_without_delivery = mode == "lost_again";
        match mode {
            "original" | "spam" => {
                r.gmail.existing("arrived", MIME, false);
                r.gmail.mail.get_mut("arrived").unwrap().spam = mode == "spam";
            }
            "changed" => r
                .source
                .mail
                .get_mut(&("INBOX".into(), 1))
                .unwrap()
                .raw
                .push(0),
            "date" => {
                r.source
                    .mail
                    .get_mut(&("INBOX".into(), 1))
                    .unwrap()
                    .internal_date += 1
            }
            _ => (),
        }
        r.cycle(START + 4).await.unwrap();
        r.gmail.lose_write_without_delivery = false;
        r.reopen();
        r.cycle(START + 4000).await.unwrap();
        assert_eq!(
            r.gmail.attempts,
            if mode == "lost_again" { 2 } else { 1 },
            "{mode}"
        );
        assert_eq!(
            r.count("copies", "stage='done'"),
            i64::from(matches!(mode, "marker" | "original")),
            "{mode}"
        );
        assert!(r.source.writes.is_empty());
    }
}

#[tokio::test]
async fn approved_file_recovery_preserves_every_byte_and_never_controls_the_original() {
    use base64::{Engine, engine::general_purpose::STANDARD};
    for kind in ["header", "lf", "boundary"] {
        let mut r = imap_recovery_rig(START).await;
        r.state.set("trash_policy", "trash-move").unwrap();
        let mut original = mail(false, START + 1);
        match kind {
            "header" => original.raw = marked(MIME, "untrusted").unwrap(),
            "lf" => original.raw = b"Subject: only LF\n\nbody\n\0\xff".to_vec(),
            _ => original.internal_date = START,
        }
        let bytes = original.raw.clone();
        r.source.add("INBOX", original);
        r.cycle(START + 2).await.unwrap();
        assert_eq!(r.count("copies", "stage='held' AND digest<>''"), 1);
        assert_eq!(
            r.state
                .queue_progress(&r.config.folders)
                .unwrap()
                .recoverable_files,
            1
        );
        assert!(
            recover_choice(&mut r, "1\n\n")
                .await
                .unwrap()
                .contains("original.eml")
        );
        r.cycle(START + 4).await.unwrap();
        assert_eq!(r.gmail.attempts, 0);
        recover_choice(&mut r, "1\n복구\n").await.unwrap();
        r.gmail.lose_response = true;
        r.cycle(START + 6).await.unwrap();
        r.reopen();
        r.gmail.mail.get_mut("new1").unwrap().missing_label = true;
        for i in [4000, 4010, 4020] {
            r.cycle(START + i).await.unwrap();
        }
        assert_eq!(r.count("copies", "stage='file_saved'"), 1);
        assert_eq!(r.gmail.attempts, 1);
        let saved = r.gmail.mail.get_mut("new1").unwrap();
        let body = std::str::from_utf8(saved.raw.as_ref().unwrap()).unwrap();
        assert_eq!(body.matches("X-PostNaru-Operation:").count(), 1);
        let encoded = body.split_once("\r\n\r\n").unwrap().1.replace("\r\n", "");
        assert_eq!(STANDARD.decode(encoded).unwrap(), bytes);
        saved.seen = true;
        r.cycle(START + 4030).await.unwrap();
        r.gmail.mail.get_mut("new1").unwrap().trash = true;
        r.cycle(START + 4040).await.unwrap();
        assert_eq!(r.count("events", "1"), 0);
        assert!(r.source.writes.is_empty());
        assert_eq!(r.source.mail[&("INBOX".into(), 1)].raw, bytes);
        assert_eq!(
            r.state.queue_progress(&r.config.folders).unwrap().completed,
            1
        );
    }
}

#[tokio::test]
async fn selection_is_bound_to_one_unchanged_receipt_and_refuses_uid_reuse() {
    let mut r = imap_recovery_rig(START).await;
    for i in 1..=2 {
        let mut m = mail(false, START + i);
        m.raw = marked(&m.raw, "untrusted").unwrap();
        r.source.add("INBOX", m);
    }
    r.cycle(START + 3).await.unwrap();
    assert!(recover_choice(&mut r, "3\n복구\n").await.is_err());
    recover_choice(&mut r, "2\n복구\n").await.unwrap();
    assert_eq!(r.count("copies", "uid=2 AND stage='retry_requested'"), 1);
    r.source
        .mail
        .get_mut(&("INBOX".into(), 1))
        .unwrap()
        .internal_date += 1;
    assert_eq!(
        recover_choice(&mut r, "1\n복구\n").await,
        Err(Error("source-content-changed"))
    );
    r.source
        .mail
        .get_mut(&("INBOX".into(), 2))
        .unwrap()
        .raw
        .push(1);
    r.cycle(START + 4).await.unwrap();
    assert_eq!(r.gmail.attempts, 0);
    assert_eq!(
        r.count(
            "copies",
            "uid=2 AND stage='held' AND error='source-content-changed'"
        ),
        1
    );
    assert!(r.source.writes.is_empty());
}

#[tokio::test]
async fn read_only_review_clears_health_only_for_the_same_seen_receipt() {
    for case in [
        "seen",
        "unread",
        "changed",
        "date",
        "missing",
        "trash-read",
        "crash",
    ] {
        let t = postnaru::now() - 30;
        let mut r = imap_recovery_rig(t).await;
        r.source.add("INBOX", mail(false, t + 1));
        r.cycle(t + 2).await.unwrap();
        if case == "trash-read" {
            r.state.set("trash_policy", "trash-read").unwrap();
            r.gmail.mail.get_mut("new1").unwrap().trash = true;
        } else {
            r.gmail.mail.get_mut("new1").unwrap().seen = true;
        }
        r.source.lost_store = true;
        r.cycle(t + 4).await.unwrap();
        assert_eq!(r.count("events", "stage='uncertain'"), 1, "{case}");
        assert!(!r.healthy());
        let key = ("INBOX".into(), 1);
        match case {
            "unread" => r.source.mail.get_mut(&key).unwrap().seen = false,
            "changed" => r.source.mail.get_mut(&key).unwrap().raw.push(9),
            "date" => r.source.mail.get_mut(&key).unwrap().internal_date += 1,
            "missing" => {
                r.source.mail.remove(&key);
            }
            "crash" => {
                r.state
                    .db
                    .execute("UPDATE events SET stage='in_flight'", [])
                    .unwrap();
            }
            _ => (),
        }
        r.reopen();
        let report = r.cycle(t + 20).await.unwrap();
        let confirmed = matches!(case, "seen" | "trash-read" | "crash");
        assert_eq!(report.confirmed_reads, usize::from(confirmed), "{case}");
        assert_eq!(r.healthy(), confirmed, "{case}");
        assert_eq!(
            r.count("events", "stage='uncertain'"),
            i64::from(!confirmed),
            "{case}"
        );
        assert_eq!(r.count("copies", "stage='done'"), 1);
        if case == "unread" {
            r.source.mail.get_mut(&key).unwrap().seen = true;
            r.cycle(t + 21).await.unwrap();
            assert!(r.healthy());
        }
        assert_eq!(r.source.writes.len(), 1);
    }
}

#[tokio::test]
async fn missed_read_confirmations_rotate_past_an_unavailable_source() {
    let mut r = imap_recovery_rig(START).await;
    for date in 1..=3 {
        r.source.add("INBOX", mail(false, START + date));
    }
    r.cycle(START + 4).await.unwrap();
    for m in r.gmail.mail.values_mut() {
        m.seen = true;
    }
    r.cycle(START + 5).await.unwrap();
    assert_eq!(r.source.writes.len(), 3);
    // Simulate a crash before any of these acknowledgements were stored.
    r.state
        .db
        .execute("UPDATE events SET stage='in_flight'", [])
        .unwrap();
    r.config.max_copies_per_cycle = 1;
    r.source.fail_fetch_uid = Some(1);
    for (t, n) in [(6, 0), (7, 1), (8, 1)] {
        r.reopen();
        assert_eq!(r.cycle(START + t).await.unwrap().confirmed_reads, n);
    }
    assert_eq!(r.count("events", "stage='uncertain'"), 1);
    r.source.fail_fetch_uid = None;
    assert_eq!(r.cycle(START + 9).await.unwrap().confirmed_reads, 1);
    assert_eq!(r.count("events", "stage='done'"), 3);
    assert_eq!(r.source.writes.len(), 3);
}

#[tokio::test]
async fn retry_now_wakes_only_scheduled_checks_while_waiting() {
    use postnaru::progress::{Feed, Frame};
    use tokio::net::UnixDatagram;
    assert_eq!(
        (1..=8)
            .map(|n| Error("network").delay(n))
            .collect::<Vec<_>>(),
        [60, 120, 240, 300, 300, 300, 300, 300]
    );
    assert_eq!(Error("rate-limit").delay(9), 3600);
    let mut r = imap_recovery_rig(START).await;
    r.source.add("INBOX", mail(false, START + 1));
    r.gmail.lose_write_without_delivery = true;
    r.cycle(START + 2).await.unwrap();
    let feed = Feed::open(&r.config.state_dir).unwrap();
    let sock = UnixDatagram::unbound().unwrap();
    let path = r.config.state_dir.join("monitor-actions.sock");
    let mut frame = Frame::default();
    let mut review = false;
    let folders = &r.config.folders;
    for stage in ["active", "limited", "waiting"] {
        match stage {
            "limited" => frame.wait_until(START + 400, Some(Error("rate-limit"))),
            "waiting" => frame.wait_until(START + 500, Some(Error("network"))),
            _ => (),
        }
        sock.send_to(b"T", &path).await.unwrap();
        Feed::actions_ready(Some(&feed)).await.unwrap();
        feed.accept_actions(&r.state, folders, &mut frame, &mut review)
            .unwrap();
        assert_eq!(frame.take_retry(), stage == "waiting");
        assert!(!frame.take_retry());
        assert_eq!(
            r.count("copies", "stage='in_flight' AND retry_at=0"),
            i64::from(stage == "waiting")
        );
    }
    r.gmail.lose_write_without_delivery = false;
    r.cycle(START + 3).await.unwrap();
    assert_eq!(r.gmail.attempts, 1);
    assert_eq!(r.gmail.recovery_labels.len(), 1);
    assert!(!review);
}

use postnaru::{
    config::Config,
    engine,
    error::{Error, Result},
    gmail::{Destination, Message, marked, owned},
    hash,
    source::{Mail, Snapshot, Source},
    state::{self, Job, State},
};
use std::{collections::BTreeMap, path::PathBuf};

const MIME: &[u8] = include_bytes!("fixtures/korean-multipart.eml");
const START: i64 = 1_800_000_000;

#[derive(Default)]
struct FakeSource {
    folders: BTreeMap<String, (u32, u32)>,
    mail: BTreeMap<(String, u32), Mail>,
    writes: Vec<(String, u32)>,
    after_snapshot: Option<Mail>,
    error: Option<Error>,
    lost_store: bool,
    fail_store_commit: Option<PathBuf>,
    fail_fetch_uid: Option<u32>,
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
    async fn snapshot(&mut self, folder: &str) -> Result<Snapshot> {
        if let Some(e) = self.error {
            return Err(e);
        }
        let (epoch, next_uid) = *self.folders.entry(folder.into()).or_insert((1, 1));
        let exists = self.mail.keys().filter(|(name, _)| name == folder).count() as u32;
        if let Some(mail) = self.after_snapshot.take() {
            self.add(folder, mail);
        }
        Ok(Snapshot {
            epoch,
            next_uid,
            exists,
        })
    }
    async fn uids(&mut self, folder: &str, epoch: u32, start: u32, end: u32) -> Result<Vec<u32>> {
        self.check(folder, epoch)?;
        Ok(self
            .mail
            .keys()
            .filter_map(|(f, u)| (f == folder && *u >= start && *u <= end).then_some(*u))
            .collect())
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
    ) -> Result<()> {
        self.check(folder, epoch)?;
        let mail = self
            .mail
            .get_mut(&(folder.into(), uid))
            .ok_or(Error("source-missing"))?;
        if hash(&mail.raw) != digest || mail.internal_date != internal_date {
            return Err(Error("source-content-changed"));
        }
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
    inserts: usize,
    labels: usize,
    lose_response: bool,
    reject_before_insert: bool,
    error: Option<Error>,
    fail_commit: Option<PathBuf>,
    identity: String,
    hang_insert: bool,
    label_error: Option<Error>,
}
impl Destination for FakeGmail {
    async fn identity(&mut self) -> Result<String> {
        Ok(if self.identity.is_empty() {
            "synthetic@gmail.com".into()
        } else {
            self.identity.clone()
        })
    }
    async fn label(&mut self, _: &str) -> Result<String> {
        self.labels += 1;
        if let Some(e) = self.label_error {
            return Err(e);
        }
        Ok("project-label".into())
    }
    async fn insert(&mut self, raw: &[u8], seen: bool, _: &str) -> Result<String> {
        if self.hang_insert {
            std::future::pending::<()>().await;
        }
        if self.reject_before_insert {
            return Err(Error("network"));
        }
        self.inserts += 1;
        let id = format!("new{}", self.inserts);
        self.mail.insert(
            id.clone(),
            Message {
                id: id.clone(),
                seen,
                trash: false,
                raw: Some(raw.to_vec()),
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
    async fn get(&mut self, id: &str, _: bool) -> Result<Option<Message>> {
        if let Some(e) = self.error {
            return Err(e);
        }
        Ok(self.mail.get(id).cloned())
    }
    async fn reconcile(&mut self, job: &Job) -> Result<Vec<Message>> {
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
        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            naver_account: "synthetic@naver.com".into(),
            gmail_account: "synthetic@gmail.com".into(),
            folders: vec!["INBOX".into()],
            gmail_label: "PostNaru".into(),
            state_dir: dir.path().join("state"),
            naver_password_file: Some(dir.path().join("password")),
            gmail_oauth_file: dir.path().join("oauth"),
            gmail_transport: Default::default(),
            gmail_password_file: None,
            poll_seconds: 60,
            max_copies_per_cycle: 25,
            max_message_bytes: 25_000_000,
        };
        state::prepare_dir(&config.state_dir).unwrap();
        let state = State::create(&config.state_dir, &config.binding()).unwrap();
        let mut source = FakeSource::default();
        source.add("INBOX", mail(false, START - 500));
        source.folders.get_mut("INBOX").unwrap().0 = epoch;
        engine::activate(&state, &mut source, &config, START)
            .await
            .unwrap();
        Self {
            dir,
            config,
            state,
            source,
            gmail: FakeGmail::default(),
        }
    }
    async fn cycle(&mut self, time: i64) -> Result<engine::Report> {
        engine::cycle(
            &mut self.state,
            &mut self.source,
            &mut self.gmail,
            &self.config,
            time,
            25,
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
        self.state = State::open(&self.config.state_dir, &self.config.binding(), false).unwrap();
    }
}

#[tokio::test]
async fn old_unread_and_existing_gmail_are_untouched() {
    let mut r = Rig::new().await;
    r.gmail.mail.insert(
        "old".into(),
        Message {
            id: "old".into(),
            seen: false,
            trash: false,
            raw: Some(MIME.to_vec()),
        },
    );
    r.cycle(START + 1).await.unwrap();
    assert_eq!(r.gmail.inserts, 0);
    assert_eq!(r.gmail.labels, 0);
    assert!(!r.gmail.mail["old"].seen);
    assert!(!r.source.mail[&("INBOX".into(), 1)].seen);
    r.source.add("INBOX", mail(false, START + 2));
    r.cycle(START + 3).await.unwrap();
    assert_eq!(r.gmail.inserts, 1);
    assert!(!r.gmail.mail["old"].seen);
    assert_eq!(r.count("copies", "gmail_id='old'"), 0);
    assert_eq!(r.gmail.mail["old"].raw.as_deref(), Some(MIME));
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
    r.gmail.mail.remove("new1");
    r.cycle(START + 4).await.unwrap();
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
async fn lost_insert_response_recovers_without_reinsertion() {
    let mut r = Rig::new().await;
    r.source.add("INBOX", mail(false, START + 1));
    r.gmail.lose_response = true;
    r.cycle(START + 2).await.unwrap();
    assert_eq!(r.count("copies", "stage='in_flight'"), 1);
    r.reopen();
    r.cycle(START + 100).await.unwrap();
    assert_eq!(r.gmail.inserts, 1);
    assert_eq!(r.count("copies", "stage='done'"), 1);
}

#[tokio::test]
async fn zero_or_multiple_recovery_matches_never_resend_or_adopt() {
    let mut r = Rig::new().await;
    r.source.add("INBOX", mail(false, START + 1));
    r.gmail.reject_before_insert = true;
    r.cycle(START + 2).await.unwrap();
    r.gmail.reject_before_insert = false;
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
            assert_eq!(r.count("events", "stage='held'"), 1);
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
    assert!(State::open(&r.config.state_dir, "different-account", false).is_err());
    assert!(State::open(&r.dir.path().join("absent"), &r.config.binding(), false).is_err());
    assert!(!r.dir.path().join("absent").exists());
    let corrupt = r.dir.path().join("corrupt");
    state::prepare_dir(&corrupt).unwrap();
    std::fs::write(corrupt.join("identity"), "synthetic").unwrap();
    std::fs::write(corrupt.join("postnaru.db"), "not sqlite").unwrap();
    assert!(State::open(&corrupt, &r.config.binding(), false).is_err());
    assert!(State::create(&r.config.state_dir, &r.config.binding()).is_err());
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
    assert!(!r.config.naver_password_file.as_ref().unwrap().exists());
    let backup = r.dir.path().join("backup");
    assert!(
        run(&["backup", "--output", backup.to_str().unwrap()])
            .status
            .success()
    );
    let restored = State::open(&backup, &r.config.binding(), false).unwrap();
    assert_eq!(restored.folder("INBOX").unwrap().unwrap().next_uid, 2);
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
        r.cycle(START + 3).await.unwrap();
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

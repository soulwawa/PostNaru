use postnaru::state::{self, State};
use std::path::PathBuf;

fn config() -> postnaru::config::Config {
    postnaru::config::Config {
        naver_account: "synthetic@naver.com".into(),
        gmail_account: "synthetic@gmail.com".into(),
        folders: vec!["INBOX".into()],
        smart_folders: false,
        extra_folders: vec![],
        gmail_label: "PostNaru".into(),
        gmail_label_override: None,
        state_dir: dir(),
        naver_password_file: None,
        gmail_oauth_file: PathBuf::new(),
        gmail_transport: postnaru::config::GmailTransport::Imap,
        gmail_password_file: None,
        poll_seconds: 30,
        max_copies_per_cycle: 1,
        max_message_bytes: 25000000,
        initial_import: Default::default(),
        sync_existing_read: false,
        trash: Default::default(),
    }
}

fn dir() -> PathBuf {
    std::env::var_os("POSTNARU_SYNTHETIC_STATE")
        .map(PathBuf::from)
        .expect("dedicated synthetic volume required")
}

#[test]
#[ignore = "run with a read-only container root and a writable state volume"]
fn sqlite_can_spill_to_disk() {
    let db = rusqlite::Connection::open_in_memory().unwrap();
    // Force temporary pages past the cache even with a small synthetic mailbox.
    db.execute_batch(
        "PRAGMA temp_store=FILE;
         CREATE TEMP TABLE batch(data BLOB NOT NULL);
         PRAGMA temp.cache_size=8;
         WITH RECURSIVE mail(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM mail WHERE n<200)
         INSERT INTO batch SELECT zeroblob(4096) FROM mail;",
    )
    .unwrap();
    let count: u32 = db
        .query_row("SELECT count(*) FROM batch", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 200);
}

#[test]
#[ignore = "run via compose.test.yaml on a new project-only volume"]
fn seed() {
    let dir = dir();
    state::prepare_dir(&dir).unwrap();
    let _lock = state::lock(&dir).unwrap();
    let config = config();
    let mut state = State::create(&dir, &config).unwrap();
    state.add_folder("INBOX", 0, 42, 100).unwrap();
    state.set("active", "1").unwrap();
    let folder = state.folder("INBOX").unwrap().unwrap();
    state.observe_uidnext(&folder, 100).unwrap();
    state.enqueue(&folder, &[42], 43, 101).unwrap();
    let job = state.jobs("1", i64::MAX).unwrap().pop().unwrap();
    state
        .db
        .execute("UPDATE copies SET internal_date=101 WHERE id=?", [job.id])
        .unwrap();
    state.finish_copy(&job, "synthetic-gmail-id").unwrap();
    state.enqueue_initial("INBOX", 0, 12, 85, 100).unwrap();
    assert!(state::lock(&dir).is_err());
    postnaru::config::private_write_new(
        &dir.join("synthetic-config.toml"),
        toml::to_string(&config).unwrap().as_bytes(),
    )
    .unwrap();
}

#[test]
#[ignore = "run after seed in a different container, same volume"]
fn verify_after_recreation() {
    let dir = dir();
    let _lock = state::lock(&dir).unwrap();
    let config = postnaru::config::Config::load(&dir.join("synthetic-config.toml")).unwrap();
    let state = State::open(&dir, &config, false).unwrap();
    assert_eq!(state.copy_label(&config).unwrap(), "");
    let folder = state.folder("INBOX").unwrap().unwrap();
    assert_eq!(folder.epoch, 0);
    assert_eq!(folder.next_uid, 43);
    let job = state.jobs("stage='done'", i64::MAX).unwrap().pop().unwrap();
    assert_eq!(job.gmail_id.as_deref(), Some("synthetic-gmail-id"));
    assert_eq!(job.uid, 42);
    assert_eq!(job.internal_date, Some(101));
    let pending = state.due_copies(&["INBOX"].into(), 200, 1).unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!((pending[0].uid, pending[0].internal_date), (12, Some(85)));
    assert_eq!(
        state.observe_uidnext(&folder, 99),
        Err(postnaru::error::Error("uidnext-regressed"))
    );
    assert!(State::create(&dir, &config).is_err());
}

use postnaru::state::{self, State};
use std::path::PathBuf;

fn config() -> postnaru::config::Config {
    postnaru::config::Config {
        naver_account: "synthetic@naver.com".into(),
        gmail_account: "synthetic@gmail.com".into(),
        folders: vec!["INBOX".into()],
        gmail_label: "PostNaru".into(),
        state_dir: dir(),
        naver_password_file: dir().join("synthetic-password"),
        gmail_oauth_file: dir().join("synthetic-oauth.json"),
        gmail_transport: Default::default(),
        gmail_password_file: None,
        poll_seconds: 30,
        max_copies_per_cycle: 1,
        max_message_bytes: 25000000,
    }
}

fn dir() -> PathBuf {
    std::env::var_os("POSTNARU_SYNTHETIC_STATE")
        .map(PathBuf::from)
        .expect("dedicated synthetic volume required")
}

#[test]
#[ignore = "run via compose.test.yaml on a new project-only volume"]
fn seed() {
    let dir = dir();
    state::prepare_dir(&dir).unwrap();
    let _lock = state::lock(&dir).unwrap();
    let config = config();
    let mut state = State::create(&dir, &config.binding()).unwrap();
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
    assert!(state::lock(&dir).is_err());
    postnaru::config::private_write_new(
        &dir.join("synthetic-config.toml"),
        toml::to_string(&config).unwrap().as_bytes(),
    )
    .unwrap();
    postnaru::config::private_write_new(&config.naver_password_file, b"fake-test-password")
        .unwrap();
    let oauth = postnaru::gmail::Credentials {
        client_id: "synthetic-client".into(),
        client_secret: "synthetic-client-secret".into(),
        refresh_token: "synthetic-refresh".into(),
        scopes: postnaru::gmail::SCOPES
            .iter()
            .map(|s| s.to_string())
            .collect(),
    };
    postnaru::config::private_write_new(
        &config.gmail_oauth_file,
        &serde_json::to_vec(&oauth).unwrap(),
    )
    .unwrap();
}

#[test]
#[ignore = "run after seed in a different container, same volume"]
fn verify_after_recreation() {
    let dir = dir();
    let _lock = state::lock(&dir).unwrap();
    let state = State::open(&dir, &config().binding(), false).unwrap();
    let folder = state.folder("INBOX").unwrap().unwrap();
    assert_eq!(folder.epoch, 0);
    assert_eq!(folder.next_uid, 43);
    let job = state.jobs("stage='done'", i64::MAX).unwrap().pop().unwrap();
    assert_eq!(job.gmail_id.as_deref(), Some("synthetic-gmail-id"));
    assert_eq!(job.uid, 42);
    assert_eq!(job.internal_date, Some(101));
    assert_eq!(
        state.observe_uidnext(&folder, 99),
        Err(postnaru::error::Error("uidnext-regressed"))
    );
    assert!(State::create(&dir, "synthetic-binding").is_err());
}

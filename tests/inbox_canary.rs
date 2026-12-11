//! Opt-in live test. The production engine runs behind an exact fixture allowlist.
use postnaru::{
    config::Config,
    engine,
    error::{Error, Result},
    gmail::Backend,
    hash, now,
    source::{Mail, Naver, Snapshot, Source},
    state::{self, State},
};
use serde::Deserialize;
use std::{collections::HashSet, path::Path};

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Fixture {
    uid: u32,
    digest: String,
    internal_date: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Scope {
    gmail_label: String,
    activated: i64,
    baseline_uid: u32,
    messages: Vec<Fixture>,
}

struct Guarded<S> {
    inner: S,
    fixtures: Vec<Fixture>,
}

impl<S> Guarded<S> {
    fn check(&self, folder: &str, epoch: u32, uid: u32) -> Result<&Fixture> {
        if folder != "INBOX" || epoch != 0 {
            return Err(Error("canary-scope-mismatch"));
        }
        self.fixtures
            .iter()
            .find(|m| m.uid == uid)
            .ok_or(Error("canary-scope-mismatch"))
    }
}

impl<S: Source> Source for Guarded<S> {
    async fn snapshot(&mut self, folder: &str) -> Result<Snapshot> {
        if folder != "INBOX" {
            return Err(Error("canary-scope-mismatch"));
        }
        let value = self.inner.snapshot(folder).await?;
        if value.epoch != 0 {
            return Err(Error("uidvalidity-changed"));
        }
        Ok(value)
    }
    async fn uids(&mut self, folder: &str, epoch: u32, start: u32, end: u32) -> Result<Vec<u32>> {
        if folder != "INBOX" || epoch != 0 {
            return Err(Error("canary-scope-mismatch"));
        }
        let mut uids = self.inner.uids(folder, epoch, start, end).await?;
        // Concurrent ordinary arrivals must never enter the canary queue.
        uids.retain(|uid| self.fixtures.iter().any(|m| m.uid == *uid));
        Ok(uids)
    }
    async fn fetch(&mut self, folder: &str, epoch: u32, uid: u32) -> Result<Option<Mail>> {
        let expected = self.check(folder, epoch, uid)?.clone();
        let value = self.inner.fetch(folder, epoch, uid).await?;
        if value.as_ref().is_some_and(|mail| {
            hash(&mail.raw) != expected.digest || mail.internal_date != expected.internal_date
        }) {
            return Err(Error("canary-source-mismatch"));
        }
        Ok(value)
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
        let expected = self.check(folder, epoch, uid)?;
        if expected.digest != digest || expected.internal_date != internal_date {
            return Err(Error("canary-source-mismatch"));
        }
        self.inner
            .add_seen(folder, epoch, uid, digest, internal_date, before_write)
            .await
    }
}

async fn live_cycle() -> Result<engine::Report> {
    if std::env::var("POSTNARU_LIVE_INBOX_CANARY").as_deref() != Ok("prepared-fixtures-only") {
        return Err(Error("canary-not-enabled"));
    }
    let config = Config::load(Path::new("/run/canary/config.toml"))?;
    let raw_scope = std::fs::read("/run/canary/scope.json")?;
    let scope: Scope =
        serde_json::from_slice(&raw_scope).map_err(|_| Error("canary-scope-invalid"))?;
    if config.smart_folders
        || config.folders != ["INBOX"]
        || config.copy_label() != Some(scope.gmail_label.as_str())
        || !scope.gmail_label.starts_with("PostNaru-INBOX-Test-")
        || config.max_copies_per_cycle != 3
        || scope.messages.is_empty()
        || scope.messages.len() > 3
        || scope.baseline_uid == 0
        || scope.messages.iter().any(|m| {
            m.uid < scope.baseline_uid
                || m.internal_date <= scope.activated
                || m.digest.len() != 64
                || !m.digest.bytes().all(|c| c.is_ascii_hexdigit())
        })
        || scope
            .messages
            .iter()
            .map(|m| m.uid)
            .collect::<HashSet<_>>()
            .len()
            != scope.messages.len()
    {
        return Err(Error("canary-scope-invalid"));
    }
    let _lock = state::lock(&config.state_dir)?;
    let mut state = State::open(&config.state_dir, &config, false)?;
    if state.copy_label(&config)? != scope.gmail_label {
        return Err(Error("canary-scope-invalid"));
    }
    let folder = state
        .folder("INBOX")?
        .ok_or(Error("canary-state-invalid"))?;
    if folder.epoch != 0 || folder.activated != scope.activated {
        return Err(Error("canary-state-invalid"));
    }
    let mut source = Guarded {
        inner: Naver::new(&config)?,
        fixtures: scope.messages,
    };
    let rows = state.jobs("1=1", i64::MAX)?;
    for job in &rows {
        source.check(&job.folder, job.epoch, job.uid)?;
    }
    let fingerprint = hash(&raw_scope);
    match state.get("live-inbox-canary-scope")? {
        Some(saved) if saved == fingerprint => (),
        None if rows.is_empty() => state.set("live-inbox-canary-scope", &fingerprint)?,
        _ => return Err(Error("canary-scope-changed")),
    }
    engine::cycle(
        &mut state,
        &mut source,
        &mut Backend::new(&config)?,
        &config,
        now(),
        3,
    )
    .await
}

#[tokio::test]
#[ignore = "requires explicitly authorized live INBOX fixtures and private scope.json"]
async fn live_inbox_canary() {
    let report = live_cycle().await.unwrap_or_else(|e| panic!("{}", e.0));
    println!("{}", serde_json::to_string(&report).unwrap());
    assert_eq!(report.problems, 0);
}

#[tokio::test]
async fn guard_excludes_other_arrivals_and_rejects_changed_fixture_identity() {
    struct Fake {
        fetched: Vec<u32>,
        written: Vec<u32>,
        mail: Mail,
    }
    impl Source for Fake {
        async fn snapshot(&mut self, _: &str) -> Result<Snapshot> {
            Ok(Snapshot {
                epoch: 0,
                next_uid: 15,
                exists: 5,
            })
        }
        async fn uids(&mut self, _: &str, _: u32, _: u32, _: u32) -> Result<Vec<u32>> {
            Ok(vec![10, 11, 12, 13, 14])
        }
        async fn fetch(&mut self, _: &str, _: u32, uid: u32) -> Result<Option<Mail>> {
            self.fetched.push(uid);
            Ok(Some(self.mail.clone()))
        }
        async fn add_seen(
            &mut self,
            _: &str,
            _: u32,
            uid: u32,
            _: &str,
            _: i64,
            before_write: impl FnOnce() -> Result<()>,
        ) -> Result<()> {
            before_write()?;
            self.written.push(uid);
            Ok(())
        }
    }
    let digest = hash(b"synthetic");
    let mut source = Guarded {
        inner: Fake {
            fetched: vec![],
            written: vec![],
            mail: Mail {
                raw: b"synthetic".to_vec(),
                seen: false,
                internal_date: 20,
            },
        },
        fixtures: [11, 13]
            .into_iter()
            .map(|uid| Fixture {
                uid,
                digest: digest.clone(),
                internal_date: 20,
            })
            .collect(),
    };
    assert_eq!(source.snapshot("INBOX").await.unwrap().epoch, 0);
    assert_eq!(source.uids("INBOX", 0, 10, 14).await.unwrap(), [11, 13]);
    for (folder, epoch, uid) in [("INBOX", 0, 10), ("Other", 0, 11), ("INBOX", 1, 11)] {
        assert!(source.fetch(folder, epoch, uid).await.is_err());
        assert!(
            source
                .add_seen(folder, epoch, uid, &digest, 20, || Ok(()))
                .await
                .is_err()
        );
    }
    assert!(source.inner.fetched.is_empty());
    assert!(source.inner.written.is_empty());
    assert!(
        source
            .add_seen("INBOX", 0, 11, "wrong", 20, || Ok(()))
            .await
            .is_err()
    );
    assert!(
        source
            .add_seen("INBOX", 0, 11, &digest, 21, || Ok(()))
            .await
            .is_err()
    );
    source.inner.mail.internal_date = 21;
    assert!(source.fetch("INBOX", 0, 11).await.is_err());
    source.inner.mail.internal_date = 20;
    source.inner.mail.raw = b"changed".to_vec();
    assert!(source.fetch("INBOX", 0, 11).await.is_err());
    assert!(source.inner.written.is_empty());
    source.inner.mail.raw = b"synthetic".to_vec();
    assert!(source.fetch("INBOX", 0, 11).await.unwrap().is_some());
    source
        .add_seen("INBOX", 0, 11, &digest, 20, || Ok(()))
        .await
        .unwrap();
    assert_eq!(source.inner.written, [11]);
}

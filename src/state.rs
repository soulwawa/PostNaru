use crate::{
    config::{Config, InitialImport, private_write_new},
    error::{
        Error, Result, UNCONFIRMED_MOVE, UNCONFIRMED_TRASH_READ, UNKNOWN_EXCLUSION,
        exclusion_reason,
    },
};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde::Serialize;
use std::{
    collections::{BTreeMap, HashSet},
    fs::{self, File, OpenOptions},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::Path,
};

pub struct State {
    pub db: Connection,
}

fn skip_token(operations: &[String]) -> Option<String> {
    (!operations.is_empty()).then(|| crate::hash(operations.join("\0").as_bytes()))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum InitialCopy {
    New,
    Queued,
    Retry,
    Linking,
    Completed,
    Held,
    Discarded,
    Excluded,
}

#[derive(Default, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct QueueProgress {
    pub completed: usize,
    pub retrying: usize,
    /// Subset of retrying. We can search again, but have no permission to resend.
    #[serde(default)]
    pub unconfirmed: usize,
    /// Subset of held. The operator can request a one-way .eml recovery.
    #[serde(default)]
    pub recoverable_files: usize,
    pub held: usize,
    pub waiting: usize,
    #[serde(default)]
    pub dismissed: usize,
    /// Included in completed. A historic Trash read also uses trash_done, so use the move event.
    #[serde(default)]
    pub completed_moves: usize,
    #[serde(default)]
    pub naver: NaverUpdates,
}

// These are follow-up operations on the same mail, outside the four delivery totals.
#[derive(Default, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct NaverUpdates {
    pub read_pending: usize,
    pub read_check: usize,
    pub move_pending: usize,
    pub move_check: usize,
}

impl NaverUpdates {
    /// These receipts already appear under the excluded messages. Other follow-ups stay visible.
    pub fn outside_exclusions(self, reasons: &BTreeMap<String, usize>) -> Self {
        Self {
            move_check: self
                .move_check
                .saturating_sub(reasons.get(UNCONFIRMED_MOVE).copied().unwrap_or(0)),
            read_check: self
                .read_check
                .saturating_sub(reasons.get(UNCONFIRMED_TRASH_READ).copied().unwrap_or(0)),
            ..self
        }
    }

    pub(crate) fn rows(self) -> impl Iterator<Item = (&'static str, usize)> {
        [
            ("네이버 읽음 반영 대기", self.read_pending),
            ("네이버 휴지통 이동 대기", self.move_pending),
            ("네이버 읽음 반영 확인 필요", self.read_check),
            ("네이버 휴지통 이동 확인 필요", self.move_check),
        ]
        .into_iter()
        .filter(|(_, count)| *count > 0)
    }
}

#[derive(Default)]
pub(crate) struct QueueHistory {
    pub counts: QueueProgress,
    pub trash_done: usize,
    pub files_saved: usize,
    pub reasons: BTreeMap<String, usize>,
}

impl QueueProgress {
    pub(crate) fn retry_label(self) -> &'static str {
        if self.unconfirmed == 0 {
            "자동 재확인"
        } else if self.unconfirmed == self.retrying {
            "도착 확인 중"
        } else {
            "처리 확인 중"
        }
    }
    pub fn total_label(self) -> String {
        let total = self.completed + self.retrying + self.held + self.waiting;
        let label = if self.dismissed > 0 {
            "표시 중"
        } else {
            "전체"
        };
        format!("{label} {total}통")
    }

    /// Older monitor frames may only include reasons recorded in the most recent cycle.
    pub fn exclusion_reasons(self, reasons: &BTreeMap<String, usize>) -> Vec<(&str, usize)> {
        let mut rows: Vec<_> = reasons
            .iter()
            .filter(|(_, n)| **n > 0)
            .map(|(reason, n)| (reason.as_str(), *n))
            .collect();
        let missing = self.held.saturating_sub(reasons.values().sum());
        if missing > 0 {
            if let Some((_, n)) = rows.iter_mut().find(|(s, _)| *s == UNKNOWN_EXCLUSION) {
                *n += missing;
            } else {
                rows.push((UNKNOWN_EXCLUSION, missing));
            }
        }
        rows.sort_unstable_by(|(a, na), (b, nb)| nb.cmp(na).then_with(|| a.cmp(b)));
        rows
    }
}

impl std::fmt::Display for QueueProgress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let sep = if f.alternate() { "\n  " } else { " · " };
        write!(
            f,
            "완료 {}통{sep}{} {}통{sep}자동 처리 제외 {}통{sep}처리 대기 {}통",
            self.completed,
            self.retry_label(),
            self.retrying,
            self.held,
            self.waiting
        )?;
        if self.unconfirmed > 0 {
            write!(
                f,
                "{sep}Gmail 도착 여부만 조회 중인 {}통은 자동으로 다시 보내지 않습니다.",
                self.unconfirmed
            )?;
        }
        for (label, count) in self.naver.rows() {
            write!(f, "{sep}{label} {count}통")?;
        }
        Ok(())
    }
}

#[derive(PartialEq, Eq)]
enum OpenMode {
    ReadOnly,
    Resume,
    RetryActivation,
    PreviewActivation,
}

#[derive(Debug, Clone)]
pub struct Folder {
    pub name: String,
    pub epoch: u32,
    pub next_uid: u32,
    pub activated: i64,
    pub blocked: bool,
}

#[derive(Debug, Clone)]
pub struct Job {
    pub id: i64,
    pub folder: String,
    pub epoch: u32,
    pub uid: u32,
    pub operation: String,
    pub stage: String,
    pub digest: String,
    pub internal_date: Option<i64>,
    pub initial_seen: bool,
    pub gmail_id: Option<String>,
    pub last_seen: bool,
    pub created: i64,
    pub attempts: u32,
}

pub fn lock(dir: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(dir.join("instance.lock"))?;
    file.try_lock().map_err(|_| Error("instance-locked"))?;
    Ok(file)
}

pub fn is_running(dir: &Path) -> Result<bool> {
    let file = match OpenOptions::new()
        .read(true)
        .write(true)
        .open(dir.join("instance.lock"))
    {
        Ok(file) => file,
        // Older stopped backups only contain the DB and identity. A read-only
        // status check must not create the lock file in the backup.
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound
                && dir.join("postnaru.db").is_file()
                && dir.join("identity").is_file() =>
        {
            return Ok(false);
        }
        Err(e) => return Err(e.into()),
    };
    match file.try_lock() {
        Ok(()) => Ok(false),
        Err(std::fs::TryLockError::WouldBlock) => Ok(true),
        Err(_) => Err(Error("lock-check-failed")),
    }
}

pub fn prepare_dir(dir: &Path) -> Result<()> {
    if !dir.exists() {
        fs::create_dir_all(dir)?;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    if fs::symlink_metadata(dir)?.file_type().is_symlink()
        || fs::metadata(dir)?.permissions().mode() & 0o077 != 0
    {
        return Err(Error("state-directory-permissions"));
    }
    Ok(())
}

impl State {
    pub fn create(dir: &Path, config: &Config) -> Result<Self> {
        for entry in fs::read_dir(dir)? {
            if entry?.file_name() != "instance.lock" {
                return Err(Error("state-already-exists"));
            }
        }
        let identity = uuid::Uuid::new_v4().to_string();
        private_write_new(&dir.join("identity"), identity.as_bytes())?;
        private_write_new(&dir.join("postnaru.db"), &[])?;
        let state = Self {
            db: Connection::open(dir.join("postnaru.db"))?,
        };
        state.db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;
            PRAGMA foreign_keys=ON;
            CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
            CREATE TABLE folders(name TEXT PRIMARY KEY, epoch INTEGER NOT NULL,
              next_uid INTEGER NOT NULL, activated INTEGER NOT NULL, blocked INTEGER NOT NULL DEFAULT 0);
            CREATE TABLE copies(id INTEGER PRIMARY KEY, folder TEXT NOT NULL REFERENCES folders(name),
              epoch INTEGER NOT NULL, uid INTEGER NOT NULL, operation TEXT NOT NULL UNIQUE,
              stage TEXT NOT NULL DEFAULT 'pending', digest TEXT NOT NULL DEFAULT '',
              initial_seen INTEGER NOT NULL DEFAULT 0, gmail_id TEXT UNIQUE,
              last_seen INTEGER NOT NULL DEFAULT 0, created INTEGER NOT NULL,
              internal_date INTEGER, attempts INTEGER NOT NULL DEFAULT 0,
              retry_at INTEGER NOT NULL DEFAULT 0, error TEXT, gmail_label TEXT,
              trash_state INTEGER NOT NULL DEFAULT 0,
              UNIQUE(folder,epoch,uid));
            CREATE TABLE events(id INTEGER PRIMARY KEY, copy_id INTEGER NOT NULL REFERENCES copies(id),
              stage TEXT NOT NULL DEFAULT 'pending', created INTEGER NOT NULL, error TEXT,
              action TEXT NOT NULL DEFAULT 'read');
            CREATE INDEX copies_retry ON copies(stage,retry_at);
            CREATE INDEX copies_identity ON copies(digest,internal_date);
            CREATE INDEX events_pending ON events(stage);")?;
        for (k, v) in [
            ("identity", identity.as_str()),
            ("binding", config.binding().as_str()),
            ("schema", "3"),
            ("trash_baseline", "[]"),
            ("active", "0"),
        ] {
            state.set(k, v)?;
        }
        Ok(state)
    }

    pub fn open(dir: &Path, config: &Config, readonly: bool) -> Result<Self> {
        Self::open_checked(
            dir,
            config,
            if readonly {
                OpenMode::ReadOnly
            } else {
                OpenMode::Resume
            },
        )
    }

    pub fn for_activation(dir: &Path, config: &Config) -> Result<Self> {
        if !dir.join("postnaru.db").exists() {
            return Self::create(dir, config);
        }
        Self::open_checked(dir, config, OpenMode::RetryActivation)
    }

    /// A fresh wizard needs no database. A repeated wizard previews against preserved receipts.
    pub(crate) fn setup_history(dir: &Path, config: &Config) -> Result<Option<Self>> {
        if !dir.join("postnaru.db").try_exists()? {
            if dir.join("identity").try_exists()? {
                return Err(Error("state-missing-restore-required"));
            }
            return Ok(None);
        }
        let state = Self::open_checked(dir, config, OpenMode::PreviewActivation)?;
        Ok((state.get("active")?.as_deref() == Some("setup")).then_some(state))
    }

    /// The caller holds the instance lock. Reset preferences without touching delivery receipts.
    pub fn reset_onboarding(dir: &Path, config: &Config) -> Result<()> {
        let mut state = if Self::already_active(dir, config)? {
            Self::open(dir, config, false)?
        } else if dir.join("postnaru.db").try_exists()? {
            // An older reset may already be awaiting confirmation with its preferences intact.
            let state = Self::open_checked(dir, config, OpenMode::RetryActivation)?;
            if state.get("active")?.as_deref() != Some("setup") {
                return Ok(());
            }
            state
        } else {
            return Ok(());
        };
        let tx = state.db.transaction()?;
        Self::cancel_trash_in(&tx)?;
        tx.execute(
            "DELETE FROM meta WHERE key IN ('onboarding_folders','onboarding_import','smart_folders','gmail_label','sync_existing_read','trash_policy')",
            [],
        )?;
        tx.execute("UPDATE meta SET value='setup' WHERE key='active'", [])?;
        tx.commit()?;
        Ok(())
    }

    /// Only a valid active volume may skip the explicit first-start activation.
    pub fn already_active(dir: &Path, config: &Config) -> Result<bool> {
        if !dir.join("postnaru.db").try_exists()? {
            if dir.join("identity").try_exists()? {
                return Err(Error("state-missing-restore-required"));
            }
            return Ok(false);
        }
        match Self::open(dir, config, true) {
            Ok(state) => Ok(state.get("active")?.as_deref() == Some("1")),
            Err(Error("activation-incomplete")) => {
                Self::open_checked(dir, config, OpenMode::PreviewActivation)?;
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }

    pub(crate) fn check_retry_activation(&self) -> Result<()> {
        match self.get("active")?.as_deref() {
            Some("1") => return Err(Error("state-already-exists")),
            Some("setup") => return Ok(()),
            Some("0") => (),
            _ => return Err(Error("state-corrupt")),
        }
        // Only an empty, rolled-back activation may be retried. Preserve older partial states.
        let occupied: bool = self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM folders) OR EXISTS(SELECT 1 FROM copies) OR EXISTS(SELECT 1 FROM events)",
            [], |r| r.get(0),
        )?;
        if occupied {
            return Err(Error("activation-incomplete"));
        }
        Ok(())
    }

    fn open_checked(dir: &Path, config: &Config, mode: OpenMode) -> Result<Self> {
        if !dir.join("identity").is_file() || !dir.join("postnaru.db").is_file() {
            return Err(Error("state-missing-restore-required"));
        }
        let readonly = matches!(mode, OpenMode::ReadOnly | OpenMode::PreviewActivation);
        let flags = if readonly {
            OpenFlags::SQLITE_OPEN_READ_ONLY
        } else {
            OpenFlags::SQLITE_OPEN_READ_WRITE
        };
        let db = Connection::open_with_flags(dir.join("postnaru.db"), flags)?;
        db.busy_timeout(std::time::Duration::from_secs(5))?;
        let state = Self { db };
        if !readonly {
            state
                .db
                .execute_batch("PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON;")?;
        }
        let tx = state.db.unchecked_transaction()?;
        let check: String = state.db.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
        if check != "ok" {
            return Err(Error("state-corrupt"));
        }
        if state.get("identity")?.as_deref()
            != Some(fs::read_to_string(dir.join("identity"))?.as_str())
        {
            return Err(Error("state-identity-mismatch"));
        }
        let saved = state.get("binding")?.ok_or(Error("state-corrupt"))?;
        let schema = state.get("schema")?;
        match schema.as_deref() {
            Some("1") => {
                let label = config
                    .legacy_label(&saved)
                    .ok_or(Error("account-or-label-changed"))?;
                if !readonly {
                    tx.execute("ALTER TABLE copies ADD COLUMN gmail_label TEXT", [])?;
                    tx.execute(
                        "UPDATE copies SET gmail_label=? WHERE stage='in_flight'",
                        [label],
                    )?;
                    state.set("binding", &config.binding())?;
                    state.set("schema", "2")?;
                }
            }
            Some("2" | "3") if saved == config.binding() => (),
            Some("2" | "3") => return Err(Error("account-or-transport-changed")),
            _ => return Err(Error("state-corrupt")),
        }
        if !readonly && schema.as_deref() != Some("3") {
            tx.execute_batch(
                "ALTER TABLE copies ADD COLUMN trash_state INTEGER NOT NULL DEFAULT 0;
                              ALTER TABLE events ADD COLUMN action TEXT NOT NULL DEFAULT 'read'",
            )?;
            state.set("schema", "3")?;
        }
        if !readonly && state.get("trash_baseline")?.is_none() {
            // Older installations did not retain the Trash snapshot for unbound deliveries.
            tx.execute("UPDATE copies SET trash_state=1 WHERE gmail_id IS NULL AND stage IN ('in_flight','marker_only','retry_requested')", [])?;
            state.set("trash_baseline", "[]")?;
        }
        if matches!(
            mode,
            OpenMode::RetryActivation | OpenMode::PreviewActivation
        ) {
            state.check_retry_activation()?;
        } else {
            match state.get("active")?.as_deref() {
                Some("1") => (),
                Some("setup") if readonly => (),
                Some("setup") => return Err(Error("onboarding-confirmation-required")),
                _ => return Err(Error("activation-incomplete")),
            }
        }
        tx.commit()?;
        Ok(state)
    }

    pub fn get(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .db
            .query_row("SELECT value FROM meta WHERE key=?", [key], |r| r.get(0))
            .optional()?)
    }
    pub fn set(&self, key: &str, value: &str) -> Result<()> {
        self.db.execute(
            "INSERT INTO meta VALUES(?,?) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            [key, value],
        )?;
        Ok(())
    }
    pub fn copy_label(&self, config: &Config) -> Result<String> {
        let label = if self.get("active")?.as_deref() == Some("setup") {
            config.copy_label().unwrap_or("").into()
        } else if let Some(saved) = self.get("gmail_label")? {
            saved
        } else {
            // Older active installations may still need to migrate their original label.
            match std::env::var("GMAIL_LABEL") {
                Ok(legacy) => legacy,
                Err(std::env::VarError::NotPresent) => config.copy_label().unwrap_or("").into(),
                Err(std::env::VarError::NotUnicode(_)) => return Err(Error("gmail-label-invalid")),
            }
        };
        config.validate_label(&label)?;
        Ok(label)
    }
    pub fn set_copy_label(&self, config: &Config, label: &str) -> Result<()> {
        config.validate_label(label)?;
        self.set("gmail_label", label)
    }
    /// Only installations activated before the CLI stored the choice can migrate this old variable.
    pub fn migrate_copy_label(&self, config: &Config) -> Result<()> {
        if self.get("gmail_label")?.is_none() {
            self.set("gmail_label", &self.copy_label(config)?)?;
        }
        Ok(())
    }
    pub(crate) fn initial_copy(
        &self,
        folder: &str,
        epoch: u32,
        uid: u32,
        received: i64,
        include_unconfirmed: bool,
    ) -> Result<InitialCopy> {
        let mut query = self.db.prepare_cached(
            "SELECT CASE WHEN stage='held' AND error='existing-mail-in-spam-or-trash' THEN 'discarded' ELSE stage END,
                    gmail_id IS NULL AND digest<>'' AND internal_date IS ?4
                    AND NOT EXISTS(SELECT 1 FROM meta WHERE key='recovery-file:'||copies.operation)
             FROM copies WHERE folder=?1 AND epoch=?2 AND uid=?3",
        )?;
        let entry = query
            .query_row(params![folder, epoch, uid, received], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?))
            })
            .optional()?;
        Ok(
            match entry
                .as_ref()
                .map(|(stage, same_source)| (stage.as_str(), *same_source))
            {
                None => InitialCopy::New,
                Some(("pending" | "prepared", _)) => InitialCopy::Queued,
                Some(("linking" | "label_pending", _)) => InitialCopy::Linking,
                Some(("done" | "gone" | "trash_done" | "file_saved", _)) => InitialCopy::Completed,
                Some(("trash_pending", _)) => InitialCopy::Held,
                Some(("held", _)) => InitialCopy::Held,
                Some(("discarded", _)) => InitialCopy::Discarded,
                Some(("in_flight" | "marker_only" | "retry_requested", true))
                    if include_unconfirmed =>
                {
                    InitialCopy::Retry
                }
                _ => InitialCopy::Excluded,
            },
        )
    }

    pub(crate) fn pending_count(&self, folder: Option<&str>) -> Result<usize> {
        Ok(self.db.query_row(
            "SELECT count(*) FROM copies WHERE stage IN ('pending','prepared') AND (?1 IS NULL OR folder=?1)",
            [folder],
            |row| row.get::<_, i64>(0),
        )? as usize)
    }

    pub(crate) fn linking_count(&self, folder: &str) -> Result<usize> {
        Ok(self
            .db
            .prepare_cached("SELECT count(*) FROM copies WHERE folder=? AND stage IN ('linking','label_pending')")?
            .query_row([folder], |r| r.get::<_, i64>(0))? as usize)
    }

    pub fn queue_progress(&self, folders: &[String]) -> Result<QueueProgress> {
        self.queue_progress_with_reasons(folders)
            .map(|(counts, _)| counts)
    }

    pub fn queue_progress_with_reasons(
        &self,
        folders: &[String],
    ) -> Result<(QueueProgress, BTreeMap<String, usize>)> {
        let history = self.queue_history(folders)?;
        Ok((history.counts, history.reasons))
    }

    pub(crate) fn queue_history(&self, folders: &[String]) -> Result<QueueHistory> {
        let scope = serde_json::to_string(folders).map_err(|_| Error("state-corrupt"))?;
        // Older databases only had ordinary read events. Never infer a move from equal totals.
        let action = if self.get("schema")?.as_deref() == Some("3") {
            "e.action"
        } else {
            "'read'"
        };
        let mut stmt = self.db.prepare_cached(&format!(
            "WITH trash_receipts AS (
                SELECT e.copy_id, CASE WHEN count(DISTINCT ({action}='trash-move'))=1
                    THEN min({action}='trash-move') END AS moving
                FROM events e WHERE e.stage='uncertain' AND {action} IN ('trash-move','trash-read','trash-if-read')
                GROUP BY e.copy_id),
                moved AS (SELECT DISTINCT e.copy_id FROM events e WHERE e.stage='done' AND {action}='trash-move')
             SELECT CASE WHEN c.stage='held' AND c.error='existing-mail-in-spam-or-trash'
                    AND EXISTS(SELECT 1 FROM meta WHERE key='dismissed-skip:'||c.operation)
                    THEN 'dismissed' WHEN c.stage='trash_done' AND m.copy_id IS NOT NULL THEN 'moved' ELSE c.stage END,
                    c.error IS NOT NULL, CASE WHEN c.stage='held' THEN c.error END, t.moving, count(*)
             FROM copies c LEFT JOIN trash_receipts t ON t.copy_id=c.id AND c.stage='held' AND c.error='trash-write-uncertain'
             LEFT JOIN moved m ON m.copy_id=c.id AND c.stage='trash_done'
             WHERE c.folder IN (SELECT value FROM json_each(?)) GROUP BY 1,2,3,4"
        ))?;
        let mut rows = stmt.query([&scope])?;
        let mut history = QueueHistory::default();
        let counts = &mut history.counts;
        while let Some(row) = rows.next()? {
            let n = row.get::<_, i64>(4)? as usize;
            match row.get::<_, String>(0)?.as_str() {
                "dismissed" => counts.dismissed += n,
                "done" | "gone" => counts.completed += n,
                "file_saved" => {
                    counts.completed += n;
                    history.files_saved += n;
                }
                stage @ ("trash_done" | "moved") => {
                    counts.completed += n;
                    history.trash_done += n;
                    if stage == "moved" {
                        counts.completed_moves += n;
                    }
                }
                "held" => {
                    counts.held += n;
                    let code = row.get::<_, Option<String>>(2)?;
                    if code.as_deref().is_some_and(crate::recovery::file_candidate) {
                        counts.recoverable_files += n;
                    }
                    let reason = match row.get::<_, Option<bool>>(3)? {
                        Some(true) => UNCONFIRMED_MOVE,
                        Some(false) => UNCONFIRMED_TRASH_READ,
                        None => exclusion_reason(code.as_deref()),
                    };
                    *history.reasons.entry(reason.to_owned()).or_default() += n;
                }
                "in_flight" | "marker_only" => {
                    counts.unconfirmed += n;
                    counts.retrying += n;
                }
                "retry_requested" | "label_pending" => counts.retrying += n,
                "pending" | "prepared" | "linking" | "trash_pending" if row.get(1)? => {
                    counts.retrying += n
                }
                "pending" | "prepared" | "linking" | "trash_pending" => counts.waiting += n,
                _ => return Err(Error("state-corrupt")),
            }
        }
        let mut events = self.db.prepare_cached(&format!(
            "SELECT {action}='trash-move' AS moving, e.stage='pending', count(DISTINCT e.copy_id)
             FROM events e JOIN copies c ON c.id=e.copy_id
             WHERE c.folder IN (SELECT value FROM json_each(?))
               AND e.stage IN ('pending','in_flight','held','uncertain')
             GROUP BY 1,2"
        ))?;
        let mut rows = events.query([&scope])?;
        while let Some(row) = rows.next()? {
            let counter = match (row.get::<_, bool>(0)?, row.get::<_, bool>(1)?) {
                (false, true) => &mut counts.naver.read_pending,
                (false, false) => &mut counts.naver.read_check,
                (true, true) => &mut counts.naver.move_pending,
                (true, false) => &mut counts.naver.move_check,
            };
            *counter = row.get::<_, i64>(2)? as usize;
        }
        Ok(history)
    }

    fn visible_gmail_skips(&self, folders: &[String]) -> Result<Vec<String>> {
        let scope = serde_json::to_string(folders).map_err(|_| Error("state-corrupt"))?;
        let mut stmt = self.db.prepare_cached(
            "SELECT operation FROM copies WHERE stage='held' AND error='existing-mail-in-spam-or-trash'
             AND folder IN (SELECT value FROM json_each(?))
             AND NOT EXISTS(SELECT 1 FROM meta WHERE key='dismissed-skip:'||operation)
             ORDER BY operation")?;
        Ok(stmt
            .query_map([scope], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn skip_notice_token(&self, folders: &[String]) -> Result<Option<String>> {
        Ok(skip_token(&self.visible_gmail_skips(folders)?))
    }

    pub(crate) fn skip_notice_job(
        &self,
        folders: &[String],
        shown: &str,
        index: usize,
    ) -> Result<Option<Job>> {
        let tx = self.db.unchecked_transaction()?;
        let operations = self.visible_gmail_skips(folders)?;
        let job = match operations.get(index) {
            Some(operation) if skip_token(&operations).as_deref() == Some(shown) => {
                self.query_jobs("WHERE operation=?", [operation])?.pop()
            }
            _ => None,
        };
        tx.commit()?;
        Ok(job)
    }

    /// A stale screen cannot acknowledge messages that arrived after it was displayed.
    pub fn dismiss_gmail_skips(&self, folders: &[String], shown: &str) -> Result<Option<usize>> {
        let tx = self.db.unchecked_transaction()?;
        let operations = self.visible_gmail_skips(folders)?;
        if skip_token(&operations).as_deref() != Some(shown) {
            return Ok(None);
        }
        for operation in &operations {
            self.set(&format!("dismissed-skip:{operation}"), "1")?;
        }
        tx.commit()?;
        Ok(Some(operations.len()))
    }

    pub(crate) fn request_copy_retry(&self, folder: &str, epoch: u32, uid: u32) -> Result<()> {
        let changed = self.db.prepare_cached(
            "UPDATE copies SET stage='retry_requested',retry_at=0 WHERE folder=? AND epoch=? AND uid=? AND stage IN ('in_flight','marker_only')"
        )?.execute(params![folder, epoch, uid])?;
        if changed != 1 {
            return Err(Error("initial-preview-changed"));
        }
        Ok(())
    }
    pub(crate) fn save_folder_selection(&self, names: &[String]) -> Result<()> {
        let names = serde_json::to_string(names).map_err(|_| Error("state-corrupt"))?;
        self.set("onboarding_folders", &names)
    }
    pub(crate) fn saved_import(&self) -> Result<Option<InitialImport>> {
        self.get("onboarding_import")?
            .map(|s| serde_json::from_str(&s).map_err(|_| Error("state-corrupt")))
            .transpose()
    }
    pub(crate) fn start_folder(
        &self,
        name: &str,
        epoch: u32,
        next_uid: u32,
        now: i64,
        resume_cursor: bool,
    ) -> Result<()> {
        if let Some(folder) = self.folder(name)? {
            if folder.blocked || folder.epoch != epoch {
                return Err(Error("uidvalidity-changed"));
            }
            self.observe_uidnext(&folder, next_uid)?;
            if resume_cursor {
                return Ok(());
            }
            self.db.execute(
                "UPDATE folders SET next_uid=?, activated=? WHERE name=?",
                params![next_uid, now, name],
            )?;
            Ok(())
        } else {
            self.add_folder(name, epoch, next_uid, now)
        }
    }
    pub fn add_folder(&self, name: &str, epoch: u32, next_uid: u32, activated: i64) -> Result<()> {
        self.db.execute(
            "INSERT INTO folders(name,epoch,next_uid,activated) VALUES(?,?,?,?)",
            params![name, epoch, next_uid, activated],
        )?;
        Ok(())
    }
    /// Interactive installations use only the folders whose boundaries the user approved.
    /// Older volumes and noninteractive activations retain their configuration-based scope.
    pub fn confirmed_folders(&self) -> Result<Option<Vec<String>>> {
        if let Some(json) = self.get("onboarding_folders")? {
            let names: Vec<String> =
                serde_json::from_str(&json).map_err(|_| Error("state-corrupt"))?;
            if names.is_empty() {
                return Err(Error("state-corrupt"));
            }
            return Ok(Some(names));
        }
        if self.get("onboarding_import")?.is_none() {
            return Ok(None);
        }
        let mut stmt = self.db.prepare("SELECT name FROM folders ORDER BY rowid")?;
        let names = stmt
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<String>>>()?;
        if names.is_empty() {
            return Err(Error("state-corrupt"));
        }
        Ok(Some(names))
    }
    pub fn folder(&self, name: &str) -> Result<Option<Folder>> {
        Ok(self
            .db
            .query_row(
                "SELECT name,epoch,next_uid,activated,blocked FROM folders WHERE name=?",
                [name],
                |r| {
                    Ok(Folder {
                        name: r.get(0)?,
                        epoch: r.get(1)?,
                        next_uid: r.get(2)?,
                        activated: r.get(3)?,
                        blocked: r.get(4)?,
                    })
                },
            )
            .optional()?)
    }
    pub fn observe_uidnext(&self, folder: &Folder, next_uid: u32) -> Result<()> {
        let key = format!("uidnext-high-water:{}", folder.name);
        let previous = self
            .get(&key)?
            .map(|s| s.parse::<u32>().map_err(|_| Error("state-corrupt")))
            .transpose()?
            .unwrap_or(folder.next_uid)
            .max(folder.next_uid);
        if next_uid < previous {
            return Err(Error("uidnext-regressed"));
        }
        // The discovery cursor can lag behind this value when the mailbox has a backlog.
        self.set(&key, &next_uid.to_string())
    }
    pub fn enqueue(
        &mut self,
        folder: &Folder,
        uids: &[u32],
        next_uid: u32,
        now: i64,
    ) -> Result<()> {
        let guard = format!("uidnext-trash-overlap:{}", folder.name);
        let ceiling = self
            .get(&guard)?
            .map(|s| s.parse::<u32>().map_err(|_| Error("state-corrupt")))
            .transpose()?
            .unwrap_or(0);
        let tx = self.db.transaction()?;
        crate::uidnext::check_reuse(&tx, folder, uids, ceiling)?;
        for uid in uids {
            tx.execute("INSERT OR IGNORE INTO copies(folder,epoch,uid,operation,created) VALUES(?,?,?,?,?)",
                params![folder.name, folder.epoch, uid, uuid::Uuid::new_v4().to_string(), now])?;
        }
        tx.execute(
            "UPDATE folders SET next_uid=? WHERE name=?",
            params![next_uid, folder.name],
        )?;
        if ceiling > 0 && next_uid >= ceiling {
            tx.execute("DELETE FROM meta WHERE key=?", [guard])?;
        }
        tx.commit()?;
        Ok(())
    }
    pub fn enqueue_initial(
        &self,
        folder: &str,
        epoch: u32,
        uid: u32,
        received: i64,
        now: i64,
    ) -> Result<bool> {
        let inserted = self.db.prepare_cached(
            "INSERT INTO copies(folder,epoch,uid,operation,created,internal_date) VALUES(?,?,?,?,?,?) ON CONFLICT(folder,epoch,uid) DO NOTHING"
        )?.execute(params![folder, epoch, uid, uuid::Uuid::new_v4().to_string(), now, received])?;
        // Older volumes identify historical mail by its date. Record only exceptions,
        // keyed by the immutable operation (a discarded queue row can reuse its UID).
        if received > now {
            self.db.execute(
                "INSERT OR IGNORE INTO meta(key,value)
                 SELECT 'initial-ahead:'||operation,'1' FROM copies
                 WHERE folder=? AND epoch=? AND uid=? AND internal_date=?
                 AND stage IN ('pending','in_flight','marker_only')",
                params![folder, epoch, uid, received],
            )?;
        }
        Ok(inserted == 1)
    }
    pub(crate) fn is_initial(&self, job: &Job, activated: i64) -> Result<bool> {
        let Some(date) = job.internal_date else {
            return Ok(false);
        };
        Ok(date <= activated
            || self
                .get(&format!("initial-ahead:{}", job.operation))?
                .as_deref()
                == Some("1"))
    }
    pub fn jobs(&self, condition: &str, now: i64) -> Result<Vec<Job>> {
        self.query_jobs(
            &format!("WHERE ({condition}) AND retry_at<=? ORDER BY id"),
            [now],
        )
    }
    pub fn due_copies(&self, folders: &HashSet<&str>, now: i64, limit: usize) -> Result<Vec<Job>> {
        let mut jobs = self.jobs("stage IN ('in_flight','marker_only')", now)?;
        for folder in folders {
            jobs.extend(self.query_jobs(
                "WHERE folder=? AND retry_at<=? AND stage IN ('pending','prepared','retry_requested','linking','label_pending')
                 ORDER BY (stage<>'label_pending'), (attempts>0), (stage IN ('pending','retry_requested') AND internal_date IS NOT NULL),id LIMIT ?",
                params![folder, now, i64::try_from(limit).unwrap_or(i64::MAX)],
            )?);
        }
        jobs.sort_by_key(|j| {
            (
                j.stage != "label_pending",
                j.attempts > 0,
                matches!(j.stage.as_str(), "pending" | "retry_requested")
                    && j.internal_date.is_some(),
                j.id,
            )
        });
        Ok(jobs)
    }
    fn query_jobs(&self, clause: &str, params: impl rusqlite::Params) -> Result<Vec<Job>> {
        let mut stmt = self.db.prepare_cached(&format!("SELECT id,folder,epoch,uid,operation,stage,digest,initial_seen,gmail_id,last_seen,created,attempts,internal_date FROM copies {clause}"))?;
        Ok(stmt
            .query_map(params, |r| {
                Ok(Job {
                    id: r.get(0)?,
                    folder: r.get(1)?,
                    epoch: r.get(2)?,
                    uid: r.get(3)?,
                    operation: r.get(4)?,
                    stage: r.get(5)?,
                    digest: r.get(6)?,
                    initial_seen: r.get(7)?,
                    gmail_id: r.get(8)?,
                    last_seen: r.get(9)?,
                    created: r.get(10)?,
                    attempts: r.get(11)?,
                    internal_date: r.get(12)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?)
    }
    pub fn stage(&self, id: i64, stage: &str, error: Option<&str>) -> Result<()> {
        self.db.execute(
            "UPDATE copies SET stage=?,error=? WHERE id=?",
            params![stage, error, id],
        )?;
        Ok(())
    }
    pub fn retry(&self, job: &Job, error: Error, now: i64) -> Result<()> {
        self.db.execute(
            "UPDATE copies SET attempts=attempts+1,retry_at=?,error=? WHERE id=?",
            params![now + error.delay(job.attempts), error.0, job.id],
        )?;
        Ok(())
    }
    /// Wake scheduled work without changing the outcome or consent of any operation.
    pub(crate) fn wake_retries(&self, folders: &[String]) -> Result<()> {
        let scope = serde_json::to_string(folders).map_err(|_| Error("state-corrupt"))?;
        self.db.execute(
            "UPDATE copies SET retry_at=0 WHERE folder IN (SELECT value FROM json_each(?))
             AND retry_at>0 AND error IS NOT NULL AND error<>'rate-limit'
             AND stage IN ('prepared','pending','retry_requested','linking','label_pending',
                           'in_flight','marker_only','done','trash_pending')",
            [scope],
        )?;
        Ok(())
    }
    pub(crate) fn retry_event(
        &self,
        event_id: i64,
        job: &Job,
        error: Error,
        now: i64,
    ) -> Result<()> {
        let tx = self.db.unchecked_transaction()?;
        tx.execute(
            "UPDATE events SET error=? WHERE id=? AND stage='pending'",
            params![error.0, event_id],
        )?;
        self.retry(job, error, now)?;
        tx.commit()?;
        Ok(())
    }
    pub fn finish_copy(&self, job: &Job, gmail_id: &str) -> Result<()> {
        self.finish_observed_copy(job, gmail_id, false)
    }
    pub(crate) fn finish_observed_copy(
        &self,
        job: &Job,
        gmail_id: &str,
        in_trash: bool,
    ) -> Result<()> {
        // An explicitly saved .eml is a one-way archive. Never enqueue a
        // read or trash action against its Naver source.
        self.db.execute("UPDATE copies SET stage=CASE WHEN EXISTS(SELECT 1 FROM meta WHERE key='recovery-file:'||copies.operation)
            THEN 'file_saved' ELSE 'done' END,gmail_id=?1,last_seen=initial_seen,retry_at=0,error=NULL,
            trash_state=CASE WHEN gmail_id IS NOT NULL THEN trash_state WHEN NOT ?3 THEN 0
            ELSE max(trash_state, EXISTS(SELECT 1 FROM json_each((SELECT value FROM meta WHERE key='trash_baseline')) WHERE value=?1)) END
            WHERE id=?2", params![gmail_id,job.id,in_trash])?;
        Ok(())
    }
    pub(crate) fn job_label(&self, id: i64) -> Result<Option<String>> {
        Ok(self
            .db
            .query_row("SELECT gmail_label FROM copies WHERE id=?", [id], |row| {
                row.get(0)
            })?)
    }
    pub(crate) fn sync_existing_read(&self) -> Result<bool> {
        Ok(self.get("sync_existing_read")?.as_deref() == Some("1"))
    }
    pub(crate) fn reserve_destination(
        &self,
        id: i64,
        gmail_id: &str,
        baseline_seen: bool,
        label: Option<&str>,
        stage: &'static str,
    ) -> Result<()> {
        // Commit the stable destination and its read baseline before the first label write.
        let changed = self.db.execute(
            "UPDATE copies SET stage=?5,gmail_id=?2,last_seen=?3,gmail_label=?4,retry_at=0,error=NULL,trash_state=0
             WHERE id=?1 AND gmail_id IS NULL AND NOT EXISTS (SELECT 1 FROM copies WHERE gmail_id=?2)",
            params![id, gmail_id, baseline_seen, label, stage],
        )?;
        if changed != 1 {
            return Err(Error("existing-already-linked"));
        }
        Ok(())
    }
    pub(crate) fn finish_link(&self, id: i64, gmail_id: &str) -> Result<()> {
        let changed = self.db.execute(
            "UPDATE copies SET stage='done',retry_at=0,error=NULL WHERE id=? AND stage='linking' AND gmail_id=?",
            params![id, gmail_id],
        )?;
        if changed != 1 {
            return Err(Error("state-corrupt"));
        }
        Ok(())
    }
    pub(crate) fn observe(
        tx: &rusqlite::Transaction<'_>,
        job: &Job,
        mail: &crate::gmail::Message,
        policy: crate::trash::Policy,
        now: i64,
    ) -> Result<()> {
        if !mail.discarded() && !job.last_seen && mail.seen {
            tx.execute(
                "INSERT INTO events(copy_id,created) VALUES(?,?)",
                params![job.id, now],
            )?;
        }
        if !mail.seen || mail.discarded() {
            tx.execute("UPDATE events SET stage='skipped',error=NULL WHERE copy_id=? AND action='read' AND stage='pending'", [job.id])?;
        }
        if mail.trash && policy.applies(mail.seen) {
            // Remember an existing or previously handled visit. A move back out re-arms the next visit.
            let armed = tx.execute(
                "UPDATE copies SET trash_state=1 WHERE id=? AND trash_state=0",
                [job.id],
            )?;
            if armed == 1 {
                tx.execute(
                    "INSERT INTO events(copy_id,created,action) VALUES(?,?,?)",
                    params![job.id, now, policy.key()],
                )?;
            }
        } else if !mail.trash && policy != crate::trash::Policy::Keep {
            tx.execute(
                "UPDATE copies SET trash_state=0 WHERE id=? AND trash_state<>0",
                [job.id],
            )?;
            tx.execute("UPDATE events SET stage='skipped',error=NULL WHERE copy_id=? AND action<>'read' AND stage='pending'", [job.id])?;
        }
        // The poll was due. Keep the backoff level if an unsent Naver action still needs a retry.
        tx.execute("UPDATE copies SET last_seen=?2,retry_at=0,error=NULL,
            attempts=CASE WHEN attempts>0 AND EXISTS(SELECT 1 FROM events WHERE copy_id=?1 AND stage='pending' AND error IS NOT NULL)
            THEN attempts ELSE 0 END WHERE id=?1
            AND (last_seen<>?2 OR retry_at<>0 OR error IS NOT NULL OR attempts>0)", params![job.id, mail.seen])?;
        Ok(())
    }
    pub fn recover_events(&self) -> Result<()> {
        let tx = self.db.unchecked_transaction()?;
        // A read triggered by Trash may belong to a live link or to a one-off
        // historical import. Only the former may resume tracking after review.
        tx.execute(
            "INSERT OR IGNORE INTO meta(key,value) SELECT 'read-link:'||operation,'1'
            FROM copies WHERE stage='done' AND id IN (SELECT copy_id FROM events
                WHERE stage='in_flight' AND action IN ('trash-read','trash-if-read'))",
            [],
        )?;
        self.db.execute("UPDATE events SET stage='skipped' WHERE action='read' AND stage='held' AND error='source-missing'", [])?;
        self.db.execute("UPDATE events SET stage='uncertain',error=CASE WHEN action='read' THEN 'read-write-outcome-unknown' ELSE 'trash-write-uncertain' END WHERE stage='in_flight'", [])?;
        self.db.execute("UPDATE copies SET stage='held',error='trash-write-uncertain' WHERE stage IN ('done','trash_pending') AND id IN (SELECT copy_id FROM events WHERE stage='uncertain' AND action<>'read')", [])?;
        tx.commit()?;
        Ok(())
    }
    pub(crate) fn confirm_read(&self, job: &Job) -> Result<()> {
        let tx = self.db.unchecked_transaction()?;
        let trash_reads = tx.execute(
            "UPDATE events SET stage='done',error=NULL WHERE copy_id=? AND stage='uncertain'
             AND action IN ('trash-read','trash-if-read')",
            [job.id],
        )?;
        tx.execute("UPDATE events SET stage='done',error=NULL WHERE copy_id=? AND stage='uncertain' AND action='read'", [job.id])?;
        if trash_reads > 0 {
            let linked = tx.execute(
                "DELETE FROM meta WHERE key=?",
                [format!("read-link:{}", job.operation)],
            )? == 1;
            tx.execute("UPDATE copies SET stage=?1,error=NULL,retry_at=0,attempts=0
                        WHERE id=?2 AND stage='held' AND error='trash-write-uncertain'
                        AND NOT EXISTS (SELECT 1 FROM events WHERE copy_id=?2 AND stage='uncertain')",
                        params![if linked { "done" } else { "trash_done" }, job.id])?;
        }
        tx.commit()?;
        Ok(())
    }
    fn cancel_trash_in(db: &Connection) -> Result<()> {
        db.execute("UPDATE copies SET stage='held',error='trash-no-longer-eligible' WHERE stage='trash_pending' AND id IN (SELECT copy_id FROM events WHERE action<>'read' AND stage='pending')", [])?;
        db.execute(
            "UPDATE events SET stage='skipped' WHERE action<>'read' AND stage='pending'",
            [],
        )?;
        Ok(())
    }
    pub(crate) fn cancel_pending_trash(&self) -> Result<()> {
        Self::cancel_trash_in(&self.db)
    }
    pub fn status(&self, running: bool) -> Result<Status> {
        let mut stages = self
            .db
            .prepare("SELECT stage,count(*) FROM copies GROUP BY stage")?;
        let copies = stages
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let mut issues = self.db.prepare(
            "SELECT id,stage,error FROM copies WHERE error IS NOT NULL ORDER BY id LIMIT 100",
        )?;
        let issues = issues
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let mut events = self
            .db
            .prepare("SELECT stage,count(*) FROM events GROUP BY stage")?;
        let events = events
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(Status {
            running,
            onboarding_required: self.get("active")?.as_deref() == Some("setup"),
            last_cycle: self.get("last_cycle")?,
            last_success: self.get("last_success")?,
            last_error: self.get("last_error")?,
            copies,
            events,
            issues,
            blocked_folders: self.db.query_row(
                "SELECT count(*) FROM folders WHERE blocked=1",
                [],
                |r| r.get(0),
            )?,
        })
    }
}

#[derive(Serialize)]
pub struct Status {
    pub onboarding_required: bool,
    pub running: bool,
    pub last_cycle: Option<String>,
    pub last_success: Option<String>,
    pub last_error: Option<String>,
    pub copies: Vec<(String, i64)>,
    pub events: Vec<(String, i64)>,
    pub issues: Vec<(i64, String, String)>,
    pub blocked_folders: i64,
}

use crate::{
    config::{Config, GmailTransport, InitialImport, SMART_FOLDERS, mailbox_name},
    error::{Error, Result},
    gmail::{Destination, marked, matches_original, owned},
    hash,
    source::{Snapshot, Source},
    state::{InitialCopy, Job, State},
};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use std::{
    cmp::Reverse,
    collections::{BTreeSet, BinaryHeap, HashSet},
};

#[derive(Default, Serialize)]
pub struct Report {
    pub copied: usize,
    pub linked: usize,
    pub recovered: usize,
    pub read_events: usize,
    #[serde(skip_serializing_if = "is_zero")]
    pub moved_to_trash: usize,
    pub held: usize,
    #[serde(skip)]
    pub held_in_spam_or_trash: usize,
    #[serde(skip)]
    pub incomplete_checks: usize,
    #[serde(skip)]
    pub pending_checks: usize,
    pub problems: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_error: Option<&'static str>,
}
fn is_zero(n: &usize) -> bool {
    *n == 0
}

impl Report {
    pub(crate) fn mail_actions(&self) -> Vec<String> {
        [
            ("Gmail에 새로 가져옴", self.copied),
            ("기존 Gmail 메일과 연결", self.linked),
            ("이전에 보낸 메일의 Gmail 도착 확인", self.recovered),
            ("네이버에 읽음 반영", self.read_events),
            ("네이버 휴지통으로 이동", self.moved_to_trash),
        ]
        .into_iter()
        .filter(|(_, n)| *n > 0)
        .map(|(action, n)| format!("{action} {n}통"))
        .collect()
    }
}

impl std::fmt::Display for Report {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut actions = self.mail_actions();
        if self.held > 0 {
            actions.push(format!("자동 처리에서 {}통 제외", self.held));
        }
        if actions.is_empty() {
            write!(f, "이번 처리 · 새로 처리한 메일이 없습니다.")?;
        } else {
            write!(f, "이번 처리 · {}", actions.join(" · "))?;
        }
        if self.held_in_spam_or_trash > 0 {
            write!(
                f,
                "\n  제외 사유 · Gmail 스팸함 또는 휴지통에서 같은 메일 ID 발견 {}통 · 자동 재시도 없음",
                self.held_in_spam_or_trash
            )?;
        }
        if self.incomplete_checks > 0 {
            write!(
                f,
                "\n  이번에 마치지 못한 확인 {}건",
                self.incomplete_checks
            )?;
        }
        if self.pending_checks > 0 {
            write!(
                f,
                "\n동기화 기록에 남은 확인 항목 {}건 (이전 기록 포함)",
                self.pending_checks
            )?;
        }
        Ok(())
    }
}

pub async fn check_identity<D: Destination>(dest: &mut D, config: &Config) -> Result<()> {
    if !dest
        .identity()
        .await
        .map_err(|e| e.timeout_at("gmail-account-check-timeout"))?
        .eq_ignore_ascii_case(&config.gmail_account)
    {
        return Err(Error("gmail-account-mismatch"));
    }
    Ok(())
}

pub async fn add_folder<S: Source>(
    state: &State,
    source: &mut S,
    name: &str,
    now: i64,
) -> Result<()> {
    let mut selected = state.confirmed_folders()?;
    if state.folder(name)?.is_some()
        && selected
            .as_ref()
            .is_none_or(|names| names.iter().any(|n| n == name))
    {
        return Err(Error("folder-already-active"));
    }
    let snapshot = source.snapshot(name).await?;
    let tx = state.db.unchecked_transaction()?;
    state.start_folder(name, snapshot.epoch, snapshot.next_uid, now)?;
    if let Some(ref mut names) = selected {
        names.push(name.to_owned());
        state.save_folder_selection(names)?;
    }
    tx.commit()?;
    Ok(())
}

pub async fn selected_folders<S: Source>(source: &mut S, config: &Config) -> Result<Vec<String>> {
    let mut names = config.folders.clone();
    if config.smart_folders {
        for name in source.smart_folders().await? {
            if !names.contains(&name) {
                names.push(name);
            }
        }
    }
    Ok(names)
}

/// Configured folders plus smart mailboxes already tracked on older installations.
pub(crate) fn known_folders(state: &State, config: &Config) -> Result<Vec<String>> {
    let mut names = config.folders.clone();
    if config.smart_folders {
        for name in SMART_FOLDERS.map(mailbox_name) {
            if !names.contains(&name) && state.folder(&name)?.is_some() {
                names.push(name);
            }
        }
    }
    Ok(names)
}

pub struct FolderPreview {
    pub name: String,
    pub snapshot: Snapshot,
    pub unread: usize,
    /// Matches the chosen range before excluding retained delivery history.
    pub in_range: usize,
    pub selected: usize,
    pub completed: usize,
    pub held: usize,
    pub discarded: usize,
    /// Reserved Gmail links outside the newly chosen range still finish in selected folders.
    pub continuing_outside: usize,
    pub linking: usize,
    pub(crate) retry_uids: BTreeSet<u32>,
    observed_next: u32,
}

impl FolderPreview {
    fn count(&mut self, uid: u32, choice: InitialCopy) -> Result<()> {
        self.in_range += 1;
        match choice {
            InitialCopy::New => self.selected += 1,
            InitialCopy::Retry => {
                self.selected += 1;
                self.retry_uids.insert(uid);
            }
            InitialCopy::Linking => {
                self.continuing_outside = self
                    .continuing_outside
                    .checked_sub(1)
                    .ok_or(Error("invalid-source-uids"))?;
            }
            InitialCopy::Completed => self.completed += 1,
            InitialCopy::Held => self.held += 1,
            InitialCopy::Discarded => {
                self.held += 1;
                self.discarded += 1;
            }
            InitialCopy::Excluded => (),
        }
        Ok(())
    }
}

pub(crate) async fn boundaries<S: Source>(
    source: &mut S,
    config: &Config,
    history: Option<&State>,
) -> Result<Vec<FolderPreview>> {
    let mut rows = Vec::new();
    for name in selected_folders(source, config).await? {
        let snapshot = source.snapshot(&name).await?;
        let linking = history.map_or(Ok(0), |state| state.linking_count(&name))?;
        rows.push(FolderPreview {
            name,
            snapshot,
            unread: 0,
            in_range: 0,
            selected: linking,
            linking,
            continuing_outside: linking,
            completed: 0,
            held: 0,
            discarded: 0,
            retry_uids: BTreeSet::new(),
            observed_next: snapshot.next_uid,
        });
    }
    Ok(rows)
}

async fn scan_initial<S: Source>(
    source: &mut S,
    rows: &mut [FolderPreview],
    mode: InitialImport,
    now: i64,
    mut queue: impl FnMut(&FolderPreview, u32, i64) -> Result<InitialCopy>,
) -> Result<()> {
    let mut latest = BinaryHeap::new();
    for (index, row) in rows.iter_mut().enumerate() {
        let boundary = row.snapshot;
        if boundary.exists == 0 || boundary.next_uid <= 1 {
            continue;
        }
        let name = row.name.clone();
        row.observed_next = source
            .history(&name, boundary, |uid, received, seen| {
                if uid == 0 || uid >= boundary.next_uid {
                    return Err(Error("invalid-source-uids"));
                }
                row.unread += usize::from(!seen);
                if received > now {
                    return Ok(());
                }
                match mode {
                    InitialImport::NewOnly => return Ok(()),
                    InitialImport::Unread if seen => return Ok(()),
                    InitialImport::Since(start) if received < start => return Ok(()),
                    InitialImport::Days(days)
                        if received < now.saturating_sub(i64::from(days) * 86_400) =>
                    {
                        return Ok(());
                    }
                    InitialImport::Count(n) => {
                        latest.push(Reverse((received, uid, index)));
                        if latest.len() > n as usize {
                            latest.pop();
                        }
                        return Ok(());
                    }
                    _ => (),
                }
                row.count(uid, queue(row, uid, received)?)
            })
            .await?;
    }
    for Reverse((received, uid, index)) in latest.into_sorted_vec() {
        let row = &mut rows[index];
        row.count(uid, queue(row, uid, received)?)?;
    }
    Ok(())
}

pub async fn preview<S: Source>(
    source: &mut S,
    config: &Config,
    now: i64,
) -> Result<Vec<FolderPreview>> {
    preview_with_history(source, config, now, None).await
}

pub(crate) async fn preview_with_history<S: Source>(
    source: &mut S,
    config: &Config,
    now: i64,
    history: Option<&State>,
) -> Result<Vec<FolderPreview>> {
    let mut rows = boundaries(source, config, history).await?;
    scan_initial(
        source,
        &mut rows,
        config.initial_import,
        now,
        |row, uid, received| {
            history.map_or(Ok(InitialCopy::New), |state| {
                state.initial_copy(
                    &row.name,
                    row.snapshot.epoch,
                    uid,
                    received,
                    config.initial_import == InitialImport::Unread,
                )
            })
        },
    )
    .await?;
    Ok(rows)
}

pub async fn activate<S: Source>(
    state: &State,
    source: &mut S,
    config: &Config,
    now: i64,
) -> Result<()> {
    activate_with_preview(state, source, config, now, None, &HashSet::new()).await
}

pub(crate) async fn new_trash_candidates<S: Source>(
    source: &mut S,
    config: &Config,
    history: Option<&State>,
) -> Result<Vec<(String, u32, u32, i64)>> {
    let mut candidates = Vec::new();
    if config.initial_import != InitialImport::NewOnly {
        let mut rows = boundaries(source, config, history).await?;
        scan_initial(
            source,
            &mut rows,
            config.initial_import,
            crate::now(),
            |row, uid, date| {
                let choice = history.map_or(Ok(InitialCopy::New), |s| {
                    s.initial_copy(&row.name, row.snapshot.epoch, uid, date, false)
                })?;
                if choice == InitialCopy::New {
                    candidates.push((row.name.clone(), row.snapshot.epoch, uid, date));
                }
                Ok(choice)
            },
        )
        .await?;
    }
    Ok(candidates)
}

pub(crate) async fn activate_with_preview<S: Source>(
    state: &State,
    source: &mut S,
    config: &Config,
    now: i64,
    approved: Option<&[FolderPreview]>,
    trash_baseline: &HashSet<String>,
) -> Result<()> {
    let tx = state.db.unchecked_transaction()?;
    let active = state.get("active")?;
    if approved.is_none() || active.as_deref() != Some("1") {
        state.check_retry_activation()?;
    }
    let repeated = matches!(active.as_deref(), Some("setup" | "1"));
    if repeated {
        if approved.is_none() {
            return Err(Error("onboarding-confirmation-required"));
        }
        // These stages precede the durable remote-write intent. Keep all dispatched receipts.
        tx.execute(
            "DELETE FROM copies WHERE stage IN ('pending','prepared')",
            [],
        )?;
        // Only explicitly reselected receipts may link unmarked mail under the new boundary.
        let stage = if config.gmail_transport == GmailTransport::Imap {
            "marker_only"
        } else {
            "in_flight"
        };
        tx.execute(
            "UPDATE copies SET stage=?1 WHERE stage IN ('in_flight','retry_requested') AND stage<>?1",
            [stage],
        )?;
    }
    let mut rows = boundaries(source, config, Some(state)).await?;
    for row in &rows {
        state.start_folder(&row.name, row.snapshot.epoch, row.snapshot.next_uid, now)?;
    }
    if config.initial_import != InitialImport::NewOnly {
        scan_initial(
            source,
            &mut rows,
            config.initial_import,
            now,
            |row, uid, received| {
                let epoch = row.snapshot.epoch;
                if state.enqueue_initial(&row.name, epoch, uid, received, now)? {
                    return Ok(InitialCopy::New);
                }
                let choice = state.initial_copy(
                    &row.name,
                    epoch,
                    uid,
                    received,
                    repeated && config.initial_import == InitialImport::Unread,
                )?;
                if choice == InitialCopy::Retry {
                    state.request_copy_retry(&row.name, epoch, uid)?;
                }
                Ok(choice)
            },
        )
        .await?;
        for row in &rows {
            let folder = state.folder(&row.name)?.ok_or(Error("state-corrupt"))?;
            state.observe_uidnext(&folder, row.observed_next)?;
        }
    }
    if let Some(approved) = approved {
        // The user may spend time at the prompt. Use fresh activation boundaries, but ask
        // again if the displayed counts or mailbox identities no longer match.
        if approved.len() != rows.len()
            || approved.iter().zip(&rows).any(|(preview, actual)| {
                preview.name != actual.name
                    || preview.in_range != actual.in_range
                    || preview.selected != actual.selected
                    || preview.completed != actual.completed
                    || preview.held != actual.held
                    || preview.discarded != actual.discarded
                    || preview.linking != actual.linking
                    || preview.continuing_outside != actual.continuing_outside
                    || preview.retry_uids != actual.retry_uids
                    || preview.snapshot.epoch != actual.snapshot.epoch
                    || actual.snapshot.next_uid < preview.observed_next
            })
        {
            return Err(Error("initial-preview-changed"));
        }
        let mode = serde_json::to_string(&config.initial_import)
            .map_err(|_| Error("initial-import-invalid"))?;
        state.set("onboarding_import", &mode)?;
        state.save_folder_selection(&config.folders)?;
        crate::trash::save(state, config, trash_baseline, now)?;
        state.set(
            "sync_existing_read",
            if config.can_sync_existing_read() && config.sync_existing_read {
                "1"
            } else {
                "0"
            },
        )?;
    } else if config.smart_folders {
        state.set("smart_folders", "1")?;
    }
    state.set_copy_label(config, config.copy_label().unwrap_or(""))?;
    state.set("active", "1")?;
    tx.commit()?;
    Ok(())
}

pub async fn cycle<S: Source, D: Destination>(
    state: &mut State,
    source: &mut S,
    dest: &mut D,
    config: &Config,
    now: i64,
    max_copies: usize,
) -> Result<Report> {
    cycle_with_progress(state, source, dest, config, now, max_copies, |_, _, _| {
        Ok(())
    })
    .await
}

pub async fn cycle_with_progress<S: Source, D: Destination>(
    state: &mut State,
    source: &mut S,
    dest: &mut D,
    config: &Config,
    now: i64,
    max_copies: usize,
    mut progress: impl FnMut(&State, &[String], Option<Error>) -> Result<()>,
) -> Result<Report> {
    cycle_with_updates(
        state,
        source,
        dest,
        config,
        now,
        max_copies,
        |state, update| match update {
            CycleUpdate::Queue(folders, issue) => progress(state, folders, issue),
            CycleUpdate::Working(_) => Ok(()),
        },
    )
    .await
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Work {
    Mailboxes,
    Account,
    Mail,
    GmailRead,
    NaverRead,
    NaverTrash,
}

pub enum CycleUpdate<'a> {
    Working(Work),
    Queue(&'a [String], Option<Error>),
}

pub async fn cycle_with_updates<S: Source, D: Destination>(
    state: &mut State,
    source: &mut S,
    dest: &mut D,
    config: &Config,
    now: i64,
    max_copies: usize,
    mut progress: impl FnMut(&State, CycleUpdate<'_>) -> Result<()>,
) -> Result<Report> {
    let began = std::time::Instant::now();
    let current_time = || now.saturating_add(began.elapsed().as_secs() as i64);
    match state.get("active")?.as_deref() {
        Some("1") => (),
        Some("setup") => return Err(Error("onboarding-confirmation-required")),
        _ => return Err(Error("activation-incomplete")),
    }
    let label = state.copy_label(config)?;
    let copy_label = (!label.is_empty()).then_some(label.as_str());
    let mut report = Report::default();
    let auto = config.smart_folders && state.get("smart_folders")?.as_deref() == Some("1");
    progress(state, CycleUpdate::Working(Work::Mailboxes))?;
    let names = if let Some(confirmed) = state.confirmed_folders()? {
        confirmed
    } else if auto {
        selected_folders(source, config).await?
    } else {
        known_folders(state, config)?
    };
    progress(state, CycleUpdate::Queue(&names, None))?;
    progress(state, CycleUpdate::Working(Work::Account))?;
    check_identity(dest, config).await?;
    state.set("last_cycle", &now.to_string())?;
    state.recover_events()?;
    let mut checked_folders = HashSet::new();
    for name in &names {
        progress(state, CycleUpdate::Working(Work::Mailboxes))?;
        let Some(folder) = state.folder(name)? else {
            if auto && !config.folders.contains(name) {
                // Start a newly observed smart mailbox at its current boundary, like add-folder.
                match add_folder(state, source, name, now).await {
                    Ok(()) => continue,
                    Err(e) if e.fatal() || e.blocks_account() => return Err(e),
                    Err(e) => state.set("last_error", e.0)?,
                }
            }
            report.incomplete_checks += 1;
            continue;
        };
        if folder.blocked {
            report.incomplete_checks += 1;
            continue;
        }
        let result = async {
            let snapshot = source.snapshot(name).await?;
            if snapshot.epoch != folder.epoch {
                return Err(Error("uidvalidity-changed"));
            }
            state.observe_uidnext(&folder, snapshot.next_uid)?;
            if snapshot.next_uid > folder.next_uid {
                const BATCH: u32 = 500;
                // A small mailbox has at most EXISTS matches below its observed UIDNEXT,
                // even when the assigned UIDs are far apart. Later arrivals are above this range.
                let end = if snapshot.exists <= BATCH {
                    snapshot.next_uid - 1
                } else {
                    folder
                        .next_uid
                        .saturating_add(BATCH - 1)
                        .min(snapshot.next_uid - 1)
                };
                let uids = source
                    .uids(name, folder.epoch, folder.next_uid, end)
                    .await?;
                if uids.len() > snapshot.exists.min(BATCH) as usize
                    || uids.iter().any(|uid| *uid < folder.next_uid || *uid > end)
                {
                    return Err(Error("invalid-source-uids"));
                }
                state.enqueue(&folder, &uids, end + 1, now)?;
            }
            Ok(())
        }
        .await;
        if let Err(e) = result {
            let e = e.timeout_at("naver-mailbox-timeout");
            if e.fatal() || e.blocks_account() {
                return Err(e);
            }
            if matches!(e.0, "uidvalidity-changed" | "uidnext-regressed") {
                state
                    .db
                    .execute("UPDATE folders SET blocked=1 WHERE name=?", [name])?;
            }
            state.set("last_error", e.0)?;
            report.incomplete_checks += 1;
            progress(state, CycleUpdate::Queue(&names, Some(e)))?;
        } else {
            checked_folders.insert(name.as_str());
        }
    }

    let jobs = state.due_copies(&checked_folders, now, max_copies)?;
    let mut dispatched = 0;
    for job in jobs {
        if !names.contains(&job.folder) {
            continue;
        }
        let unconfirmed = matches!(job.stage.as_str(), "in_flight" | "marker_only");
        if !unconfirmed
            && (!checked_folders.contains(job.folder.as_str()) || dispatched >= max_copies)
        {
            continue;
        }
        progress(state, CycleUpdate::Working(Work::Mail))?;
        let result = async {
            if unconfirmed || job.stage == "retry_requested" {
                match recover(state, dest, &job).await? {
                    Recovery::Complete => {
                        report.recovered += 1;
                        return Ok(());
                    }
                    Recovery::LabelPending => return Ok(()),
                    Recovery::NotFound => (),
                }
                if job.stage == "marker_only"
                    || (unconfirmed && !checked_folders.contains(job.folder.as_str()))
                {
                    return Err(Error("copy-outcome-unknown"));
                }
            }
            if dispatched >= max_copies {
                return Ok(());
            }
            if job.stage != "in_flight" {
                dispatched += 1;
            }
            match copy(state, source, dest, config, &job, copy_label).await? {
                CopyOutcome::Inserted => report.copied += 1,
                CopyOutcome::Recovered => report.recovered += 1,
                CopyOutcome::Linked => {
                    report.linked += 1;
                    dispatched += usize::from(job.stage == "in_flight");
                }
            }
            Ok(())
        }
        .await;
        if let Err(e) = result {
            if e.fatal() {
                return Err(e);
            }
            let stage: String =
                state
                    .db
                    .query_row("SELECT stage FROM copies WHERE id=?", [job.id], |r| {
                        r.get(0)
                    })?;
            if job.stage == "in_flight" && stage == "linking" {
                // A label attempt uses the same budget even when the remote reply is lost.
                dispatched += 1;
            }
            if e.0 == "existing-mail-in-spam-or-trash" {
                state.stage(job.id, "held", Some(e.0))?;
                report.held += 1;
                report.held_in_spam_or_trash += 1;
                progress(state, CycleUpdate::Queue(&names, Some(e)))?;
                continue;
            }
            if stage == "retry_requested"
                && matches!(
                    e.0,
                    "copy-multiple-matches" | "copy-content-unverified" | "copy-label-unverified"
                )
            {
                // Gmail showed evidence of a prior write. A later disappearance must not trigger another one.
                state.stage(job.id, "in_flight", Some(e.0))?;
            }
            let existing_conflict = matches!(
                e.0,
                "existing-original-mismatch"
                    | "existing-multiple-matches"
                    | "existing-already-linked"
            );
            if !matches!(stage.as_str(), "in_flight" | "marker_only")
                && (existing_conflict
                    || matches!(
                        e.0,
                        "uidvalidity-changed"
                            | "source-missing"
                            | "source-content-changed"
                            | "message-too-large"
                            | "ambiguous-arrival"
                            | "non-crlf-mime"
                            | "reserved-header-present"
                    ))
            {
                let next = if stage == "retry_requested" {
                    "in_flight"
                } else {
                    "held"
                };
                state.stage(job.id, next, Some(e.0))?;
                report.held += usize::from(next == "held");
            }
            state.retry(&job, e, current_time())?;
            report.incomplete_checks += 1;
            progress(state, CycleUpdate::Queue(&names, Some(e)))?;
            if e.blocks_account() {
                report.account_error = Some(e.0);
                break;
            }
        } else {
            progress(state, CycleUpdate::Queue(&names, None))?;
        }
    }

    let configured_trash = crate::trash::Policy::saved(state)?;
    for job in state.jobs("stage='done'", now)? {
        if report.account_error.is_some() {
            break;
        }
        if !names.contains(&job.folder) {
            continue;
        }
        progress(state, CycleUpdate::Working(Work::GmailRead))?;
        match dest
            .get(
                job.gmail_id.as_deref().ok_or(Error("state-corrupt"))?,
                false,
            )
            .await
        {
            Ok(Some(message)) if Some(&message.id) == job.gmail_id.as_ref() => {
                state.observe(&job, &message, configured_trash, now)?
            }
            Ok(Some(_)) => return Err(Error("gmail-id-mismatch")),
            Ok(None) => state.stage(job.id, "gone", None)?,
            Err(e) => {
                let e = e.timeout_at("gmail-read-timeout");
                state.retry(&job, e, current_time())?;
                report.incomplete_checks += 1;
                progress(state, CycleUpdate::Queue(&names, Some(e)))?;
                if e.blocks_account() {
                    report.account_error = Some(e.0);
                    break;
                }
            }
        }
    }

    let mut stmt = state
        .db
        .prepare("SELECT e.id,e.copy_id,e.action FROM events e JOIN copies c ON c.id=e.copy_id WHERE e.stage='pending' AND (e.action='read' OR c.retry_at<=?) ORDER BY e.id")?;
    let events = stmt
        .query_map([now], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    drop(stmt);
    let mut trash_checked = 0;
    for (event_id, copy_id, action) in events {
        if report.account_error.is_some() {
            break;
        }
        let Some(job) = state.jobs(&format!("id={copy_id}"), i64::MAX)?.pop() else {
            return Err(Error("state-corrupt"));
        };
        if !names.contains(&job.folder) {
            continue;
        }
        let folder = state.folder(&job.folder)?.ok_or(Error("state-corrupt"))?;
        let trash_policy = if action == "read" {
            None
        } else {
            Some(crate::trash::Policy::parse(&action)?)
        };
        let historic = job.stage == "trash_pending" && trash_policy.is_some();
        if folder.blocked || (job.stage != "done" && !historic) {
            state.db.execute(
                "UPDATE events SET stage='held',error='mapping-unavailable' WHERE id=?",
                [event_id],
            )?;
            continue;
        }
        if !checked_folders.contains(job.folder.as_str()) {
            continue;
        }
        let internal_date = job.internal_date.ok_or(Error("state-corrupt"))?;
        if let Some(policy) = trash_policy {
            if trash_checked >= max_copies {
                continue;
            }
            trash_checked += 1;
            progress(state, CycleUpdate::Working(Work::NaverTrash))?;
            let eligible = if policy == configured_trash {
                crate::trash::eligible(source, dest, &job, policy).await
            } else {
                Ok(false)
            };
            match eligible {
                Ok(true) => (),
                Ok(false)
                | Err(Error(
                    "uidvalidity-changed"
                    | "source-content-changed"
                    | "source-missing"
                    | "message-too-large",
                )) => {
                    let tx = state.db.unchecked_transaction()?;
                    tx.execute("UPDATE events SET stage='skipped' WHERE id=?", [event_id])?;
                    if historic {
                        state.stage(job.id, "held", Some("trash-no-longer-eligible"))?;
                    }
                    tx.commit()?;
                    continue;
                }
                Err(e) => {
                    state.retry(&job, e, current_time())?;
                    report.incomplete_checks += 1;
                    progress(state, CycleUpdate::Queue(&names, Some(e)))?;
                    if e.blocks_account() {
                        report.account_error = Some(e.0);
                    }
                    continue;
                }
            }
        } else {
            progress(state, CycleUpdate::Working(Work::NaverRead))?;
        }
        // Anything after this commit may have reached IMAP; never replay on restart.
        state
            .db
            .execute("UPDATE events SET stage='in_flight' WHERE id=?", [event_id])?;
        let moving = trash_policy == Some(crate::trash::Policy::Move);
        let write = if moving {
            source
                .move_to_trash(&job.folder, job.epoch, job.uid, &job.digest, internal_date)
                .await
        } else {
            source
                .add_seen(&job.folder, job.epoch, job.uid, &job.digest, internal_date)
                .await
        };
        match write {
            Ok(()) => {
                let tx = state.db.unchecked_transaction()?;
                tx.execute(
                    "UPDATE events SET stage='done',error=NULL WHERE id=?",
                    [event_id],
                )?;
                if historic || moving {
                    state.stage(job.id, "trash_done", None)?;
                }
                tx.commit()?;
                if moving {
                    report.moved_to_trash += 1;
                } else {
                    report.read_events += 1;
                }
            }
            Err(e) => {
                let e = e.timeout_at(if moving {
                    "naver-trash-timeout"
                } else {
                    "naver-read-timeout"
                });
                let stage = if matches!(
                    e.0,
                    "uidvalidity-changed"
                        | "source-missing"
                        | "source-content-changed"
                        | "naver-trash-unavailable"
                ) {
                    "held"
                } else {
                    "uncertain"
                };
                let tx = state.db.unchecked_transaction()?;
                tx.execute(
                    "UPDATE events SET stage=?,error=? WHERE id=?",
                    params![stage, e.0, event_id],
                )?;
                if trash_policy.is_some() {
                    state.stage(
                        job.id,
                        "held",
                        Some(if stage == "uncertain" {
                            "trash-write-uncertain"
                        } else {
                            e.0
                        }),
                    )?;
                }
                tx.commit()?;
                report.incomplete_checks += 1;
                progress(state, CycleUpdate::Queue(&names, Some(e)))?;
                if e.blocks_account() {
                    report.account_error = Some(e.0);
                }
            }
        }
    }
    let scope = serde_json::to_string(&names).map_err(|_| Error("state-corrupt"))?;
    let unresolved: i64 = state.db.query_row(
        "WITH scope(name) AS (SELECT value FROM json_each(?1))
         SELECT (SELECT count(*) FROM copies WHERE folder IN (SELECT name FROM scope)
                 AND (stage IN ('held','in_flight','marker_only','retry_requested','linking','label_pending') OR error IS NOT NULL)
                 AND NOT (stage='held' AND (error IS 'existing-mail-in-spam-or-trash' OR error IS 'trash-no-longer-eligible')))
              + (SELECT count(*) FROM events JOIN copies ON copies.id=events.copy_id
                 WHERE copies.folder IN (SELECT name FROM scope) AND events.stage IN ('uncertain','held'))",
        [scope], |r| r.get(0))?;
    report.pending_checks = unresolved as usize;
    report.problems = report.incomplete_checks.max(report.pending_checks);
    if report.problems == 0 {
        state.set("last_success", &current_time().to_string())?;
        state.set("last_error", "")?;
    } else {
        state.set(
            "last_error",
            report.account_error.unwrap_or("cycle-has-pending-problems"),
        )?;
    }
    progress(state, CycleUpdate::Queue(&names, None))?;
    Ok(report)
}

enum CopyOutcome {
    Inserted,
    Linked,
    Recovered,
}

async fn copy<S: Source, D: Destination>(
    state: &State,
    source: &mut S,
    dest: &mut D,
    config: &Config,
    job: &Job,
    name: Option<&str>,
) -> Result<CopyOutcome> {
    let folder = state.folder(&job.folder)?.ok_or(Error("state-corrupt"))?;
    if folder.blocked {
        return Err(Error("uidvalidity-changed"));
    }
    if job.stage == "label_pending" {
        let label = state.job_label(job.id)?.ok_or(Error("state-corrupt"))?;
        let id = job.gmail_id.as_deref().ok_or(Error("state-corrupt"))?;
        dest.complete_copy_label(job, &label)
            .await
            .map_err(|e| e.timeout_at("gmail-label-timeout"))?;
        state.finish_copy(job, id)?;
        return Ok(CopyOutcome::Recovered);
    }
    // Ordinary arrivals after activation keep their own identity, even if an older delivery repeats.
    let historical = config.gmail_transport == GmailTransport::Imap
        && job
            .internal_date
            .is_some_and(|date| date <= folder.activated);
    if job.stage == "in_flight" && !historical {
        return Err(Error("copy-outcome-unknown"));
    }
    if matches!(
        job.stage.as_str(),
        "in_flight" | "retry_requested" | "linking"
    ) && (job.digest.is_empty() || job.internal_date.is_none())
    {
        return Err(Error("source-content-changed"));
    }
    let mail = source
        .fetch(&job.folder, job.epoch, job.uid)
        .await
        .map_err(|e| e.timeout_at("naver-fetch-timeout"))?
        .ok_or(Error("source-missing"))?;
    if mail.raw.len() > config.max_message_bytes {
        return Err(Error("message-too-large"));
    }
    let digest = hash(&mail.raw);
    if !job.digest.is_empty() && job.digest != digest {
        return Err(Error("source-content-changed"));
    }
    // Initial-import jobs have an observed receive time before their first fetch.
    // Ordinary jobs only acquire one after passing the activation boundary below.
    if let Some(expected) = job.internal_date {
        if expected != mail.internal_date {
            return Err(Error("source-content-changed"));
        }
    } else if !job.digest.is_empty() {
        return Err(Error("source-content-changed"));
    } else if mail.internal_date <= folder.activated {
        return Err(Error("ambiguous-arrival"));
    }
    let collisions: i64 = state.db.query_row(
        "SELECT count(*) FROM copies WHERE digest=? AND internal_date=? AND id<>?",
        params![digest, mail.internal_date, job.id],
        |r| r.get(0),
    )?;
    if collisions > 0 {
        return Err(Error("ambiguous-arrival"));
    }
    let raw = marked(&mail.raw, &job.operation)?;
    if matches!(job.stage.as_str(), "pending" | "prepared") {
        state.db.execute(
            "UPDATE copies SET stage='prepared',digest=?,initial_seen=?,internal_date=? WHERE id=?",
            params![digest, mail.seen, mail.internal_date, job.id],
        )?;
    }
    let target = if job.stage == "linking" {
        let id = job.gmail_id.clone().ok_or(Error("state-corrupt"))?;
        Some((id, state.job_label(job.id)?))
    } else if historical
        && let Some(found) = dest
            .find_original(&mail.raw)
            .await
            .map_err(|e| e.timeout_at("gmail-original-search-timeout"))?
    {
        if found.discarded() {
            return Err(Error("existing-mail-in-spam-or-trash"));
        }
        if !found
            .raw
            .as_deref()
            .is_some_and(|bytes| matches_original(bytes, &mail.raw))
        {
            return Err(Error("existing-original-mismatch"));
        }
        // For an opted-in unread source, a fresh seen observation after linking queues the normal verified read event.
        let baseline_seen = found.seen && (mail.seen || !state.sync_existing_read()?);
        state.reserve_destination(job.id, &found.id, baseline_seen, name, "linking")?;
        Some((found.id, name.map(str::to_owned)))
    } else {
        None
    };
    if let Some((id, label)) = target {
        dest.label_original(&id, &mail.raw, label.as_deref())
            .await
            .map_err(|e| e.timeout_at("gmail-label-timeout"))?;
        state.finish_link(job.id, &id)?;
        return Ok(CopyOutcome::Linked);
    }
    if job.stage == "in_flight" {
        return Err(Error("copy-outcome-unknown"));
    }
    let label = match name {
        Some(name) => Some(
            dest.label(name)
                .await
                .map_err(|e| e.timeout_at("gmail-label-timeout"))?,
        ),
        None => None,
    };
    // Consume a one-time retry before dispatch. A crash or lost reply can only trigger reconciliation.
    state.db.execute(
        "UPDATE copies SET stage='in_flight',error='copy-outcome-unknown',gmail_label=?,initial_seen=? WHERE id=?",
        params![name, mail.seen, job.id],
    )?;
    let id = match dest.insert(&raw, mail.seen, label.as_deref()).await {
        Err(
            e @ Error(
                "gmail-imap-capability-unconfirmed"
                | "gmail-imap-extension-missing"
                | "gmail-before-append-timeout",
            ),
        ) => {
            // These insert errors occur before APPEND. Later verification errors keep the write intent.
            let stage = if job.stage == "retry_requested" {
                "retry_requested"
            } else {
                "prepared"
            };
            state.stage(job.id, stage, Some(e.0))?;
            return Err(e);
        }
        result => result.map_err(|e| e.timeout_at("gmail-insert-timeout"))?,
    };
    let message = dest
        .get(&id, true)
        .await
        .map_err(|e| e.timeout_at("gmail-verification-timeout"))?
        .ok_or(Error("copy-verification-missing"))?;
    if message.id != id
        || !message
            .raw
            .as_ref()
            .is_some_and(|raw| owned(raw, &job.operation, &digest))
    {
        return Err(Error("copy-content-unverified"));
    }
    state.finish_copy(job, &id)?;
    Ok(CopyOutcome::Inserted)
}

enum Recovery {
    NotFound,
    Complete,
    LabelPending,
}

async fn recover<D: Destination>(state: &State, dest: &mut D, job: &Job) -> Result<Recovery> {
    let label = state.job_label(job.id)?;
    let messages = dest
        .reconcile(job, label.as_deref())
        .await
        .map_err(|e| e.timeout_at("gmail-recovery-timeout"))?;
    if messages.is_empty() {
        return Ok(Recovery::NotFound);
    }
    if messages.len() != 1 {
        return Err(Error("copy-multiple-matches"));
    }
    let message = &messages[0];
    if !message
        .raw
        .as_ref()
        .is_some_and(|raw| owned(raw, &job.operation, &job.digest))
    {
        return Err(Error("copy-content-unverified"));
    }
    if message.missing_label {
        if job.stage == "marker_only" || message.discarded() {
            return Err(Error("copy-label-unverified"));
        }
        let name = label.as_deref().ok_or(Error("state-corrupt"))?;
        // Persist the verified Gmail ID before a write. A timeout or restart can
        // only retry its label, including when this used to be a one-time resend.
        state.reserve_destination(
            job.id,
            &message.id,
            job.initial_seen,
            Some(name),
            "label_pending",
        )?;
        return Ok(Recovery::LabelPending);
    }
    state.finish_copy(job, &message.id)?;
    Ok(Recovery::Complete)
}

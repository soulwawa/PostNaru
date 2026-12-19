use crate::{
    config::{Config, GmailTransport, InitialImport, SMART_FOLDERS, mailbox_name},
    error::{Error, Result},
    gmail::{Destination, OriginalLocation, marked, owned},
    hash,
    source::{Mail, Snapshot, Source},
    state::{InitialCopy, Job, State},
};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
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
    pub confirmed_reads: usize,
    #[serde(skip_serializing_if = "is_zero")]
    pub moved_to_trash: usize,
    #[serde(skip_serializing_if = "is_zero")]
    pub confirmed_trash_moves: usize,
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
            ("네이버에서 이미 읽은 메일 확인", self.confirmed_reads),
            ("네이버 휴지통으로 이동", self.moved_to_trash),
            (
                "네이버 휴지통에서 이동 확인 완료",
                self.confirmed_trash_moves,
            ),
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
                "\n  제외 사유 · {}통 · {}",
                self.held_in_spam_or_trash,
                crate::error::GMAIL_SKIPPED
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
    let snapshot = source.incoming_snapshot(name).await?;
    let tx = state.db.unchecked_transaction()?;
    crate::uidnext::prepare_setup(state, &tx, source, name, snapshot).await?;
    state.start_folder(name, snapshot.epoch, snapshot.next_uid, now, false)?;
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
pub fn known_folders(state: &State, config: &Config) -> Result<Vec<String>> {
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

pub(crate) async fn active_folders<S: Source>(
    state: &State,
    source: &mut S,
    config: &Config,
) -> Result<(Vec<String>, bool)> {
    let auto = config.smart_folders && state.get("smart_folders")?.as_deref() == Some("1");
    let names = match state.confirmed_folders()? {
        Some(names) => names,
        None if auto => selected_folders(source, config).await?,
        None => known_folders(state, config)?,
    };
    Ok((names, auto))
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
    pub(crate) queued: usize,
    resume_cursor: bool,
    pub(crate) retry_uids: BTreeSet<u32>,
    observed_next: u32,
    // A count alone cannot identify the rows the user just approved.
    selection: Sha256,
}

impl FolderPreview {
    fn count(&mut self, uid: u32, received: i64, choice: InitialCopy) -> Result<()> {
        self.selection.update(uid.to_be_bytes());
        self.selection.update(received.to_be_bytes());
        self.in_range += 1;
        match choice {
            InitialCopy::New => self.selected += 1,
            InitialCopy::Queued => {
                self.selected += 1;
                self.queued += 1;
            }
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
    let resume = if let Some(state) = history
        && config.initial_import == InitialImport::NewOnly
        && state.get("active")?.as_deref() == Some("1")
        && state.saved_import()?.unwrap_or_default() == InitialImport::NewOnly
    {
        Some((state, state.confirmed_folders()?))
    } else {
        None
    };
    for name in selected_folders(source, config).await? {
        let snapshot = source.incoming_snapshot(&name).await?;
        let linking = history.map_or(Ok(0), |state| state.linking_count(&name))?;
        let mut resume_cursor = false;
        let mut queued = 0;
        if let Some((state, previous)) = &resume
            && previous.as_ref().is_none_or(|names| names.contains(&name))
            && state.folder(&name)?.is_some()
        {
            resume_cursor = true;
            queued = state.pending_count(Some(&name))?;
        }
        rows.push(FolderPreview {
            name,
            snapshot,
            unread: 0,
            in_range: queued,
            selected: linking + queued,
            queued,
            resume_cursor,
            linking,
            continuing_outside: linking,
            completed: 0,
            held: 0,
            discarded: 0,
            retry_uids: BTreeSet::new(),
            observed_next: snapshot.next_uid,
            selection: Sha256::new(),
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
        if boundary.exists == 0 {
            continue;
        }
        if boundary.next_uid <= boundary.exists {
            return Err(Error("initial-list-incomplete"));
        }
        let mut selected = Vec::new();
        row.observed_next = source
            .history(&row.name, boundary, |uid, received, seen| {
                if uid == 0 || uid >= boundary.next_uid {
                    return Err(Error("invalid-source-uids"));
                }
                row.unread += usize::from(!seen);
                // Presence below the approved UID boundary establishes arrival.
                // The provider's clock may run ahead of the local clock.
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
                selected.push((uid, received));
                Ok(())
            })
            .await
            .map_err(|e| match e.0 {
                "reconciliation-incomplete" | "invalid-source-uids" => {
                    Error("initial-list-incomplete")
                }
                _ => e,
            })?;
        // FETCH order can change between preview and confirmation. Canonicalize
        // one mailbox at a time. The global top-N heap below already sorts its rows.
        selected.sort_unstable();
        for (uid, received) in selected {
            row.count(uid, received, queue(row, uid, received)?)?;
        }
    }
    for Reverse((received, uid, index)) in latest.into_sorted_vec() {
        let row = &mut rows[index];
        row.count(uid, received, queue(row, uid, received)?)?;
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
    if config.initial_import == InitialImport::NewOnly {
        for row in &mut rows {
            row.unread = source.unread_count(&row.name).await?;
        }
        return Ok(rows);
    }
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
                if matches!(choice, InitialCopy::New | InitialCopy::Queued) {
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
    let mut rows = boundaries(source, config, Some(state)).await?;
    if repeated {
        if approved.is_none() {
            return Err(Error("onboarding-confirmation-required"));
        }
        for row in &rows {
            crate::uidnext::prepare_setup(state, &tx, source, &row.name, row.snapshot).await?;
        }
        let continuing: Vec<_> = rows
            .iter()
            .filter(|r| r.resume_cursor)
            .map(|r| &r.name)
            .collect();
        let continuing = serde_json::to_string(&continuing).map_err(|_| Error("state-corrupt"))?;
        tx.execute(
            "DELETE FROM copies WHERE stage IN ('pending','prepared') AND folder NOT IN (SELECT value FROM json_each(?))",
            [&continuing],
        )?;
        // Only explicitly reselected receipts may link unmarked mail under the new boundary.
        let stage = if config.gmail_transport == GmailTransport::Imap {
            "marker_only"
        } else {
            "in_flight"
        };
        // A continued cursor keeps its original delivery intent and saved label.
        // A one-time resend always needs fresh approval.
        tx.execute(
            "UPDATE copies SET stage=?1 WHERE stage IN ('in_flight','retry_requested') AND stage<>?1
             AND NOT (stage='in_flight' AND folder IN (SELECT value FROM json_each(?2)))",
            params![stage, continuing],
        )?;
    }
    for row in &rows {
        state.start_folder(
            &row.name,
            row.snapshot.epoch,
            row.snapshot.next_uid,
            now,
            row.resume_cursor,
        )?;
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
                    || preview.selection.clone().finalize() != actual.selection.clone().finalize()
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
            CycleUpdate::Working(_)
            | CycleUpdate::ReviewRequest(_)
            | CycleUpdate::ReviewFinished(_, _) => Ok(()),
        },
    )
    .await
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Work {
    DiscoverMailboxes,
    Mailboxes,
    Account,
    Mail,
    GmailRead,
    NaverRead,
    NaverTrash,
    CheckTrash,
}

pub enum CycleUpdate<'a> {
    Working(Work),
    Queue(&'a [String], Option<Error>),
    /// Ask the monitor for a queued read-only review between mailbox operations.
    ReviewRequest(&'a mut bool),
    ReviewFinished(usize, Option<Error>),
}

async fn review_at_checkpoint<S: Source>(
    state: &State,
    source: &mut S,
    folders: &[String],
    now: i64,
    automatic: bool,
    report: &mut Report,
    progress: &mut impl FnMut(&State, CycleUpdate<'_>) -> Result<()>,
) -> Result<()> {
    let mut requested = false;
    progress(state, CycleUpdate::ReviewRequest(&mut requested))?;
    if !automatic && !requested {
        return Ok(());
    }
    let result = crate::trash::recheck_moves(state, source, folders, now, requested, || {
        progress(state, CycleUpdate::Working(Work::CheckTrash))
    })
    .await;
    let (confirmed, issue) = match result {
        Ok(review) => (review.confirmed, review.issue),
        Err(e) => (0, Some(e)),
    };
    let issue = issue.map(|e| e.timeout_at("naver-review-timeout"));
    report.confirmed_trash_moves += confirmed;
    if requested || confirmed > 0 || issue.is_some() {
        progress(state, CycleUpdate::Queue(folders, issue))?;
    }
    if requested {
        progress(state, CycleUpdate::ReviewFinished(confirmed, issue))?;
    }
    if let Some(e) = issue {
        if e.fatal() || e.blocks_account() {
            return Err(e);
        }
        report.incomplete_checks += 1;
    }
    Ok(())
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
    match state.get("active")?.as_deref() {
        Some("1") => (),
        Some("setup") => return Err(Error("onboarding-confirmation-required")),
        _ => return Err(Error("activation-incomplete")),
    }
    let label = state.copy_label(config)?;
    let copy_label = (!label.is_empty()).then_some(label.as_str());
    progress(state, CycleUpdate::Working(Work::DiscoverMailboxes))?;
    let (names, auto) = active_folders(state, source, config).await?;
    progress(state, CycleUpdate::Queue(&names, None))?;
    progress(state, CycleUpdate::Working(Work::Account))?;
    check_identity(dest, config).await?;
    state.set("last_cycle", &now.to_string())?;
    state.recover_events()?;
    let mut cycle = Cycle {
        names: &names,
        trash_policy: crate::trash::Policy::saved(state)?,
        checked_folders: HashSet::new(),
        config,
        now,
        began,
        max_copies,
        progress,
        report: Report::default(),
        local_holds: 0,
    };
    cycle.discover(state, source, auto).await?;
    cycle.deliver(state, source, dest, copy_label).await?;
    cycle.confirm_reads(state, source).await?;
    let gmail_reads = cycle.observe_gmail(state, source, dest).await?;
    cycle
        .apply_naver_events(state, source, dest, &gmail_reads)
        .await?;
    cycle.finish(state)
}

// Only a mailbox verified in this cycle may receive writes. Do not carry these sets across polls.
struct Cycle<'a, F> {
    names: &'a [String],
    trash_policy: crate::trash::Policy,
    checked_folders: HashSet<&'a str>,
    config: &'a Config,
    now: i64,
    began: std::time::Instant,
    max_copies: usize,
    progress: F,
    report: Report,
    // Individual exclusions stay visible in status and once without failing service health.
    local_holds: usize,
}

impl<F: FnMut(&State, CycleUpdate<'_>) -> Result<()>> Cycle<'_, F> {
    fn current_time(&self) -> i64 {
        self.now
            .saturating_add(self.began.elapsed().as_secs() as i64)
    }

    async fn review(
        &mut self,
        state: &State,
        source: &mut impl Source,
        automatic: bool,
    ) -> Result<()> {
        review_at_checkpoint(
            state,
            source,
            self.names,
            self.current_time(),
            automatic,
            &mut self.report,
            &mut self.progress,
        )
        .await
    }

    async fn discover(
        &mut self,
        state: &mut State,
        source: &mut impl Source,
        auto: bool,
    ) -> Result<()> {
        for name in self.names {
            (self.progress)(state, CycleUpdate::Working(Work::Mailboxes))?;
            let Some(folder) = state.folder(name)? else {
                if auto && !self.config.folders.contains(name) {
                    // Start a newly observed smart mailbox at its current boundary, like add-folder.
                    match add_folder(state, source, name, self.now).await {
                        Ok(()) => continue,
                        Err(e) if e.fatal() || e.blocks_account() => return Err(e),
                        Err(e) => state.set("last_error", e.0)?,
                    }
                }
                self.report.incomplete_checks += 1;
                continue;
            };
            let reason_key = format!("folder-block-reason:{name}");
            if folder.blocked
                && (folder.epoch != 0
                    || state
                        .get(&reason_key)?
                        .is_some_and(|s| s != "uidnext-regressed"))
            {
                self.report.incomplete_checks += 1;
                continue;
            }
            let result = async {
                let snapshot = source.incoming_snapshot(name).await?;
                if let Some(recovery) =
                    crate::uidnext::verify(state, source, &folder, snapshot).await?
                {
                    let tx = state.db.unchecked_transaction()?;
                    recovery.apply(&tx, &folder)?;
                    tx.commit()?;
                    if snapshot.next_uid <= folder.next_uid {
                        return Ok(());
                    }
                    // A later arrival above the verified gap is still due in this poll.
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
                    state.enqueue(&folder, &uids, end + 1, self.now)?;
                }
                Ok(())
            }
            .await;
            if let Err(e) = result {
                let e = e.timeout_at("naver-mailbox-timeout");
                if e.fatal() || e.blocks_account() {
                    return Err(e);
                }
                if matches!(
                    e.0,
                    "uidvalidity-changed" | "uidnext-regressed" | "source-uid-reused"
                ) {
                    state.set(&reason_key, e.0)?;
                    state
                        .db
                        .execute("UPDATE folders SET blocked=1 WHERE name=?", [name])?;
                }
                state.set("last_error", e.0)?;
                self.report.incomplete_checks += 1;
                (self.progress)(state, CycleUpdate::Queue(self.names, Some(e)))?;
            } else {
                self.checked_folders.insert(name.as_str());
            }
        }

        Ok(())
    }

    async fn deliver(
        &mut self,
        state: &State,
        source: &mut impl Source,
        dest: &mut impl Destination,
        copy_label: Option<&str>,
    ) -> Result<()> {
        self.review(state, source, true).await?;
        let jobs = state.due_copies(&self.checked_folders, self.now, self.max_copies)?;
        let mut dispatched = 0;
        for job in jobs {
            self.review(state, source, false).await?;
            if !self.names.contains(&job.folder) {
                continue;
            }
            let unconfirmed = matches!(job.stage.as_str(), "in_flight" | "marker_only");
            if !unconfirmed
                && (!self.checked_folders.contains(job.folder.as_str())
                    || dispatched >= self.max_copies)
            {
                continue;
            }
            (self.progress)(state, CycleUpdate::Working(Work::Mail))?;
            let result = async {
                if unconfirmed || job.stage == "retry_requested" {
                    match recover(state, dest, &job).await? {
                        Recovery::Complete => {
                            self.report.recovered += 1;
                            return Ok(());
                        }
                        Recovery::LabelPending => return Ok(()),
                        Recovery::NotFound => (),
                    }
                    if job.stage == "marker_only"
                        || (unconfirmed && !self.checked_folders.contains(job.folder.as_str()))
                    {
                        return Err(Error("copy-outcome-unknown"));
                    }
                }
                if dispatched >= self.max_copies {
                    return Ok(());
                }
                if job.stage != "in_flight" {
                    dispatched += 1;
                }
                match copy(state, source, dest, self.config, &job, copy_label).await? {
                    CopyOutcome::Inserted => self.report.copied += 1,
                    CopyOutcome::Recovered => self.report.recovered += 1,
                    CopyOutcome::Linked => {
                        self.report.linked += 1;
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
                    self.report.held += 1;
                    self.report.held_in_spam_or_trash += 1;
                    (self.progress)(state, CycleUpdate::Queue(self.names, Some(e)))?;
                    continue;
                }
                if stage == "retry_requested"
                    && matches!(
                        e.0,
                        "copy-multiple-matches"
                            | "copy-content-unverified"
                            | "copy-label-unverified"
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
                    // A file request can refer to an excluded source that was
                    // never sent. A missing or changed original cancels the
                    // request. Never dispatch a new envelope for that UID.
                    let next = if stage == "retry_requested"
                        && state.get(&crate::recovery::file_key(&job))?.is_none()
                    {
                        "in_flight"
                    } else {
                        "held"
                    };
                    state.stage(job.id, next, Some(e.0))?;
                    self.report.held += usize::from(next == "held");
                    self.local_holds += usize::from(next == "held");
                }
                state.retry(&job, e, self.current_time())?;
                self.report.incomplete_checks += 1;
                (self.progress)(state, CycleUpdate::Queue(self.names, Some(e)))?;
                if e.blocks_account() {
                    self.report.account_error = Some(e.0);
                    break;
                }
            } else {
                (self.progress)(state, CycleUpdate::Queue(self.names, None))?;
            }
        }

        Ok(())
    }

    // STORE may have succeeded even if its reply was lost. Only observe, never
    // repeat it: an unread message may have been deliberately marked unread.
    async fn confirm_reads(&mut self, state: &State, source: &mut impl Source) -> Result<()> {
        if self.report.account_error.is_some() {
            return Ok(());
        }
        let mut jobs = state.jobs(
            "id IN (SELECT copy_id FROM events WHERE stage='uncertain'
                    AND action IN ('read','trash-read','trash-if-read'))
             AND internal_date IS NOT NULL AND digest<>''
             AND EXISTS(SELECT 1 FROM folders f WHERE f.name=copies.folder
                        AND f.epoch=copies.epoch AND NOT f.blocked)",
            i64::MAX,
        )?;
        jobs.retain(|j| self.checked_folders.contains(j.folder.as_str()));
        // A permanently missing receipt must not starve later checks.
        let rotate = jobs.len() > self.max_copies;
        if rotate {
            let last = state
                .get("read-review-cursor")?
                .and_then(|n| n.parse().ok())
                .unwrap_or(0);
            let start = jobs.partition_point(|j| j.id <= last);
            jobs.rotate_left(start);
        }
        for job in jobs.into_iter().take(self.max_copies) {
            (self.progress)(state, CycleUpdate::Working(Work::NaverRead))?;
            if rotate {
                state.set("read-review-cursor", &job.id.to_string())?;
            }
            match source.fetch(&job.folder, job.epoch, job.uid).await {
                Ok(Some(m))
                    if m.seen
                        && Some(m.internal_date) == job.internal_date
                        && hash(&m.raw) == job.digest =>
                {
                    state.confirm_read(&job)?;
                    self.report.confirmed_reads += 1;
                }
                Ok(_) => (),
                Err(e) if e.fatal() || e.blocks_account() => return Err(e),
                Err(e) => {
                    (self.progress)(
                        state,
                        CycleUpdate::Queue(self.names, Some(e.timeout_at("naver-fetch-timeout"))),
                    )?;
                }
            }
        }
        Ok(())
    }

    async fn observe_gmail(
        &mut self,
        state: &State,
        source: &mut impl Source,
        dest: &mut impl Destination,
    ) -> Result<HashSet<i64>> {
        let mut gmail_reads = HashSet::new();
        let mut jobs = state.jobs("stage='done'", self.now)?;
        jobs.retain(|job| self.names.contains(&job.folder));
        let mut remaining = jobs.as_slice();
        let mut batch_size = dest.flag_batch_size().max(1);
        let mut missing = Vec::new();
        while (!remaining.is_empty() || !missing.is_empty()) && self.report.account_error.is_none()
        {
            self.review(state, source, false).await?;
            (self.progress)(state, CycleUpdate::Working(Work::GmailRead))?;
            let (batch, rest) = if let Some(job) = missing.pop() {
                (std::slice::from_ref(job), remaining)
            } else {
                remaining.split_at(remaining.len().min(batch_size))
            };
            let ids = batch
                .iter()
                .map(|job| job.gmail_id.as_deref().ok_or(Error("state-corrupt")))
                .collect::<Result<Vec<_>>>()?;
            match dest.flags(&ids).await {
                Ok(mut messages) => {
                    // Commit only a complete batch. No network requests occur inside this transaction.
                    let tx = state.db.unchecked_transaction()?;
                    for (job, id) in batch.iter().zip(ids) {
                        if let Some(message) = messages.remove(id) {
                            if message.id != id {
                                return Err(Error("gmail-id-mismatch"));
                            }
                            State::observe(&tx, job, &message, self.trash_policy, self.now)?;
                            if message.seen && !message.discarded() {
                                gmail_reads.insert(job.id);
                            }
                        } else if batch.len() > 1 {
                            // Never retire a mapping on a compound search miss alone.
                            missing.push(job);
                        } else {
                            state.stage(job.id, "gone", None)?;
                            tx.execute("UPDATE events SET stage='skipped',error=NULL WHERE copy_id=? AND stage='pending'", [job.id])?;
                        }
                    }
                    tx.commit()?;
                }
                Err(Error("imap-rejected")) if batch.len() > 1 => {
                    // Some IMAP servers reject compound searches. Only repeat the read-only lookup.
                    batch_size = 1;
                    continue;
                }
                Err(e) => {
                    let e = e.timeout_at("gmail-read-timeout");
                    let tx = state.db.unchecked_transaction()?;
                    for job in batch {
                        state.retry(job, e, self.current_time())?;
                    }
                    tx.commit()?;
                    self.report.incomplete_checks += batch.len();
                    (self.progress)(state, CycleUpdate::Queue(self.names, Some(e)))?;
                    if e.blocks_account() {
                        self.report.account_error = Some(e.0);
                    }
                }
            }
            remaining = rest;
        }

        Ok(gmail_reads)
    }

    async fn apply_naver_events(
        &mut self,
        state: &State,
        source: &mut impl Source,
        dest: &mut impl Destination,
        gmail_reads: &HashSet<i64>,
    ) -> Result<()> {
        let mut stmt = state
        .db
        .prepare("SELECT e.id,e.copy_id,e.action FROM events e JOIN copies c ON c.id=e.copy_id WHERE e.stage='pending' AND c.retry_at<=? ORDER BY e.id")?;
        let events = stmt
            .query_map([self.now], |r| {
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
            self.review(state, source, false).await?;
            if self.report.account_error.is_some() {
                break;
            }
            let Some(job) = state.jobs(&format!("id={copy_id}"), i64::MAX)?.pop() else {
                return Err(Error("state-corrupt"));
            };
            if !self.names.contains(&job.folder) {
                continue;
            }
            let folder = state.folder(&job.folder)?.ok_or(Error("state-corrupt"))?;
            let trash_policy = if action == "read" {
                None
            } else {
                Some(crate::trash::Policy::parse(&action)?)
            };
            let historic = job.stage == "trash_pending" && trash_policy.is_some();
            let mapped = job.stage == "done" || historic;
            if mapped && crate::uidnext::awaiting_trash(state, &folder)? {
                // Only pending (never dispatched) events reach here. Keep them cancellable
                // until discovery verifies the mailbox and we recheck both providers.
                continue;
            }
            if folder.blocked || !mapped {
                state.db.execute(
                    "UPDATE events SET stage='held',error='mapping-unavailable' WHERE id=?",
                    [event_id],
                )?;
                continue;
            }
            if !self.checked_folders.contains(job.folder.as_str()) {
                continue;
            }
            let internal_date = job.internal_date.ok_or(Error("state-corrupt"))?;
            if let Some(policy) = trash_policy {
                if trash_checked >= self.max_copies {
                    continue;
                }
                trash_checked += 1;
                (self.progress)(state, CycleUpdate::Working(Work::NaverTrash))?;
                let eligible = if policy == self.trash_policy {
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
                        tx.execute(
                            "UPDATE events SET stage='skipped',error=NULL WHERE id=?",
                            [event_id],
                        )?;
                        if historic {
                            state.stage(job.id, "held", Some("trash-no-longer-eligible"))?;
                        }
                        tx.commit()?;
                        continue;
                    }
                    Err(e) => {
                        if e.fatal() {
                            return Err(e);
                        }
                        state.retry_event(event_id, &job, e, self.current_time())?;
                        self.report.incomplete_checks += 1;
                        (self.progress)(state, CycleUpdate::Queue(self.names, Some(e)))?;
                        if e.blocks_account() {
                            self.report.account_error = Some(e.0);
                        }
                        continue;
                    }
                }
            } else {
                if !gmail_reads.contains(&job.id) {
                    continue;
                }
                (self.progress)(state, CycleUpdate::Working(Work::NaverRead))?;
            }
            let mut dispatched = false;
            let before_write = || {
                let changed = state.db.execute(
                    "UPDATE events SET stage='in_flight',error=NULL WHERE id=? AND stage='pending'",
                    [event_id],
                )?;
                if changed != 1 {
                    return Err(Error("state-corrupt"));
                }
                dispatched = true;
                Ok(())
            };
            let moving = trash_policy == Some(crate::trash::Policy::Move);
            let write = if moving {
                source
                    .move_to_trash(
                        &job.folder,
                        job.epoch,
                        job.uid,
                        &job.digest,
                        internal_date,
                        before_write,
                    )
                    .await
            } else {
                source
                    .add_seen(
                        &job.folder,
                        job.epoch,
                        job.uid,
                        &job.digest,
                        internal_date,
                        before_write,
                    )
                    .await
            };
            match write {
                Ok(()) => {
                    let tx = state.db.unchecked_transaction()?;
                    tx.execute(
                        "UPDATE events SET stage='done',error=NULL WHERE id=?",
                        [event_id],
                    )?;
                    tx.execute(
                        "UPDATE copies SET stage=CASE WHEN ?2 THEN 'trash_done' ELSE stage END,
                     attempts=0,retry_at=0,error=NULL WHERE id=?1",
                        params![job.id, historic || moving],
                    )?;
                    tx.commit()?;
                    if moving {
                        self.report.moved_to_trash += 1;
                    } else {
                        self.report.read_events += 1;
                    }
                }
                Err(Error("source-missing")) if !dispatched && trash_policy.is_none() => {
                    // A verified absence before STORE ends this read request.
                    state.db.execute(
                        "UPDATE events SET stage='skipped',error='source-missing' WHERE id=?",
                        [event_id],
                    )?;
                }
                Err(e) => {
                    if e.fatal() {
                        return Err(e);
                    }
                    let e = e.timeout_at(if !dispatched {
                        "naver-before-write-timeout"
                    } else if moving {
                        "naver-trash-timeout"
                    } else {
                        "naver-read-timeout"
                    });
                    let cannot_apply = matches!(
                        e.0,
                        "uidvalidity-changed"
                            | "source-missing"
                            | "source-content-changed"
                            | "message-too-large"
                    );
                    if !dispatched && !cannot_apply {
                        state.retry_event(event_id, &job, e, self.current_time())?;
                    } else {
                        let tx = state.db.unchecked_transaction()?;
                        let stage = if dispatched { "uncertain" } else { "held" };
                        self.local_holds += usize::from(!dispatched);
                        tx.execute(
                            "UPDATE events SET stage=?,error=? WHERE id=?",
                            params![stage, e.0, event_id],
                        )?;
                        if trash_policy.is_some() {
                            if dispatched && !moving && !historic {
                                state.set(&format!("read-link:{}", job.operation), "1")?;
                            }
                            state.stage(
                                job.id,
                                "held",
                                Some(if dispatched {
                                    "trash-write-uncertain"
                                } else {
                                    e.0
                                }),
                            )?;
                        }
                        tx.commit()?;
                    }
                    self.report.incomplete_checks += 1;
                    let notice = if dispatched
                        && !e.blocks_account()
                        && !matches!(e.0, "naver-trash-timeout" | "naver-read-timeout")
                    {
                        Error(if moving {
                            "trash-write-uncertain"
                        } else {
                            "read-write-outcome-unknown"
                        })
                    } else {
                        e
                    };
                    (self.progress)(state, CycleUpdate::Queue(self.names, Some(notice)))?;
                    if e.blocks_account() {
                        self.report.account_error = Some(e.0);
                    }
                }
            }
        }

        Ok(())
    }

    fn finish(mut self, state: &State) -> Result<Report> {
        let scope = serde_json::to_string(self.names).map_err(|_| Error("state-corrupt"))?;
        let (unresolved, needs_check): (i64, bool) = state.db.query_row(
        "WITH scope(name) AS (SELECT value FROM json_each(?1)), outstanding(id,needs_check) AS (
                 SELECT id,stage<>'held' OR error IS 'trash-write-uncertain' FROM copies WHERE folder IN (SELECT name FROM scope)
                 AND (stage IN ('held','in_flight','marker_only','retry_requested','linking','label_pending') OR error IS NOT NULL)
                 AND NOT (stage='held' AND (error IS 'existing-mail-in-spam-or-trash' OR error IS 'trash-no-longer-eligible'))
                 UNION ALL SELECT events.copy_id,events.stage<>'held' OR events.error IN ('naver-trash-unavailable','seen-not-permanent')
                    OR (events.error='mapping-unavailable' AND copies.stage IN ('done','trash_pending'))
                 FROM events JOIN copies ON copies.id=events.copy_id
                 WHERE copies.folder IN (SELECT name FROM scope) AND (events.stage IN ('uncertain','held')
                    OR (events.stage='pending' AND events.error IS NOT NULL)))
         SELECT count(DISTINCT id),coalesce(max(needs_check),0) FROM outstanding",
        [scope], |r| Ok((r.get(0)?, r.get(1)?)))?;
        self.report.pending_checks = unresolved as usize;
        self.report.problems = self
            .report
            .incomplete_checks
            .max(self.report.pending_checks);
        if self.report.account_error.is_none()
            && self.report.incomplete_checks == self.local_holds
            && !needs_check
        {
            state.set("last_success", &self.current_time().to_string())?;
            state.set("last_error", "")?;
        } else {
            state.set(
                "last_error",
                self.report
                    .account_error
                    .unwrap_or("cycle-has-pending-problems"),
            )?;
        }
        (self.progress)(state, CycleUpdate::Queue(self.names, None))?;
        Ok(self.report)
    }
}

enum CopyOutcome {
    Inserted,
    Linked,
    Recovered,
}

async fn finish_original<D: Destination>(
    state: &State,
    dest: &mut D,
    job: &Job,
    id: &str,
    source: &[u8],
    label: Option<&str>,
    sent_inbox: bool,
) -> Result<CopyOutcome> {
    dest.label_original(id, source, label, sent_inbox)
        .await
        .map_err(|e| e.timeout_at("gmail-label-timeout"))?;
    state.finish_link(job.id, id)?;
    Ok(CopyOutcome::Linked)
}

// After an APPEND with no marker, only a verified Sent message already delivered into INBOX can finish it.
async fn merged_sent<D: Destination>(
    state: &State,
    dest: &mut D,
    job: &Job,
    raw: &[u8],
    seen: bool,
    label: Option<&str>,
) -> Result<Option<CopyOutcome>> {
    let Some(found) = dest
        .find_original(raw, OriginalLocation::SentInbox)
        .await
        .map_err(|e| e.timeout_at("gmail-original-search-timeout"))?
    else {
        return Ok(None);
    };
    if !found.sent || found.discarded() || !found.matches_source(raw) {
        return Err(Error("existing-original-mismatch"));
    }
    state.reserve_destination(job.id, &found.id, seen, label, "linking")?;
    finish_original(state, dest, job, &found.id, raw, label, true)
        .await
        .map(Some)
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
        dest.complete_copy_label(&crate::recovery::destination_job(state, job)?, &label)
            .await
            .map_err(|e| e.timeout_at("gmail-label-timeout"))?;
        state.finish_copy(job, id)?;
        return Ok(CopyOutcome::Recovered);
    }
    // Ordinary arrivals after activation keep their own identity, even if an older delivery repeats.
    let file = if matches!(job.stage.as_str(), "retry_requested" | "in_flight") {
        state.get(&crate::recovery::file_key(job))?
    } else {
        None
    };
    if file.is_some() && job.stage == "in_flight" {
        // Only the operation marker of the envelope can confirm a previous save.
        return Err(Error("copy-outcome-unknown"));
    }
    let historical = file.is_none()
        && config.gmail_transport == GmailTransport::Imap
        && (job.stage == "retry_requested" || state.is_initial(job, folder.activated)?);
    if job.stage == "in_flight" && config.gmail_transport != GmailTransport::Imap {
        return Err(Error("copy-outcome-unknown"));
    }
    if matches!(
        job.stage.as_str(),
        "in_flight" | "retry_requested" | "linking"
    ) && (job.digest.is_empty() || job.internal_date.is_none())
    {
        return Err(Error("source-content-changed"));
    }
    let Some(mail) = source
        .fetch(&job.folder, job.epoch, job.uid)
        .await
        .map_err(|e| e.timeout_at("naver-fetch-timeout"))?
    else {
        if job.stage == "in_flight" {
            // Respect a manual cleanup on both providers. No mailbox write or replacement APPEND.
            if let Some(receipt) = source
                .trashed_receipt(
                    job.uid,
                    &job.digest,
                    job.internal_date.ok_or(Error("state-corrupt"))?,
                )
                .await?
                && crate::gmail_sent::from_account(&receipt.raw, &config.gmail_account)
                && Some(receipt.internal_date) == job.internal_date
                && hash(&receipt.raw) == job.digest
                && let Some(found) = dest
                    .find_original(&receipt.raw, OriginalLocation::SentTrash)
                    .await?
                && found.sent
                && found.trash
                && !found.deleted
                && found.matches_source(&receipt.raw)
            {
                return Err(Error("existing-mail-in-spam-or-trash"));
            }
            return Err(Error("copy-outcome-unknown"));
        }
        return Err(Error("source-missing"));
    };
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
    }
    // Bind excluded receipts before offering a later manual preview. In
    // particular an epoch-zero mailbox may reuse the UID while we are stopped.
    let exclude = |code| -> Result<CopyOutcome> {
        if matches!(job.stage.as_str(), "pending" | "prepared") {
            state.db.execute(
                "UPDATE copies SET digest=?,internal_date=?,initial_seen=?,stage='held',error=? WHERE id=?",
                params![digest, mail.internal_date, mail.seen, code, job.id],
            )?;
        }
        Err(Error(code))
    };
    if job.internal_date.is_none() && mail.internal_date <= folder.activated {
        return exclude("ambiguous-arrival");
    }
    // Test uniqueness when binding a new source. A later excluded twin also
    // stores its fingerprint, but cannot invalidate this receipt on retry.
    if job.digest.is_empty()
        && state.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM copies WHERE digest=? AND internal_date=? AND id<>?)",
            params![digest, mail.internal_date, job.id],
            |r| r.get::<_, bool>(0),
        )?
    {
        return exclude("ambiguous-arrival");
    }
    let (raw, delivery_digest) = if let Some(expected) = &file {
        let bytes = crate::recovery::envelope(&job.operation, &mail, config.max_message_bytes)?;
        if hash(&bytes) != *expected {
            return Err(Error("source-content-changed"));
        }
        (marked(&bytes, &job.operation)?, expected)
    } else {
        let raw = match marked(&mail.raw, &job.operation) {
            Ok(raw) => raw,
            Err(e) => return exclude(e.0),
        };
        (raw, &digest)
    };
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
            .find_original(&mail.raw, OriginalLocation::Historical)
            .await
            .map_err(|e| e.timeout_at("gmail-original-search-timeout"))?
    {
        if found.discarded() {
            return Err(Error("existing-mail-in-spam-or-trash"));
        }
        if !found.matches_source(&mail.raw) {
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
        return finish_original(
            state,
            dest,
            job,
            &id,
            &mail.raw,
            label.as_deref(),
            !historical,
        )
        .await;
    }
    if job.stage == "in_flight" {
        if !historical && crate::gmail_sent::from_account(&mail.raw, &config.gmail_account) {
            let saved = state.job_label(job.id)?;
            if let Some(outcome) = merged_sent(
                state,
                dest,
                job,
                &mail.raw,
                job.initial_seen,
                saved.as_deref(),
            )
            .await?
            {
                return Ok(outcome);
            }
        }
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
    let before_write = || {
        let changed = state.db.execute(
            "UPDATE copies SET stage='in_flight',error='copy-outcome-unknown',gmail_label=?,initial_seen=?
             WHERE id=? AND stage IN ('prepared','retry_requested')",
            params![name, mail.seen, job.id],
        )?;
        if changed != 1 {
            return Err(Error("state-corrupt"));
        }
        Ok(())
    };
    let delivery = Mail { raw, ..mail };
    let id = match dest
        .insert_with_intent(&delivery, label.as_deref(), before_write)
        .await
    {
        Err(e @ Error("gmail-append-not-sent" | "gmail-append-rejected")) => {
            // Restore permission to send only when this specific APPEND did not
            // store a message. All other failures retain the durable intent.
            let stage = if job.stage == "retry_requested" {
                "retry_requested"
            } else {
                "prepared"
            };
            if state.db.execute(
                "UPDATE copies SET stage=?,error=? WHERE id=? AND stage='in_flight' AND gmail_id IS NULL",
                params![stage, e.0, job.id],
            )? != 1 {
                return Err(Error("state-corrupt"));
            }
            return Err(e);
        }
        Err(
            e @ Error(
                "copy-content-unverified"
                | "copy-outcome-unknown"
                | "incomplete-destination-body"
                | "gmail-appended-lookup-timeout",
            ),
        ) if file.is_none()
            && !historical
            && config.gmail_transport == GmailTransport::Imap
            && crate::gmail_sent::from_account(&mail.raw, &config.gmail_account) =>
        {
            return merged_sent(state, dest, job, &mail.raw, mail.seen, name)
                .await?
                .ok_or(e);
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
            .is_some_and(|raw| owned(raw, &job.operation, delivery_digest))
    {
        return Err(Error("copy-content-unverified"));
    }
    state.finish_observed_copy(job, &id, message.trash)?;
    Ok(CopyOutcome::Inserted)
}

enum Recovery {
    NotFound,
    Complete,
    LabelPending,
}

async fn recover<D: Destination>(state: &State, dest: &mut D, job: &Job) -> Result<Recovery> {
    let target = crate::recovery::destination_job(state, job)?;
    let label = state.job_label(job.id)?;
    let messages = dest
        .reconcile(&target, label.as_deref())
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
        .is_some_and(|raw| owned(raw, &job.operation, &target.digest))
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
    state.finish_observed_copy(job, &message.id, message.trash)?;
    Ok(Recovery::Complete)
}

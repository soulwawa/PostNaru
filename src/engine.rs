use crate::{
    config::{Config, InitialImport, SMART_FOLDERS, mailbox_name},
    error::{Error, Result},
    gmail::{Destination, marked, owned},
    hash,
    source::{Snapshot, Source},
    state::{Job, State},
};
use rusqlite::params;
use serde::Serialize;
use std::{
    cmp::Reverse,
    collections::{BinaryHeap, HashSet},
};

#[derive(Default, Serialize)]
pub struct Report {
    pub copied: usize,
    pub recovered: usize,
    pub read_events: usize,
    pub problems: usize,
}

pub async fn check_identity<D: Destination>(dest: &mut D, config: &Config) -> Result<()> {
    if !dest
        .identity()
        .await?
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

pub struct FolderPreview {
    pub name: String,
    pub snapshot: Snapshot,
    pub unread: usize,
    /// Matches the chosen range before excluding retained delivery history.
    pub in_range: usize,
    pub selected: usize,
    observed_next: u32,
}

pub(crate) async fn boundaries<S: Source>(
    source: &mut S,
    config: &Config,
) -> Result<Vec<FolderPreview>> {
    let mut rows = Vec::new();
    for name in selected_folders(source, config).await? {
        let snapshot = source.snapshot(&name).await?;
        rows.push(FolderPreview {
            name,
            snapshot,
            unread: 0,
            in_range: 0,
            selected: 0,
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
    mut queue: impl FnMut(&FolderPreview, u32, i64) -> Result<bool>,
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
                row.in_range += 1;
                row.selected += usize::from(queue(row, uid, received)?);
                Ok(())
            })
            .await?;
    }
    for Reverse((received, uid, index)) in latest.into_sorted_vec() {
        let row = &mut rows[index];
        row.in_range += 1;
        row.selected += usize::from(queue(row, uid, received)?);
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
    let mut rows = boundaries(source, config).await?;
    scan_initial(
        source,
        &mut rows,
        config.initial_import,
        now,
        |row, uid, _| {
            history.map_or(Ok(true), |state| {
                state.needs_initial_copy(&row.name, row.snapshot.epoch, uid)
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
    activate_with_preview(state, source, config, now, None).await
}

pub(crate) async fn activate_with_preview<S: Source>(
    state: &State,
    source: &mut S,
    config: &Config,
    now: i64,
    approved: Option<&[FolderPreview]>,
) -> Result<()> {
    let tx = state.db.unchecked_transaction()?;
    state.check_retry_activation()?;
    if state.get("active")?.as_deref() == Some("setup") {
        if approved.is_none() {
            return Err(Error("onboarding-confirmation-required"));
        }
        // These stages precede the durable remote-write intent. Keep all dispatched receipts.
        tx.execute(
            "DELETE FROM copies WHERE stage IN ('pending','prepared')",
            [],
        )?;
    }
    let mut rows = boundaries(source, config).await?;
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
                state.enqueue_initial(&row.name, row.snapshot.epoch, uid, received, now)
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
    match state.get("active")?.as_deref() {
        Some("1") => (),
        Some("setup") => return Err(Error("onboarding-confirmation-required")),
        _ => return Err(Error("activation-incomplete")),
    }
    let label = state.copy_label(config)?;
    let copy_label = (!label.is_empty()).then_some(label.as_str());
    check_identity(dest, config).await?;
    state.set("last_cycle", &now.to_string())?;
    state.recover_events()?;
    let mut report = Report::default();
    let auto = config.smart_folders && state.get("smart_folders")?.as_deref() == Some("1");
    let names = if let Some(confirmed) = state.confirmed_folders()? {
        confirmed
    } else if auto {
        selected_folders(source, config).await?
    } else {
        let mut names = config.folders.clone();
        // Upgraded volumes keep their saved scope until an operator explicitly adds a folder.
        if config.smart_folders {
            for name in SMART_FOLDERS.map(mailbox_name) {
                if !names.contains(&name) && state.folder(&name)?.is_some() {
                    names.push(name);
                }
            }
        }
        names
    };
    let mut checked_folders = HashSet::new();
    for name in &names {
        let Some(folder) = state.folder(name)? else {
            if auto && !config.folders.contains(name) {
                // Start a newly observed smart mailbox at its current boundary, like add-folder.
                match add_folder(state, source, name, now).await {
                    Ok(()) => continue,
                    Err(e) if e.fatal() => return Err(e),
                    Err(e) => state.set("last_error", e.0)?,
                }
            }
            report.problems += 1;
            continue;
        };
        if folder.blocked {
            report.problems += 1;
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
            if e.fatal() {
                return Err(e);
            }
            if matches!(e.0, "uidvalidity-changed" | "uidnext-regressed") {
                state
                    .db
                    .execute("UPDATE folders SET blocked=1 WHERE name=?", [name])?;
            }
            state.set("last_error", e.0)?;
            report.problems += 1;
        } else {
            checked_folders.insert(name.as_str());
        }
    }

    let jobs = state.due_copies(&checked_folders, now, max_copies)?;
    let mut dispatched = 0;
    let mut destination_limited = false;
    for job in jobs {
        if !names.contains(&job.folder) {
            continue;
        }
        let result = if job.stage == "in_flight" {
            recover(state, dest, &job)
                .await
                .map(|()| report.recovered += 1)
        } else if !checked_folders.contains(job.folder.as_str()) {
            continue;
        } else if dispatched < max_copies {
            dispatched += 1;
            copy(state, source, dest, config, &job, copy_label)
                .await
                .map(|()| report.copied += 1)
        } else {
            continue;
        };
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
            if stage != "in_flight"
                && matches!(
                    e.0,
                    "uidvalidity-changed"
                        | "source-missing"
                        | "source-content-changed"
                        | "message-too-large"
                        | "ambiguous-arrival"
                        | "non-crlf-mime"
                        | "reserved-header-present"
                )
            {
                state.stage(job.id, "held", Some(e.0))?;
            }
            state.retry(&job, e, now)?;
            report.problems += 1;
            if matches!(
                e.0,
                "authentication" | "permission" | "rate-limit" | "capacity"
            ) {
                destination_limited = true;
                break;
            }
        }
    }

    for job in state.jobs("stage='done'", now)? {
        if destination_limited {
            break;
        }
        if !names.contains(&job.folder) {
            continue;
        }
        match dest
            .get(
                job.gmail_id.as_deref().ok_or(Error("state-corrupt"))?,
                false,
            )
            .await
        {
            Ok(Some(message)) if Some(&message.id) == job.gmail_id.as_ref() => {
                state.observe(&job, message.seen, message.trash, now)?
            }
            Ok(Some(_)) => return Err(Error("gmail-id-mismatch")),
            Ok(None) => state.stage(job.id, "gone", None)?,
            Err(e) => {
                state.retry(&job, e, now)?;
                report.problems += 1;
                if matches!(
                    e.0,
                    "authentication" | "permission" | "rate-limit" | "capacity"
                ) {
                    break;
                }
            }
        }
    }

    let mut stmt = state
        .db
        .prepare("SELECT id,copy_id FROM events WHERE stage='pending' ORDER BY id")?;
    let events = stmt
        .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    drop(stmt);
    for (event_id, copy_id) in events {
        let Some(job) = state.jobs(&format!("id={copy_id}"), i64::MAX)?.pop() else {
            return Err(Error("state-corrupt"));
        };
        if !names.contains(&job.folder) {
            continue;
        }
        let folder = state.folder(&job.folder)?.ok_or(Error("state-corrupt"))?;
        if folder.blocked || job.stage != "done" {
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
        // Anything after this commit may have reached IMAP; never replay on restart.
        state
            .db
            .execute("UPDATE events SET stage='in_flight' WHERE id=?", [event_id])?;
        match source
            .add_seen(&job.folder, job.epoch, job.uid, &job.digest, internal_date)
            .await
        {
            Ok(()) => {
                state.db.execute(
                    "UPDATE events SET stage='done',error=NULL WHERE id=?",
                    [event_id],
                )?;
                report.read_events += 1;
            }
            Err(e) => {
                let stage = if matches!(
                    e.0,
                    "uidvalidity-changed" | "source-missing" | "source-content-changed"
                ) {
                    "held"
                } else {
                    "uncertain"
                };
                state.db.execute(
                    "UPDATE events SET stage=?,error=? WHERE id=?",
                    params![stage, e.0, event_id],
                )?;
                report.problems += 1;
            }
        }
    }
    let scope = serde_json::to_string(&names).map_err(|_| Error("state-corrupt"))?;
    let unresolved: i64 = state.db.query_row(
        "WITH scope(name) AS (SELECT value FROM json_each(?1))
         SELECT (SELECT count(*) FROM copies WHERE folder IN (SELECT name FROM scope)
                 AND (stage IN ('held','in_flight') OR error IS NOT NULL))
              + (SELECT count(*) FROM events JOIN copies ON copies.id=events.copy_id
                 WHERE copies.folder IN (SELECT name FROM scope) AND events.stage IN ('uncertain','held'))",
        [scope], |r| r.get(0))?;
    report.problems = report.problems.max(unresolved as usize);
    if report.problems == 0 {
        state.set("last_success", &now.to_string())?;
        state.set("last_error", "")?;
    } else {
        state.set("last_error", "cycle-has-pending-problems")?;
    }
    Ok(report)
}

async fn copy<S: Source, D: Destination>(
    state: &State,
    source: &mut S,
    dest: &mut D,
    config: &Config,
    job: &Job,
    name: Option<&str>,
) -> Result<()> {
    let folder = state.folder(&job.folder)?.ok_or(Error("state-corrupt"))?;
    if folder.blocked {
        return Err(Error("uidvalidity-changed"));
    }
    let mail = source
        .fetch(&job.folder, job.epoch, job.uid)
        .await?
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
    state.db.execute(
        "UPDATE copies SET stage='prepared',digest=?,initial_seen=?,internal_date=? WHERE id=?",
        params![digest, mail.seen, mail.internal_date, job.id],
    )?;
    let label = match name {
        Some(name) => Some(dest.label(name).await?),
        None => None,
    };
    // Recovery must verify the label requested at dispatch, even after a settings change.
    state.db.execute(
        "UPDATE copies SET stage='in_flight',error='copy-outcome-unknown',gmail_label=? WHERE id=?",
        params![name, job.id],
    )?;
    let id = dest.insert(&raw, mail.seen, label.as_deref()).await?;
    let message = dest
        .get(&id, true)
        .await?
        .ok_or(Error("copy-verification-missing"))?;
    if message.id != id
        || !message
            .raw
            .as_ref()
            .is_some_and(|raw| owned(raw, &job.operation, &digest))
    {
        return Err(Error("copy-content-unverified"));
    }
    state.finish_copy(job, &id)
}

async fn recover<D: Destination>(state: &State, dest: &mut D, job: &Job) -> Result<()> {
    let label: Option<String> = state.db.query_row(
        "SELECT gmail_label FROM copies WHERE id=?",
        [job.id],
        |row| row.get(0),
    )?;
    let messages = dest.reconcile(job, label.as_deref()).await?;
    if messages.len() != 1 {
        return Err(Error("copy-outcome-unknown"));
    }
    let message = &messages[0];
    if !message
        .raw
        .as_ref()
        .is_some_and(|raw| owned(raw, &job.operation, &job.digest))
    {
        return Err(Error("copy-content-unverified"));
    }
    state.finish_copy(job, &message.id)
}

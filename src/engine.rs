use crate::{
    config::{Config, InitialImport},
    error::{Error, Result},
    gmail::{Destination, marked, owned},
    hash,
    source::Source,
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
    if state.folder(name)?.is_some() {
        return Err(Error("folder-already-active"));
    }
    let snapshot = source.snapshot(name).await?;
    state.add_folder(name, snapshot.epoch, snapshot.next_uid, now)
}

pub async fn activate<S: Source>(
    state: &State,
    source: &mut S,
    config: &Config,
    now: i64,
) -> Result<()> {
    let tx = state.db.unchecked_transaction()?;
    if state.get("active")?.as_deref() != Some("0") {
        return Err(Error("state-already-exists"));
    }
    let mut boundaries = Vec::with_capacity(config.folders.len());
    for name in &config.folders {
        let boundary = source.snapshot(name).await?;
        state.add_folder(name, boundary.epoch, boundary.next_uid, now)?;
        boundaries.push((name, boundary));
    }
    let earliest = match config.initial_import {
        InitialImport::NewOnly => None,
        InitialImport::Count(_) => Some(i64::MIN),
        InitialImport::Days(days) => Some(now.saturating_sub(i64::from(days) * 86_400)),
        InitialImport::Since(timestamp) => Some(timestamp),
    };
    if let Some(earliest) = earliest.filter(|&t| t <= now) {
        // Keep only the newest N across all folders. Date selections stream straight to SQLite.
        let mut latest = BinaryHeap::new();
        for (index, &(name, boundary)) in boundaries.iter().enumerate() {
            if boundary.exists == 0 || boundary.next_uid <= 1 {
                continue;
            }
            let observed_next = source
                .history(name, boundary, |uid, received| {
                    if uid == 0 || uid >= boundary.next_uid {
                        return Err(Error("invalid-source-uids"));
                    }
                    if !(earliest..=now).contains(&received) {
                        return Ok(());
                    }
                    if let InitialImport::Count(n) = config.initial_import {
                        latest.push(Reverse((received, uid, index)));
                        if latest.len() > n as usize {
                            latest.pop();
                        }
                    } else {
                        state.enqueue_initial(name, boundary.epoch, uid, received, now)?;
                    }
                    Ok(())
                })
                .await?;
            let folder = state.folder(name)?.ok_or(Error("state-corrupt"))?;
            state.observe_uidnext(&folder, observed_next)?;
        }
        for Reverse((received, uid, index)) in latest.into_sorted_vec() {
            let (name, boundary) = boundaries[index];
            state.enqueue_initial(name, boundary.epoch, uid, received, now)?;
        }
    }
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
    check_identity(dest, config).await?;
    state.set("last_cycle", &now.to_string())?;
    state.recover_events()?;
    let mut report = Report::default();
    let mut checked_folders = HashSet::new();
    for name in &config.folders {
        let Some(folder) = state.folder(name)? else {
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
        if !config.folders.contains(&job.folder) {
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
            copy(state, source, dest, config, &job)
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
        if !config.folders.contains(&job.folder) {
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
        if !config.folders.contains(&job.folder) {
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
    let unresolved:i64=state.db.query_row("SELECT (SELECT count(*) FROM copies WHERE stage IN ('held','in_flight') OR error IS NOT NULL) + (SELECT count(*) FROM events WHERE stage IN ('uncertain','held'))",[],|r|r.get(0))?;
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
    let name = config.copy_label();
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

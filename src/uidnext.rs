//! Naver sometimes reports a lower UIDNEXT after the last message moves to Trash.
//! Recover only a verified removal. An epoch change or reuse of a known UID is still a stop.
use crate::{
    error::{Error, Result},
    hash,
    source::{Snapshot, Source},
    state::{Folder, State},
};
use rusqlite::{Connection, Transaction, params};
use std::collections::HashSet;

const REGRESSED: Error = Error("uidnext-regressed");

fn number(state: &State, key: &str) -> Result<Option<u32>> {
    state
        .get(key)?
        .map(|s| s.parse().map_err(|_| Error("state-corrupt")))
        .transpose()
}

/// Only a gap recorded by verify() below the discovery cursor can recover.
pub(crate) fn awaiting_trash(state: &State, folder: &Folder) -> Result<bool> {
    let name = &folder.name;
    Ok(folder.blocked
        && folder.epoch == 0
        && state
            .get(&format!("folder-block-reason:{name}"))?
            .as_deref()
            == Some(REGRESSED.0)
        && number(state, &format!("uidnext-low:{name}"))?
            .is_some_and(|low| (1..folder.next_uid).contains(&low)))
}

pub(crate) fn check_reuse(
    db: &Connection,
    folder: &Folder,
    uids: &[u32],
    ceiling: u32,
) -> Result<()> {
    for &uid in uids {
        if uid < ceiling
            && db.query_row(
                "SELECT EXISTS(SELECT 1 FROM copies WHERE folder=? AND epoch=? AND uid=?)",
                params![folder.name, folder.epoch, uid],
                |row| row.get::<_, bool>(0),
            )?
        {
            return Err(Error("source-uid-reused"));
        }
    }
    Ok(())
}

pub(crate) async fn prepare_setup(
    state: &State,
    tx: &Transaction<'_>,
    source: &mut impl Source,
    name: &str,
    snapshot: Snapshot,
) -> Result<()> {
    let Some(folder) = state.folder(name)? else {
        return Ok(());
    };
    if let Some(recovery) = verify(state, source, &folder, snapshot).await? {
        recovery.apply(tx, &folder)?;
    }
    // Reset and re-adding a folder can advance the cursor without running enqueue.
    let ceiling = number(state, &format!("uidnext-trash-overlap:{name}"))?.unwrap_or(0);
    let end = snapshot.next_uid.min(ceiling);
    if end > folder.next_uid {
        let uids = source
            .uids(name, folder.epoch, folder.next_uid, end - 1)
            .await?;
        check_reuse(tx, &folder, &uids, ceiling)?;
    }
    Ok(())
}

pub(crate) struct Recovery {
    floor: u32,
    next: u32,
    ceiling: u32,
    observed: u32,
}

impl Recovery {
    // Called in the same transaction as setup, or after the running worker's read-only checks.
    pub fn apply(&self, tx: &Transaction<'_>, folder: &Folder) -> Result<()> {
        let name = &folder.name;
        tx.execute(
            "UPDATE folders SET next_uid=?,blocked=0 WHERE name=?",
            params![self.next, name],
        )?;
        for (key, value) in [
            ("uidnext-high-water", self.observed),
            ("uidnext-trash-overlap", self.ceiling),
        ] {
            tx.execute(
                "INSERT OR REPLACE INTO meta(key,value) VALUES(?,?)",
                params![format!("{key}:{name}"), value.to_string()],
            )?;
        }
        tx.execute(
            "DELETE FROM meta WHERE key IN (?,?)",
            params![
                format!("folder-block-reason:{name}"),
                format!("uidnext-low:{name}")
            ],
        )?;
        // Only expedite a read-only reconciliation of an existing delivery intent.
        tx.execute(
            "UPDATE copies SET retry_at=0
            WHERE folder=? AND epoch=0 AND uid>=? AND uid<? AND stage='in_flight'",
            params![name, self.floor, folder.next_uid],
        )?;
        Ok(())
    }
}

pub(crate) async fn verify<S: Source>(
    state: &State,
    source: &mut S,
    folder: &Folder,
    snapshot: Snapshot,
) -> Result<Option<Recovery>> {
    let name = &folder.name;
    if snapshot.epoch != folder.epoch {
        return Err(Error("uidvalidity-changed"));
    }
    if folder.blocked
        && (folder.epoch != 0
            || state
                .get(&format!("folder-block-reason:{name}"))?
                .as_deref()
                != Some(REGRESSED.0))
    {
        return Err(Error("uidvalidity-changed"));
    }
    let low_key = format!("uidnext-low:{name}");
    let previous_low = number(state, &low_key)?;
    let floor = previous_low
        .unwrap_or(snapshot.next_uid)
        .min(snapshot.next_uid);
    if floor >= folder.next_uid {
        return if folder.blocked {
            Err(REGRESSED)
        } else {
            Ok(None)
        };
    }
    if folder.epoch != 0
        || floor == 0
        || number(state, &format!("uidnext-high-water:{name}"))?.unwrap_or(folder.next_uid)
            != folder.next_uid
    {
        return Err(REGRESSED);
    }
    // Persist the observed gap even if the receipt appears after a restart or a newer arrival.
    if previous_low != Some(floor) {
        state.set(&low_key, &floor.to_string())?;
    }
    let first = (floor - 1).max(1);
    let records = {
        let mut stmt = state.db.prepare(
            "SELECT uid,digest,internal_date,stage FROM copies
             WHERE folder=? AND epoch=0 AND uid>=? AND uid<? ORDER BY uid",
        )?;
        stmt.query_map(params![name, first, folder.next_uid], |row| {
            Ok((
                row.get::<_, u32>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<i64>>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
    };
    if records.last().is_none_or(|r| r.0 != folder.next_uid - 1) {
        return Err(REGRESSED);
    }
    // The preceding UID may predate onboarding. Check its presence without opening that mail.
    // No UID from the removed interval may be present, even if UIDNEXT increased meanwhile.
    let uids = source.uids(name, 0, first, folder.next_uid - 1).await?;
    if (floor > 1 && (snapshot.exists == 0 || uids != [floor - 1]))
        || (floor == 1 && (!uids.is_empty() || (snapshot.next_uid == 1 && snapshot.exists != 0)))
    {
        return Err(REGRESSED);
    }
    let mut reassigned = HashSet::new();
    for (uid, digest, date, stage) in records {
        let date = date.ok_or(REGRESSED)?;
        if digest.is_empty() {
            return Err(REGRESSED);
        }
        if uid < floor {
            // A missing Gmail copy does not invalidate a verified Naver predecessor.
            if !matches!(stage.as_str(), "done" | "gone" | "file_saved")
                || !source
                    .fetch(name, 0, uid)
                    .await?
                    .is_some_and(|m| m.internal_date == date && hash(&m.raw) == digest)
            {
                return Err(REGRESSED);
            }
            continue;
        }
        if !matches!(
            stage.as_str(),
            "done" | "trash_done" | "in_flight" | "held" | "file_saved"
        ) {
            return Err(REGRESSED);
        }
        if !source
            .trashed_receipt(uid, &digest, date)
            .await?
            .is_some_and(|m| m.internal_date == date && hash(&m.raw) == digest)
        {
            // A confirmed MOVE may have been assigned a different destination UID.
            let confirmed: bool = stage == "trash_done" && state.db.query_row(
                "SELECT EXISTS(SELECT 1 FROM copies c JOIN events e ON c.id=e.copy_id
                  WHERE c.folder=?1 AND c.epoch=0 AND c.uid=?2 AND e.action='trash-move' AND e.stage='done'
                  AND NOT EXISTS(SELECT 1 FROM copies other WHERE other.id<>c.id
                    AND other.digest=c.digest AND other.internal_date=c.internal_date))",
                params![name, uid], |row| row.get(0))?;
            if !confirmed || !reassigned.insert((date, digest)) {
                return Err(REGRESSED);
            }
        }
    }
    if !reassigned.is_empty() {
        let trash = source.trash_name().await?;
        if trash == *name {
            return Err(REGRESSED);
        }
        let before = source.snapshot(&trash).await?;
        let dates = reassigned.iter().map(|key| key.0).collect();
        let matches = source
            .receipt_counts(&trash, before.epoch, &dates, || Ok(()))
            .await?;
        if reassigned.iter().any(|key| matches.get(key) != Some(&1)) {
            return Err(REGRESSED);
        }
        let originals = source.receipt_counts(name, 0, &dates, || Ok(())).await?;
        if reassigned.iter().any(|key| originals.contains_key(key))
            || source.snapshot(&trash).await? != before
        {
            return Err(REGRESSED);
        }
    }
    if source.snapshot(name).await? != snapshot {
        return Err(REGRESSED);
    }
    let ceiling = number(state, &format!("uidnext-trash-overlap:{name}"))?
        .unwrap_or(0)
        .max(folder.next_uid);
    Ok(Some(Recovery {
        floor,
        next: snapshot.next_uid.min(folder.next_uid),
        ceiling,
        observed: snapshot.next_uid,
    }))
}

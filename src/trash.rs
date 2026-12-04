use crate::{
    config::Config,
    engine,
    error::{Error, Result},
    gmail::{Destination, matches_original, original_message_id, owned},
    hash,
    source::Source,
    state::{Job, State},
};
use rusqlite::{OptionalExtension, params};
use std::collections::{BTreeMap, HashSet};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Policy {
    #[default]
    Keep,
    IfRead,
    MarkRead,
    Move,
}

impl Policy {
    pub(crate) const ALL: [Self; 4] = [Self::Keep, Self::IfRead, Self::MarkRead, Self::Move];
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Keep => "그대로 두기 (기본)",
            Self::IfRead => "Gmail에서 읽었을 때만 읽음으로 표시",
            Self::MarkRead => "네이버에서 항상 읽음으로 표시",
            Self::Move => "네이버도 휴지통으로 이동",
        }
    }
    pub(crate) fn key(self) -> &'static str {
        match self {
            Self::Keep => "keep",
            Self::IfRead => "trash-if-read",
            Self::MarkRead => "trash-read",
            Self::Move => "trash-move",
        }
    }
    pub(crate) fn short_label(self) -> &'static str {
        match self {
            Self::Keep => "네이버 원본 유지",
            Self::IfRead => "Gmail 읽음만 반영",
            Self::MarkRead => "네이버도 읽음 표시",
            Self::Move => "네이버도 휴지통",
        }
    }
    pub(crate) fn description(self) -> &'static str {
        match self {
            Self::Keep => "Gmail 휴지통으로 옮기면 네이버 원본의 위치와 읽음 상태는 그대로입니다.",
            Self::IfRead => {
                "Gmail 휴지통의 메일이 읽음 상태일 때만 네이버 원본을 읽음으로 표시합니다."
            }
            Self::MarkRead => {
                "Gmail 휴지통으로 옮기면 읽음 여부와 관계없이 네이버 원본을 읽음으로 표시합니다."
            }
            Self::Move => "Gmail 휴지통으로 옮기면 네이버 원본도 네이버 휴지통으로 옮깁니다.",
        }
    }
    pub(crate) fn parse(key: &str) -> Result<Self> {
        Self::ALL
            .into_iter()
            .find(|p| p.key() == key)
            .ok_or(Error("state-corrupt"))
    }
    pub(crate) fn saved_choice(state: &State) -> Result<Option<Self>> {
        state
            .get("trash_policy")?
            .as_deref()
            .map(Self::parse)
            .transpose()
    }
    pub(crate) fn saved(state: &State) -> Result<Self> {
        Ok(Self::saved_choice(state)?.unwrap_or_default())
    }
    pub(crate) fn applies(self, gmail_seen: bool) -> bool {
        match self {
            Self::Keep => false,
            Self::IfRead => gmail_seen,
            Self::MarkRead | Self::Move => true,
        }
    }
}

#[derive(Clone, Default)]
pub struct Settings {
    pub policy: Policy,
    // Consent covers these exact receipts and Gmail IDs, not the result of a later search.
    pub(crate) approved: Option<Vec<Target>>,
}

impl Settings {
    pub(crate) fn approved_count(&self) -> usize {
        self.approved.as_ref().map_or(0, Vec::len)
    }
    pub(crate) fn redirected_from_import(&self, folder: &str) -> usize {
        self.approved
            .iter()
            .flatten()
            .filter(|item| item.from_import && item.folder == folder)
            .count()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Target {
    folder: String,
    epoch: u32,
    uid: u32,
    date: i64,
    digest: String,
    gmail_id: String,
    from_import: bool,
}

#[derive(Clone, Copy)]
pub(crate) struct PreviewProgress {
    pub task: &'static str,
    /// Finished candidates and the total to compare. The total is unknown during discovery.
    pub counts: Option<(usize, usize)>,
}

impl PreviewProgress {
    pub const START: Self = Self {
        task: "Gmail 휴지통 목록 조회",
        counts: None,
    };
}

pub(crate) async fn preview<S: Source, D: Destination>(
    source: &mut S,
    dest: &mut D,
    config: &Config,
    history: Option<&State>,
    mut progress: impl FnMut(PreviewProgress),
) -> Result<Vec<Target>> {
    let inventory = dest.trash_ids(None).await?;
    if inventory.is_empty() || config.trash.policy == Policy::Keep {
        return Ok(Vec::new());
    }
    progress(PreviewProgress {
        task: "네이버 대조 대상 조회",
        counts: None,
    });
    let mut candidates = BTreeMap::new();
    if let Some(state) = history {
        let known = "(stage IN ('done','trash_done','trash_pending')
            OR (stage='held' AND error IN ('existing-mail-in-spam-or-trash','trash-no-longer-eligible')))
            AND NOT EXISTS (SELECT 1 FROM events e WHERE e.copy_id=copies.id AND e.stage IN ('in_flight','uncertain'))";
        for job in state.jobs(known, i64::MAX)? {
            if !config.folders.contains(&job.folder)
                || job
                    .gmail_id
                    .as_ref()
                    .is_some_and(|id| !inventory.contains(id))
                || state
                    .folder(&job.folder)?
                    .is_none_or(|f| f.blocked || f.epoch != job.epoch)
                || job.digest.is_empty()
            {
                continue;
            }
            if let Some(date) = job.internal_date {
                candidates.insert((job.folder.clone(), job.epoch, job.uid), (date, Some(job)));
            }
        }
    }
    for (folder, epoch, uid, date) in engine::new_trash_candidates(source, config, history).await? {
        candidates
            .entry((folder, epoch, uid))
            .or_insert((date, None));
    }
    let total = candidates.len();
    let mut unique = BTreeMap::<String, Option<Target>>::new();
    for (index, ((folder, epoch, uid), (date, job))) in candidates.into_iter().enumerate() {
        let mut checking = |task| {
            progress(PreviewProgress {
                task,
                counts: Some((index, total)),
            })
        };
        checking("네이버 원문 조회");
        let mail = match source.fetch(&folder, epoch, uid).await {
            Ok(Some(mail)) => mail,
            Ok(None)
            | Err(Error("uidvalidity-changed" | "source-missing" | "message-too-large")) => {
                continue;
            }
            Err(e) => return Err(e),
        };
        if mail.internal_date != date {
            continue;
        }
        let digest = hash(&mail.raw);
        if job.as_ref().is_some_and(|j| j.digest != digest) {
            continue;
        }
        let gmail_id = if let Some(id) = job.as_ref().and_then(|j| j.gmail_id.clone()) {
            id
        } else {
            let Some(header) = original_message_id(&mail.raw) else {
                continue;
            };
            checking("Gmail에서 같은 메일 검색");
            let ids = dest.trash_ids(Some(header)).await?;
            if ids.len() != 1 {
                continue;
            }
            ids.into_iter().next().ok_or(Error("gmail-id-mismatch"))?
        };
        if !inventory.contains(&gmail_id) {
            continue;
        }
        if let Some(state) = history {
            let owner: Option<i64> = state
                .db
                .query_row("SELECT id FROM copies WHERE gmail_id=?", [&gmail_id], |r| {
                    r.get(0)
                })
                .optional()?;
            if owner.is_some() && owner != job.as_ref().map(|j| j.id) {
                continue;
            }
        }
        checking("Gmail 휴지통 원문 조회");
        let found = match dest.trash_message(&gmail_id).await {
            Ok(Some(found)) => found,
            Ok(None) | Err(Error("message-too-large")) => continue,
            Err(e) => return Err(e),
        };
        if !found.trash
            || found.id != gmail_id
            || !found.raw.as_deref().is_some_and(|raw| {
                matches_original(raw, &mail.raw)
                    || job
                        .as_ref()
                        .is_some_and(|j| owned(raw, &j.operation, &digest))
            })
        {
            continue;
        }
        let apply = config.trash.policy.applies(found.seen)
            && (config.trash.policy == Policy::Move || !mail.seen);
        let target = apply.then(|| Target {
            folder,
            epoch,
            uid,
            date,
            digest,
            gmail_id: gmail_id.clone(),
            from_import: job.is_none(),
        });
        unique
            .entry(gmail_id)
            .and_modify(|slot| *slot = None)
            .or_insert(target);
    }
    progress(PreviewProgress {
        task: "대조 완료",
        counts: Some((total, total)),
    });
    Ok(unique.into_values().flatten().collect())
}

// Called inside the same activation transaction as scope and delivery receipts.
pub(crate) fn save(
    state: &State,
    config: &Config,
    baseline: &HashSet<String>,
    now: i64,
) -> Result<()> {
    let policy = config.trash.policy;
    state.cancel_pending_trash()?;
    state.set("trash_policy", policy.key())?;
    state
        .db
        .execute("UPDATE copies SET trash_state=0 WHERE trash_state<>0", [])?;
    if !baseline.is_empty() {
        let ids = serde_json::to_string(baseline).map_err(|_| Error("state-corrupt"))?;
        state.db.execute(
            "UPDATE copies SET trash_state=1 WHERE gmail_id IN (SELECT value FROM json_each(?))",
            [ids],
        )?;
    }
    for item in config.trash.approved.iter().flatten() {
        if policy == Policy::Keep
            || !config.folders.contains(&item.folder)
            || !baseline.contains(&item.gmail_id)
        {
            return Err(Error("trash-preview-changed"));
        }
        let changed = state.db.execute(
            "UPDATE copies SET gmail_id=?4,digest=?5,trash_state=1,error=NULL,retry_at=0,
              stage=CASE WHEN stage='done' THEN 'done' ELSE 'trash_pending' END
             WHERE folder=?1 AND epoch=?2 AND uid=?3 AND internal_date=?6 AND (digest='' OR digest=?5)
               AND (stage IN ('done','trash_done','pending','prepared') OR (stage='held' AND error IN ('existing-mail-in-spam-or-trash','trash-no-longer-eligible')))
               AND (gmail_id IS NULL OR gmail_id=?4) AND NOT EXISTS
               (SELECT 1 FROM copies x WHERE x.gmail_id=?4 AND (x.folder<>?1 OR x.epoch<>?2 OR x.uid<>?3))",
            params![item.folder,item.epoch,item.uid,item.gmail_id,item.digest,item.date])?;
        if changed != 1 {
            return Err(Error("trash-preview-changed"));
        }
        state.db.execute("INSERT INTO events(copy_id,created,action) SELECT id,?4,?5 FROM copies WHERE folder=?1 AND epoch=?2 AND uid=?3",
            params![item.folder,item.epoch,item.uid,now,policy.key()])?;
    }
    Ok(())
}

/// Re-read both mailboxes before applying a queued decision. A restored message is ineligible.
pub(crate) async fn eligible<S: Source, D: Destination>(
    source: &mut S,
    dest: &mut D,
    job: &Job,
    policy: Policy,
) -> Result<bool> {
    let id = job.gmail_id.as_deref().ok_or(Error("state-corrupt"))?;
    let Some(found) = dest.trash_message(id).await? else {
        return Ok(false);
    };
    if found.id != id || !found.trash || !policy.applies(found.seen) {
        return Ok(false);
    }
    let Some(mail) = source.fetch(&job.folder, job.epoch, job.uid).await? else {
        return Ok(false);
    };
    Ok(Some(mail.internal_date) == job.internal_date
        && hash(&mail.raw) == job.digest
        && (policy == Policy::Move || !mail.seen)
        && found.raw.as_deref().is_some_and(|raw| {
            owned(raw, &job.operation, &job.digest) || matches_original(raw, &mail.raw)
        }))
}

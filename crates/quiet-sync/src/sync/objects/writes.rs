use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use toasty::create;
use tokio::time::{Instant, sleep};

use super::*;
use crate::db::{
    Database,
    models::{ObjectEdge, User},
};
use crate::{config::Storage, storage::StorageError};

const HOUR: i64 = 3_600_000;

#[derive(Default)]
pub(in crate::sync) struct Traffic {
    active: Mutex<HashSet<String>>,
}

impl Traffic {
    pub(super) fn claim(self: &Arc<Self>, keys: Vec<String>) -> Result<Option<Active>> {
        let mut active = self.active.lock().map_err(|_| Error::Internal)?;
        if keys.iter().any(|key| active.contains(key)) {
            return Ok(None);
        }
        active.extend(keys.iter().cloned());
        Ok(Some(Active {
            traffic: self.clone(),
            keys,
        }))
    }
}

pub(super) struct Active {
    traffic: Arc<Traffic>,
    keys: Vec<String>,
}

impl Drop for Active {
    fn drop(&mut self) {
        if let Ok(mut active) = self.traffic.active.lock() {
            for key in &self.keys {
                active.remove(key);
            }
        }
    }
}

struct Item {
    key: ObjectKey,
    frame: Frame,
    edges: Vec<(String, Kind)>,
}

pub(in crate::sync) async fn upload(
    s: &SyncService,
    p: &Principal,
    frames: Vec<Frame>,
) -> Result<()> {
    let transferred = frames.iter().map(|frame| frame.body.len() as i64).sum();
    write(s, p, frames, transferred).await
}

/// A server-generated restore commit consumes storage, but transfers no bytes from the client.
pub(in crate::sync) async fn upload_restore(
    s: &SyncService,
    p: &Principal,
    frame: Frame,
) -> Result<()> {
    write(s, p, vec![frame], 0).await
}

async fn write(s: &SyncService, p: &Principal, frames: Vec<Frame>, transferred: i64) -> Result<()> {
    if frames.is_empty() {
        return Ok(());
    }
    let user = p.user_id.as_str();
    let mut items = Vec::<Item>::new();
    for frame in frames {
        let edges = frame.validate()?;
        if let Some(existing) = items.iter().find(|item| item.frame.sha == frame.sha) {
            if existing.frame.kind != frame.kind || existing.frame.body != frame.body {
                return Err(Error::BadObject);
            }
            continue;
        }
        items.push(Item {
            key: ObjectKey::new(user, &frame.sha)?,
            frame,
            edges,
        });
    }

    let until = Instant::now() + Duration::from_secs(2);
    let (existing, _active) = loop {
        if let Some(found) = reserve(s, p, &items, transferred).await? {
            break found;
        }
        if Instant::now() >= until {
            return Err(Error::Unavailable);
        }
        sleep(Duration::from_millis(40)).await;
    };

    let mut result = Ok(());
    for item in items {
        let attempt = publish(s, user, &item, existing.get(&item.frame.sha)).await;
        result = result.and(attempt);
    }
    result
}

async fn reserve(
    s: &SyncService,
    p: &Principal,
    items: &[Item],
    transferred: i64,
) -> Result<Option<(HashMap<String, Object>, Active)>> {
    let user = p.user_id.as_str();
    let shas: Vec<_> = items.iter().map(|item| item.frame.sha.clone()).collect();
    s.db.write_checked(Some(user), async |tx| {
        require_session(tx, p).await?;
        let rows = find(tx, user, &shas).await?;
        let mut keys = Vec::new();
        let mut insert = Object::create_many();
        let mut added = 0;
        let time = now();
        for item in items {
            if let Some(row) = rows.get(&item.frame.sha) {
                if row.state == "ready" {
                    continue;
                }
                if row.state != "writing" || !matches!(s.config.storage, Storage::S3(_)) {
                    return Ok(None);
                }
                if row.kind != item.frame.kind.as_str()
                    || row.size_bytes != item.frame.body.len() as i64
                {
                    return Err(Error::BadObject);
                }
                keys.push(row.storage_key.clone());
                continue;
            }
            keys.push(item.key.as_str().to_owned());
            let size = item.frame.body.len() as i64;
            added += size;
            insert = insert.item(create!(Object {
                user_id: user,
                sha: &item.frame.sha,
                kind: item.frame.kind.as_str(),
                size_bytes: size,
                state: "writing",
                storage_key: item.key.as_str(),
                protect_until: 0,
                changed_at: time,
            }));
        }
        // Claim keys before committing the reservation. Cancellation hands unfinished rows to recovery.
        let Some(active) = s.traffic.claim(keys)? else {
            return Ok(None);
        };
        // Charge the original frame lengths only once the batch can proceed. Lock retries have no side effects.
        let hourly = s
            .config
            .limits
            .max_upload_per_hour
            .filter(|_| transferred > 0);
        if added > 0 || hourly.is_some() {
            let owner = User::filter_by_user_id(user).get(tx).await?;
            let limit = s.auth.effective_quota(&owner)?;
            if added > 0
                && added > limit.unwrap_or(i64::MAX) - owner.used_bytes - owner.reserved_bytes
            {
                return Err(Error::Quota);
            }
            if let Some(limit) = hourly {
                let hour = time / HOUR;
                let used = if owner.upload_hour == hour {
                    owner.upload_bytes
                } else {
                    0
                };
                if transferred > limit - used {
                    return Err(Error::RateLimited(
                        ((HOUR - time % HOUR + 999) / 1000) as u64,
                    ));
                }
                sql::statement(
                    "UPDATE users SET reserved_bytes = reserved_bytes + $1, upload_hour = $2,
                     upload_bytes = $3 WHERE user_id = $4",
                )
                .bind(added)
                .bind(hour)
                .bind(used + transferred)
                .bind(user)
                .exec(tx)
                .await?;
            } else {
                sql::statement(
                    "UPDATE users SET reserved_bytes = reserved_bytes + $1 WHERE user_id = $2",
                )
                .bind(added)
                .bind(user)
                .exec(tx)
                .await?;
            }
        }
        insert.exec(tx).await?;
        if !rows.is_empty() {
            protect(tx, user, &shas, &s.config).await?;
        }
        Ok(Some((rows, active)))
    })
    .await
}

async fn publish(
    s: &SyncService,
    user: &str,
    item: &Item,
    existing: Option<&Object>,
) -> Result<()> {
    let size = item.frame.body.len() as i64;
    let key = match existing {
        Some(row) if row.state == "ready" => return compare(s, row, &item.frame).await,
        Some(row) => metadata(row)?.0,
        None => item.key.clone(),
    };
    // Retrying an abandoned S3 upload uses the original conditional PUT. A late writer may have won.
    match s.store.write(&key, item.frame.body.to_vec()).await {
        Ok(()) => {}
        Err(StorageError::AlreadyExists) => {
            compare(s, existing.ok_or(Error::Unavailable)?, &item.frame).await?;
        }
        Err(error) => return Err(error.into()),
    }
    finish(
        &s.db,
        &s.config,
        user,
        &item.frame.sha,
        &key,
        size,
        Some(&item.edges),
    )
    .await
}

async fn compare(s: &SyncService, row: &Object, frame: &Frame) -> Result<()> {
    let old = load(s, row).await?;
    if old.kind != frame.kind || old.body != frame.body {
        return Err(Error::BadObject);
    }
    Ok(())
}

/// None means recovery confirmed that no bytes remain. An empty edge list represents a valid leaf.
pub(super) async fn finish(
    db: &Database,
    config: &Config,
    user: &str,
    sha: &str,
    key: &ObjectKey,
    size: i64,
    edges: Option<&[(String, Kind)]>,
) -> Result<()> {
    db.write_checked(Some(user), async |tx| {
        let time = now();
        let changed = if edges.is_some() {
            sql::statement("UPDATE objects SET state = 'ready', changed_at = $1, protect_until = $2
                WHERE user_id = $3 AND sha = $4 AND storage_key = $5 AND state = 'writing' AND size_bytes = $6")
                .bind(time).bind(deadline(config, time)).bind(user).bind(sha).bind(key.as_str()).bind(size).exec(tx).await?
        } else {
            sql::statement("DELETE FROM objects WHERE user_id = $1 AND sha = $2 AND storage_key = $3
                AND state = 'writing' AND size_bytes = $4")
                .bind(user).bind(sha).bind(key.as_str()).bind(size).exec(tx).await?
        };
        if changed != 1 {
            return Err(Error::Unavailable);
        }
        let mut ordinal = 0_i64;
        for chunk in edges.unwrap_or_default().chunks(180) {
            let mut insert = ObjectEdge::create_many();
            for (target, kind) in chunk {
                insert = insert.item(create!(ObjectEdge {
                    user_id: user,
                    source_sha: sha,
                    ordinal: ordinal,
                    target_sha: target,
                    target_kind: kind.as_str(),
                }));
                ordinal += 1;
            }
            insert.exec(tx).await?;
        }
        let used = if edges.is_some() { size } else { 0 };
        sql::statement("UPDATE users SET reserved_bytes = reserved_bytes - $1,
            used_bytes = used_bytes + $2, pending_bytes = pending_bytes + $2 WHERE user_id = $3")
            .bind(size).bind(used).bind(user).exec(tx).await?;
        Ok(())
    }).await
}

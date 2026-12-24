//! Mark unreachable objects under the user's exclusive lock. Storage I/O starts only after the mark commits.

mod graph;
#[cfg(test)]
mod tests;

use serde::Serialize;
use toasty::sql;

use super::{Error, Result, SyncService};
use crate::{
    auth::{self, Principal, now, require_session},
    storage::ObjectKey,
};

const BATCH: usize = 128;

#[derive(Default, Serialize)]
pub(super) struct Report {
    pub(super) objects: i64,
    pub(super) bytes: i64,
}

impl Report {
    fn add(&mut self, size: i64) {
        self.objects += 1;
        self.bytes += size;
    }
}

struct Candidate {
    key: ObjectKey,
    sha: String,
    size: i64,
    pending: bool,
    deleting: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scope {
    All,
    Pending,
    Retry,
}

pub(super) async fn collect(
    s: &SyncService,
    user: &str,
    pending_only: bool,
    actor: Option<&Principal>,
) -> Result<Report> {
    if let Some(p) = actor {
        if p.user_id != user {
            return Err(auth::Error::Forbidden.into());
        }
        s.auth.expires(p).await?;
    }
    let scope = if pending_only {
        Scope::Pending
    } else {
        Scope::All
    };
    run(s, user, scope, actor).await
}

/// Resume previously authorized deletions only. Never infer authorization from the age of a row.
pub(super) async fn recover(s: &SyncService) -> Result<()> {
    let users =
        s.db.read(async |conn| {
            sql::query("SELECT DISTINCT user_id FROM objects WHERE state = 'deleting'")
                .exec(conn)
                .await
        })
        .await?;
    let mut result = Ok(());
    for row in users {
        let user = row.as_record_unwrap()[0].as_str().ok_or(Error::Internal)?;
        let attempt = run(s, user, Scope::Retry, None).await;
        result = result.and(attempt.map(|_| ()));
    }
    result
}

pub(super) async fn preview(db: &crate::db::Database, user: &str) -> Result<Report> {
    let mut report = Report::default();
    for item in graph::candidates(db, user, Scope::All, true, now()).await? {
        report.add(item.size);
    }
    Ok(report)
}

async fn run(
    s: &SyncService,
    user: &str,
    scope: Scope,
    actor: Option<&Principal>,
) -> Result<Report> {
    // A second sweep would retry the same deleting keys during storage I/O. Only collectors wait here.
    let _collector = s.collectors.get(user).lock_owned().await;
    let mut report = Report::default();
    loop {
        let batch = {
            let _guard = s.gc_lock(user).write_owned().await;
            let time = now();
            let batch = graph::candidates(&s.db, user, scope, false, time).await?;
            if batch.is_empty() {
                return Ok(report);
            }
            s.db.write_checked(Some(user), async |tx| {
                if let Some(p) = actor {
                    require_session(tx, p).await?;
                }
                for item in batch.iter().filter(|item| !item.deleting) {
                    let count = sql::statement(
                        "UPDATE objects SET state = 'deleting', changed_at = $1
                         WHERE user_id = $2 AND sha = $3 AND storage_key = $4
                           AND state = 'ready' AND protect_until <= $1 AND active_heads = 0",
                    )
                    .bind(time)
                    .bind(user)
                    .bind(&item.sha)
                    .bind(item.key.as_str())
                    .exec(tx)
                    .await?;
                    if count != 1 {
                        return Err(Error::Internal);
                    }
                }
                Ok(())
            })
            .await?;
            batch
        };
        // Release the snapshot lock before storage I/O so uploads and reads can proceed.
        let last = batch.len() < BATCH;
        for item in batch {
            if let Err(error) = s.store.purge(&item.key).await {
                tracing::warn!(%error, "Object deletion unconfirmed, retaining its usage");
                return Err(error.into());
            }
            if settle(s, user, &item).await? {
                report.add(item.size);
            }
        }
        if last {
            return Ok(report);
        }
    }
}

async fn settle(s: &SyncService, user: &str, item: &Candidate) -> Result<bool> {
    s.db.write_checked(Some(user), async |tx| {
        let deleted = sql::statement(
            "DELETE FROM objects WHERE user_id = $1 AND sha = $2 AND storage_key = $3 AND state = 'deleting'"
        ).bind(user).bind(&item.sha).bind(item.key.as_str()).exec(tx).await?;
        if deleted == 0 {
            return Ok(false);
        }
        let pending = if item.pending { item.size } else { 0 };
        sql::statement(
            "UPDATE users SET used_bytes = used_bytes - $1, pending_bytes = pending_bytes - $2 WHERE user_id = $3"
        ).bind(item.size).bind(pending).bind(user).exec(tx).await?;
        Ok(true)
    }).await
}

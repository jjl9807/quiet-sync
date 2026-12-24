//! Operations that outlive a device session. All destructive work can resume from database state.

use std::time::Duration;

use axum::{
    Json,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::{Value, json};
use toasty::sql;
use tokio::time::{Instant, MissedTickBehavior, interval_at, sleep_until};

use super::{Device, Error, Payload, Result, SyncService, export, gc, history, objects};
use crate::{
    auth::{self, now},
    db::{Database, models::User},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Confirmation {
    confirm: bool,
}

pub(super) async fn delete_account(
    State(s): State<SyncService>,
    Device(p): Device,
    Payload(body): Payload,
) -> Result<Response> {
    if !body.trim_ascii_start().starts_with(b"{")
        || !serde_json::from_slice::<Confirmation>(&body)?.confirm
    {
        return Err(Error::Invalid);
    }
    s.auth.mark_deleting(&p.user_id, Some(&p)).await?;
    s.cleanup.notify_one();
    let mut response = (StatusCode::ACCEPTED, Json(json!({"state":"deleting"}))).into_response();
    s.auth.set_cookie(&mut response, "quiet_session", "")?;
    Ok(response)
}

impl SyncService {
    /// Operator deletion is available even when self-service deletion is disabled.
    pub async fn delete_user(&self, user: &str) -> auth::Result<Value> {
        self.auth.mark_deleting(user, None).await?;
        let removed = match cleanup(self, user).await {
            Ok(done) => done,
            Err(error) => {
                tracing::warn!(%error, "Account deletion will resume during maintenance");
                false
            }
        };
        Ok(json!({"user_id": user, "state": if removed {"deleted"} else {"deleting"}}))
    }

    pub async fn collect(&self, id: Option<&str>, dry_run: bool) -> auth::Result<Value> {
        if dry_run {
            return preview_gc(&self.db, id).await;
        }
        collect_accounts(&self.db, id, Some(self)).await
    }
}

/// A dry run needs only a consistent view of metadata. No object store is opened offline.
pub async fn preview_gc(db: &Database, id: Option<&str>) -> auth::Result<Value> {
    collect_accounts(db, id, None).await
}

async fn collect_accounts(
    db: &Database,
    id: Option<&str>,
    service: Option<&SyncService>,
) -> auth::Result<Value> {
    let users = match id {
        Some(id) => vec![
            db.read(async |conn| User::filter_by_user_id(id).first().exec(conn).await)
                .await?
                .ok_or(auth::Error::NotFound)?,
        ],
        None => db.read(async |conn| User::all().exec(conn).await).await?,
    };
    let mut totals = gc::Report::default();
    let mut failed = false;
    for user in users {
        let id = &user.user_id;
        let attempt = async {
            if let Some(s) = service {
                let report = gc::collect(s, id, false, None).await?;
                if user.state == "deleting" {
                    finalize(s, id).await?;
                }
                Ok(report)
            } else {
                gc::preview(db, id).await
            }
        }
        .await;
        match attempt {
            Ok(report) => {
                totals.objects += report.objects;
                totals.bytes = totals
                    .bytes
                    .checked_add(report.bytes)
                    .ok_or(auth::Error::Internal)?;
            }
            Err(error) => {
                failed = true;
                tracing::error!(%error, "Could not finish garbage collection for an account");
            }
        }
    }
    if failed {
        return Err(auth::Error::Unavailable);
    }
    Ok(json!({"dry_run":service.is_none(), "objects":totals.objects, "bytes":totals.bytes}))
}

// Stop accepting reads first, then drain in-flight transfers. Keep login identities reserved until every physical object is accounted for.
async fn cleanup(s: &SyncService, user: &str) -> Result<bool> {
    export::remove_user(s, user).await?;
    {
        let _guard = s.gc_lock(user).write_owned().await;
        s.db.write_checked(Some(user), async |tx| {
            let owner = User::filter_by_user_id(user).get(tx).await?;
            if owner.state != "deleting" {
                return Err(Error::Conflict);
            }
            for statement in [
                "DELETE FROM library_commits WHERE user_id = $1",
                "DELETE FROM library_paths WHERE user_id = $1",
                "DELETE FROM libraries WHERE user_id = $1",
                "UPDATE objects SET active_heads = 0 WHERE user_id = $1 AND active_heads > 0",
                "UPDATE users SET current_bytes = 0 WHERE user_id = $1",
            ] {
                sql::statement(statement).bind(user).exec(tx).await?;
            }
            Ok::<_, Error>(())
        })
        .await?;
    }
    gc::collect(s, user, false, None).await?;
    finalize(s, user).await
}

async fn finalize(s: &SyncService, user: &str) -> Result<bool> {
    let _guard = s.gc_lock(user).write_owned().await;
    s.db.write_checked(Some(user), async |tx| {
        let ready = sql::query(
            "SELECT user_id FROM users WHERE user_id = $1 AND state = 'deleting'
            AND used_bytes = 0 AND reserved_bytes = 0
            AND NOT EXISTS (SELECT 1 FROM objects WHERE user_id = $1)
            AND NOT EXISTS (SELECT 1 FROM libraries WHERE user_id = $1)
            AND NOT EXISTS (SELECT 1 FROM exports WHERE user_id = $1)",
        )
        .bind(user)
        .exec(tx)
        .await?;
        if ready.is_empty() {
            return Ok(false);
        }
        for statement in [
            "DELETE FROM pair_codes WHERE user_id = $1",
            "DELETE FROM pair_keys WHERE user_id = $1",
            "DELETE FROM sessions WHERE user_id = $1",
            "DELETE FROM external_identities WHERE user_id = $1",
            "DELETE FROM local_accounts WHERE user_id = $1",
            "DELETE FROM users WHERE user_id = $1 AND state = 'deleting'",
        ] {
            sql::statement(statement).bind(user).exec(tx).await?;
        }
        Ok(true)
    })
    .await
}

async fn sweep(s: &SyncService, scheduled: bool) -> Result<()> {
    let users =
        s.db.read(async |conn| {
            if scheduled {
                User::all().exec(conn).await
            } else {
                User::filter(User::fields().state().eq("deleting"))
                    .exec(conn)
                    .await
            }
        })
        .await?;
    let time = now();
    for user in users {
        if s.stop.has_changed().unwrap_or(true) {
            break;
        }
        let id = &user.user_id;
        let result = if user.state == "deleting" {
            cleanup(s, id).await.map(|_| ())
        } else {
            async {
                history::maintain(s, id, time).await?;
                gc::collect(s, id, false, None).await?;
                Ok(())
            }
            .await
        };
        if let Err(error) = result {
            tracing::warn!(%error, "Could not finish account maintenance");
        }
    }
    Ok(())
}

pub(super) async fn run(s: &SyncService) {
    let mut stop = s.stop.clone();
    let interval = Duration::from_secs(s.config.data.gc_interval_hours as u64 * 3600);
    let mut deadline = Instant::now();
    let minute = Duration::from_secs(60);
    let mut uploads = interval_at(Instant::now() + minute, minute);
    uploads.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        if let Err(error) = gc::recover(s).await {
            tracing::warn!(%error, "Could not resume object deletion");
        }
        let scheduled = Instant::now() >= deadline;
        if let Err(error) = sweep(s, scheduled).await {
            tracing::warn!(%error, "Could not list accounts for maintenance");
        }
        if scheduled {
            deadline = Instant::now() + interval;
        }
        tokio::select! {
            biased;
            _ = stop.changed() => return,
            _ = uploads.tick() => {
                if let Err(error) = objects::recover_pending(s).await {
                    tracing::warn!(%error, "Could not finish pending uploads");
                }
            },
            _ = sleep_until(deadline) => {},
            _ = s.cleanup.notified() => {},
        }
    }
}

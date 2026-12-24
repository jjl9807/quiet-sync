//! Export jobs pin immutable snapshots until the archive has been durably published.

mod download;
mod package;
#[cfg(test)]
mod tests;
mod worker;

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, Weak},
};

use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::get,
};
use serde::Deserialize;
use serde_json::{Value, json};
use toasty::{create, sql};
use tokio::sync::{Notify, RwLock};
use uuid::Uuid;

use super::{Device, Error, Payload, Result, SyncService};
use crate::{
    auth::{digest, now, require_session, token},
    db::models::Export,
    storage::ObjectKey,
};

pub(super) use download::download_routes;
pub(super) use worker::{remove_user, run};

#[derive(Default)]
pub(super) struct Exports {
    wake: Notify,
    tickets: Mutex<HashMap<String, download::Ticket>>,
    leases: Mutex<HashMap<String, Weak<RwLock<()>>>>,
}

impl Exports {
    // A slow browser must not delay GC of unrelated sync objects.
    fn lease(&self, user: &str) -> Result<Arc<RwLock<()>>> {
        let mut leases = self.leases.lock().map_err(|_| Error::Internal)?;
        if let Some(lock) = leases.get(user).and_then(Weak::upgrade) {
            return Ok(lock);
        }
        leases.retain(|_, lock| lock.strong_count() > 0);
        let lock = Arc::new(RwLock::new(()));
        leases.insert(user.to_owned(), Arc::downgrade(&lock));
        Ok(lock)
    }
}

pub(super) fn routes() -> Router<SyncService> {
    Router::new()
        .route("/v1/me/export", get(list).post(start))
        .route("/v1/me/export/{id}", get(detail))
        .route("/api/exports", get(list).post(start))
        .route("/api/exports/{id}", get(detail))
}

fn ready(row: &Export) -> bool {
    row.state == "ready" && row.expires_at.is_some_and(|expiry| expiry > now())
}

fn status(row: &Export, url: Option<String>) -> Value {
    let state = if row.state == "ready" && !ready(row) {
        "expired"
    } else {
        &row.state
    };
    json!({
        "id":row.export_id,"history":row.history,"status":state,"created":row.created_at,
        "ready":row.ready_at,"expires":row.expires_at,"bytes":row.bytes.unwrap_or(0),
        "files":row.files.unwrap_or(0),"url":url,
    })
}

#[derive(Deserialize)]
struct Request {
    history: bool,
    tz_offset: Option<i32>,
}

async fn start(
    State(s): State<SyncService>,
    Device(p): Device,
    Payload(body): Payload,
) -> Result<(StatusCode, Json<Value>)> {
    let input: Request = serde_json::from_slice(&body)?;
    if input.tz_offset.is_some_and(|n| !(-840..=840).contains(&n)) {
        return Err(Error::Invalid);
    }
    let user = &p.user_id;
    let row = s.db.write_checked(Some(user), async |tx| {
        require_session(tx, &p).await?;
        let f = Export::fields();
        let running = Export::filter(f.user_id().eq(user).and(f.state().eq("running")));
        if let Some(job) = running.first().exec(tx).await? {
            return Ok::<_, Error>(job);
        }
        let id = format!("x_{}", Uuid::new_v4().simple());
        let job = create!(Export {
            user_id: user, export_id: &id, state: "running", history: input.history,
            tz_offset: input.tz_offset, created_at: now(),
        }).exec(tx).await?;
        sql::statement(
            "INSERT INTO export_roots (user_id,export_id,library_id,library_name,seq,commit_sha)
             SELECT user_id,$1,library_id,name,head_seq,head_sha FROM libraries
             WHERE user_id=$2 AND deleted_at IS NULL"
        ).bind(&id).bind(user).exec(tx).await?;
        if input.history {
            sql::statement(
                "INSERT INTO export_roots (user_id,export_id,library_id,library_name,seq,commit_sha)
                 SELECT l.user_id,$1,l.library_id,l.name,c.seq,c.commit_sha
                 FROM libraries l JOIN library_commits c ON c.user_id=l.user_id AND c.library_id=l.library_id
                 WHERE l.user_id=$2 AND l.deleted_at IS NULL AND c.seq < l.head_seq"
            ).bind(&id).bind(user).exec(tx).await?;
        }
        Ok(job)
    }).await?;
    s.exports.wake.notify_one();
    Ok((StatusCode::ACCEPTED, Json(status(&row, None))))
}

async fn list(State(s): State<SyncService>, Device(p): Device) -> Result<Json<Value>> {
    let rows =
        s.db.read(async |conn| {
            let fields = Export::fields();
            Export::filter(fields.user_id().eq(&p.user_id))
                .order_by(fields.created_at().desc())
                .limit(10)
                .exec(conn)
                .await
        })
        .await?;
    Ok(Json(
        json!({"exports":rows.iter().map(|e| status(e,None)).collect::<Vec<_>>()}),
    ))
}

async fn detail(
    State(s): State<SyncService>,
    Device(p): Device,
    Path(id): Path<String>,
) -> Result<Json<Value>> {
    if id.contains('\0') {
        return Err(Error::NotFound);
    }
    let user = &p.user_id;
    s.db.write_checked(Some(user), async |tx| {
        require_session(tx, &p).await?;
        let row = Export::filter_by_user_id_and_export_id(user, &id)
            .first().exec(tx).await?.ok_or(Error::NotFound)?;
        let url = if ready(&row) {
            let raw = token("");
            sql::statement(
                "UPDATE exports SET download_digest=$1, consumed_at=NULL WHERE user_id=$2 AND export_id=$3"
            ).bind(digest("export", &raw)).bind(user).bind(&id).exec(tx).await?;
            Some(format!("{}v1/exports/{id}/{raw}", s.config.server.public_url))
        } else {
            None
        };
        Ok(Json(status(&row, url)))
    }).await
}

fn archive_key(row: &Export) -> Result<ObjectKey> {
    let stored = row.archive_key.as_deref().ok_or(Error::Unavailable)?;
    Ok(ObjectKey::stored_archive(
        &row.user_id,
        &row.export_id,
        stored,
    )?)
}

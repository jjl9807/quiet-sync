//! Immutable objects are reserved per user, written outside a transaction, then published with their edges.

mod recovery;
mod writes;

#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use toasty::{Executor, sql};

use super::{
    Device, Error, Payload, Result, SyncService,
    model::{self, Frame, Kind},
};
use crate::{
    auth::{Principal, now, require_session},
    config::Config,
    db::models::Object,
    storage::ObjectKey,
};

pub(super) use recovery::recover;
pub(super) use recovery::recover_pending;
pub(super) use writes::{Traffic, upload, upload_restore};

const MIME: &str = "application/octet-stream";
const KIND: &str = "quiet-object";
const BATCH_BYTES: i64 = 16 * 1024 * 1024;

pub(super) fn routes() -> Router<SyncService> {
    Router::new()
        .route("/v1/objects/{sha}", get(download).put(put))
        .route("/v1/objects/missing", post(missing))
        .route("/v1/objects/batch", post(batch))
        .route("/v1/objects/upload", post(upload_batch))
}

async fn put(
    State(s): State<SyncService>,
    Device(p): Device,
    Path(sha): Path<String>,
    headers: HeaderMap,
    Payload(body): Payload,
) -> Result<Json<Value>> {
    let mut kinds = headers.get_all(KIND).iter();
    let kind = kinds
        .next()
        .and_then(|value| value.to_str().ok())
        .ok_or(Error::Invalid)?;
    if kinds.next().is_some() {
        return Err(Error::Invalid);
    }
    let kind = Kind::parse(kind)?;
    upload(&s, &p, vec![Frame { sha, kind, body }]).await?;
    Ok(Json(json!({})))
}

async fn upload_batch(
    State(s): State<SyncService>,
    Device(p): Device,
    Payload(body): Payload,
) -> Result<Json<Value>> {
    upload(&s, &p, model::frames(body)?).await?;
    Ok(Json(json!({})))
}

async fn download(
    State(s): State<SyncService>,
    Device(p): Device,
    Path(sha): Path<String>,
) -> Result<Response> {
    if !model::valid_sha(&sha) {
        return Err(Error::Invalid);
    }
    let frame = read(&s, &p.user_id, &sha).await?.ok_or(Error::NotFound)?;
    Ok((
        [
            (header::CONTENT_TYPE.as_str(), MIME),
            (KIND, frame.kind.as_str()),
        ],
        frame.body,
    )
        .into_response())
}

#[derive(Deserialize)]
struct Query {
    shas: Vec<String>,
}

fn ids(body: Bytes) -> Result<Vec<String>> {
    let Query { shas } = serde_json::from_slice(&body)?;
    if shas.len() > 1000 || !shas.iter().all(|sha| model::valid_sha(sha)) {
        return Err(Error::Invalid);
    }
    Ok(shas)
}

async fn batch(
    State(s): State<SyncService>,
    Device(p): Device,
    Payload(body): Payload,
) -> Result<Response> {
    let shas = ids(body)?;
    let rows =
        s.db.read(async |conn| find(conn, &p.user_id, &shas).await)
            .await?;
    let mut data = Vec::new();
    let mut used = 0;
    for sha in &shas {
        let Some(row) = rows.get(sha).filter(|row| row.state == "ready") else {
            continue;
        };
        if used > 0 && row.size_bytes > BATCH_BYTES - used {
            break;
        }
        let frame = load(&s, row).await?;
        used += row.size_bytes;
        frame.append_to(&mut data);
    }
    Ok(([(header::CONTENT_TYPE, MIME)], data).into_response())
}

async fn missing(
    State(s): State<SyncService>,
    Device(p): Device,
    Payload(body): Payload,
) -> Result<Json<Value>> {
    let shas = ids(body)?;
    let found =
        s.db.write_checked(Some(&p.user_id), async |tx| {
            require_session(tx, &p).await?;
            let rows = find(tx, &p.user_id, &shas).await?;
            protect(tx, &p.user_id, &shas, &s.config).await?;
            Ok::<_, Error>(
                rows.into_values()
                    .filter(|row| row.state == "ready")
                    .map(|row| row.sha)
                    .collect::<HashSet<_>>(),
            )
        })
        .await?;
    let missing: Vec<_> = shas.into_iter().filter(|id| !found.contains(id)).collect();
    Ok(Json(json!({"missing":missing})))
}

async fn find(
    conn: &mut dyn Executor,
    user: &str,
    shas: &[String],
) -> toasty::Result<HashMap<String, Object>> {
    if shas.is_empty() {
        return Ok(HashMap::new());
    }
    let fields = Object::fields();
    let rows = Object::filter(
        fields
            .user_id()
            .eq(user)
            .and(fields.sha().in_list(shas.to_vec())),
    )
    .exec(conn)
    .await?;
    Ok(rows.into_iter().map(|row| (row.sha.clone(), row)).collect())
}

fn deadline(config: &Config, time: i64) -> i64 {
    time.saturating_add(config.data.upload_protection_hours * 3_600_000)
}

async fn protect(
    tx: &mut dyn Executor,
    user: &str,
    shas: &[String],
    config: &Config,
) -> Result<()> {
    if shas.is_empty() {
        return Ok(());
    }
    let slots = (3..3 + shas.len())
        .map(|i| format!("${i}"))
        .collect::<Vec<_>>()
        .join(",");
    let mut query = sql::statement(format!(
        "UPDATE objects SET protect_until = $1 WHERE user_id = $2 AND state = 'ready'
         AND protect_until < $1 AND sha IN ({slots})"
    ))
    .bind(deadline(config, now()))
    .bind(user);
    for id in shas {
        query = query.bind(id);
    }
    query.exec(tx).await?;
    Ok(())
}

async fn ready(s: &SyncService, user: &str, sha: &str) -> Result<Option<Object>> {
    let row =
        s.db.read(async |conn| {
            Object::filter_by_user_id_and_sha(user, sha)
                .first()
                .exec(conn)
                .await
        })
        .await?;
    Ok(row.filter(|row| row.state == "ready"))
}

pub(super) async fn verify_size(
    s: &SyncService,
    user: &str,
    sha: &str,
    kind: Kind,
    size: i64,
) -> Result<bool> {
    let Some(row) = ready(s, user, sha).await? else {
        return Ok(false);
    };
    let (key, stored) = metadata(&row)?;
    if kind != stored || size != row.size_bytes {
        return Err(Error::BadObject);
    }
    s.store.verify_size(&key, size as u64).await?;
    Ok(true)
}

pub(super) async fn read(s: &SyncService, user: &str, sha: &str) -> Result<Option<Frame>> {
    match ready(s, user, sha).await? {
        Some(row) => load(s, &row).await.map(Some),
        _ => Ok(None),
    }
}

fn metadata(row: &Object) -> Result<(ObjectKey, Kind)> {
    let key = ObjectKey::from_stored(&row.user_id, &row.sha, &row.storage_key)?;
    let kind = Kind::parse(&row.kind).map_err(|_| Error::Unavailable)?;
    let limit = if kind == Kind::Blob {
        model::MAX_BLOB
    } else {
        model::MAX_META
    };
    if !(0..=limit as i64).contains(&row.size_bytes) {
        return Err(Error::Unavailable);
    }
    Ok((key, kind))
}

async fn load(s: &SyncService, row: &Object) -> Result<Frame> {
    let (key, kind) = metadata(row)?;
    s.store.verify_size(&key, row.size_bytes as u64).await?;
    let body = s.store.read(&key).await?;
    if body.len() as i64 != row.size_bytes || model::hash(kind, &body) != row.sha {
        return Err(Error::Unavailable);
    }
    Ok(Frame {
        sha: row.sha.clone(),
        kind,
        body: body.into(),
    })
}

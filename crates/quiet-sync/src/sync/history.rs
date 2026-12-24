//! Read retained versions and manage history without rewriting commit objects.

mod retention;

#[cfg(test)]
mod tests;

use axum::{
    Json, Router,
    extract::{Path, Query, State, rejection::QueryRejection},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use toasty::sql;
use toasty_core::stmt::Value as SqlValue;

use super::{Device, Error, Head, Payload, Result, SyncService, library, model, space};
use crate::{
    config::History,
    db::models::{Library, LibraryCommit},
};
use retention::Policy;

pub(super) fn routes() -> Router<SyncService> {
    Router::new()
        .route("/v1/libraries/{id}/log", get(log))
        .route("/v1/libraries/{id}/history", post(versions))
        .route("/v1/libraries/{id}/restore", post(restore))
        .route("/v1/libraries/{id}/history/clear", post(clear))
}

#[derive(Deserialize)]
struct Page {
    before: Option<i64>,
    limit: Option<i64>,
}

async fn log(
    State(s): State<SyncService>,
    Device(p): Device,
    Path(id): Path<String>,
    page: std::result::Result<Query<Page>, QueryRejection>,
) -> Result<Json<Value>> {
    let Query(page) = page.map_err(|_| Error::Invalid)?;
    let head = library::head(&s, &p.user_id, &id).await?;
    let limit = page.limit.unwrap_or(100).clamp(1, 500) as usize;
    let before = page.before.unwrap_or(i64::MAX);
    let rows =
        s.db.read(async |conn| {
            let f = LibraryCommit::fields();
            LibraryCommit::filter(
                f.user_id()
                    .eq(&p.user_id)
                    .and(f.library_id().eq(&id))
                    .and(f.seq().lt(before))
                    .and(f.seq().le(head.seq)),
            )
            .order_by(f.seq().desc())
            .limit(limit)
            .exec(conn)
            .await
        })
        .await?;
    let commits: Vec<_> = rows
        .into_iter()
        .map(|row| {
            json!({
                "seq": row.seq, "commit": row.commit_sha, "parent": row.parent_sha,
                "time": row.authored_at.max(0), "device_name": row.device_name, "message": row.message
            })
        })
        .collect();
    Ok(Json(json!({"commits": commits})))
}

#[derive(Deserialize)]
struct HistoryOf {
    path: String,
}

async fn versions(
    State(s): State<SyncService>,
    Device(p): Device,
    Path(id): Path<String>,
    Payload(body): Payload,
) -> Result<Json<Value>> {
    let HistoryOf { path } = serde_json::from_slice(&body)?;
    if path.is_empty() || path.contains('\0') || path.encode_utf16().count() > 4096 {
        return Err(Error::Invalid);
    }
    library::head(&s, &p.user_id, &id).await?;
    let rows =
        s.db.read(async |conn| {
            sql::query(
                "SELECT c.commit_sha, v.file_sha, v.size_bytes, c.authored_at, c.device_name
             FROM library_paths p JOIN file_versions v USING (user_id, library_id, path_id)
             JOIN library_commits c USING (user_id, library_id, seq)
             WHERE p.user_id = $1 AND p.library_id = $2 AND p.path_key = $3 AND p.path = $4
             ORDER BY v.seq DESC LIMIT 501",
            )
            .bind(&p.user_id)
            .bind(&id)
            .bind(library::index::path_key(&path))
            .bind(&path)
            .exec(conn)
            .await
        })
        .await?;
    let mut versions = Vec::new();
    for (i, row) in rows.iter().take(500).enumerate() {
        let row = row.as_record_unwrap();
        // Keep the commit that first introduced the content, even if its storage layout later changed.
        if rows
            .get(i + 1)
            .is_some_and(|next| next.as_record_unwrap()[1] == row[1])
        {
            continue;
        }
        let (SqlValue::I64(size), SqlValue::I64(time)) = (&row[2], &row[3]) else {
            return Err(Error::Internal);
        };
        versions.push(json!({
            "commit": row[0].as_str(), "sha": row[1].as_str(), "size": size,
            "time": (*time).max(0), "device_name": row[4].as_str()
        }));
    }
    Ok(Json(json!({"versions": versions})))
}

#[derive(Deserialize)]
struct Restore {
    commit: String,
}

async fn restore(
    State(s): State<SyncService>,
    Device(p): Device,
    Path(id): Path<String>,
    Payload(body): Payload,
) -> Result<Json<Head>> {
    let input: Restore = serde_json::from_slice(&body)?;
    if !model::valid_sha(&input.commit) {
        return Err(Error::Invalid);
    }
    library::restore(&s, &p, &id, &input.commit).await
}

async fn clear(
    State(s): State<SyncService>,
    Device(p): Device,
    Path(id): Path<String>,
    Payload(body): Payload,
) -> Result<Json<Value>> {
    let before = retention::cutoff(&body)?;
    let row = library::load(&s, &p.user_id, &id).await?;
    retention::prune(&s, &row, Policy::Manual(&p, before)).await?;
    Ok(Json(space::summary(&s, &p.user_id).await?))
}

pub(super) async fn maintain(s: &SyncService, user: &str, time: i64) -> Result<()> {
    let _guard = s.gc_lock(user).read_owned().await;
    let rows =
        s.db.read(async |conn| {
            Library::filter(Library::fields().user_id().eq(user))
                .exec(conn)
                .await
        })
        .await?;
    for row in rows {
        let result = match row.purge_at {
            Some(deadline) if deadline <= time => library::expire(s, &row, time).await,
            None if s.config.data.history != History::Forever => {
                retention::prune(s, &row, Policy::Automatic(time)).await
            }
            _ => continue,
        };
        // A concurrent restore, purge or publication invalidates this pass for the library.
        match result {
            Ok(()) | Err(Error::Conflict | Error::NotFound) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

//! Library metadata and conditional publication for Quiet protocol 4.

pub(super) mod index;
mod trash;

#[cfg(test)]
mod tests;

use axum::{
    Json, Router,
    extract::{Path, Query, State, rejection::QueryRejection},
    http::StatusCode,
    routing::{delete, get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use toasty::{Executor, create, sql};
use uuid::Uuid;

use super::{Device, Error, Head, Payload, Result, SyncService, graph, model, objects};
use crate::{
    auth::{Principal, now, require_session},
    db::models::{Library, LibraryCommit},
};

pub(super) fn routes() -> Router<SyncService> {
    Router::new()
        .route("/v1/libraries", get(list).post(create))
        .route(
            "/v1/libraries/{id}",
            get(show).patch(rename).delete(trash::remove),
        )
        .route("/v1/libraries/{id}/undelete", post(trash::undelete))
        .route("/v1/libraries/{id}/purge", post(trash::purge))
        .route("/api/libraries", get(list))
        .route("/api/libraries/{id}", delete(trash::remove))
        .route("/api/libraries/{id}/undelete", post(trash::undelete))
        .route("/api/libraries/{id}/purge", post(trash::purge))
        .route("/v1/libraries/{id}/head", get(get_head).post(move_head))
        .route("/v1/libraries/{id}/commit", post(commit))
}

fn summary(library: &Library) -> Value {
    let mut value = json!({
        "id": library.library_id, "name": library.name, "format": library.format,
        "head": library.head_sha, "created": library.created_at, "updated": library.updated_at,
        "bytes": library.bytes, "files": library.files,
    });
    if let Some(deleted) = library.deleted_at {
        value["deleted"] = deleted.into();
        value["purge_at"] = json!(library.purge_at);
    }
    value
}

#[derive(Deserialize)]
struct List {
    deleted: Option<String>,
}

async fn list(
    State(s): State<SyncService>,
    Device(p): Device,
    query: std::result::Result<Query<List>, QueryRejection>,
) -> Result<Json<Value>> {
    let Query(query) = query.map_err(|_| Error::Invalid)?;
    let deleted = query.deleted.as_deref() == Some("1");
    let libraries =
        s.db.read(async |conn| summaries(conn, &p.user_id, deleted).await)
            .await?;
    Ok(Json(json!({"libraries": libraries})))
}

pub(super) async fn summaries(
    tx: &mut dyn Executor,
    user: &str,
    deleted: bool,
) -> toasty::Result<Vec<Value>> {
    let f = Library::fields();
    let owner = f.user_id().eq(user);
    let rows = if deleted {
        Library::filter(owner.and(f.purge_at().gt(now()))).order_by(f.deleted_at().desc())
    } else {
        Library::filter(owner.and(f.deleted_at().is_none())).order_by(f.created_at().asc())
    };
    Ok(rows.exec(tx).await?.iter().map(summary).collect())
}

async fn active(tx: &mut dyn Executor, user: &str, id: &str) -> toasty::Result<Option<Library>> {
    let f = Library::fields();
    Library::filter(
        f.user_id()
            .eq(user)
            .and(f.library_id().eq(id))
            .and(f.deleted_at().is_none()),
    )
    .first()
    .exec(tx)
    .await
}

pub(super) async fn load(s: &SyncService, user: &str, id: &str) -> Result<Library> {
    if id.contains('\0') {
        return Err(Error::NotFound);
    }
    s.db.read(async |conn| active(conn, user, id).await)
        .await?
        .ok_or(Error::NotFound)
}

async fn show(
    State(s): State<SyncService>,
    Device(p): Device,
    Path(id): Path<String>,
) -> Result<Json<Value>> {
    Ok(Json(summary(&load(&s, &p.user_id, &id).await?)))
}

fn name(input: &str) -> Result<String> {
    let input = input.trim();
    if input.is_empty() || input.contains('\0') {
        return Err(Error::Invalid);
    }
    // Match the upstream JavaScript limit without splitting a surrogate pair.
    let mut units = 0;
    Ok(input
        .chars()
        .take_while(|c| {
            units += c.len_utf16();
            units <= 255
        })
        .collect())
}

#[derive(Default, Deserialize)]
enum Encoding {
    #[default]
    #[serde(rename = "none")]
    Plain,
    #[serde(rename = "x1")]
    Encrypted,
}

#[derive(Deserialize)]
struct NewLibrary {
    #[serde(default)]
    name: String,
    format: i64,
    #[serde(default)]
    enc: Encoding,
}

async fn create(
    State(s): State<SyncService>,
    Device(p): Device,
    Payload(body): Payload,
) -> Result<(StatusCode, Json<Value>)> {
    let input: NewLibrary = serde_json::from_slice(&body)?;
    if matches!(input.enc, Encoding::Encrypted) || input.format > 6 {
        return Err(Error::Upgrade);
    }
    if input.format < 1 {
        return Err(Error::Invalid);
    }
    let name = name(&input.name)?;
    s.db.write_checked(Some(&p.user_id), async |tx| {
        require_session(tx, &p).await?;
        let time = now();
        let library = create!(Library {
            user_id: &p.user_id,
            library_id: format!("l_{}", Uuid::new_v4().simple()),
            name: name,
            format: input.format as i32,
            created_at: time,
            updated_at: time,
        })
        .exec(tx)
        .await?;
        Ok((StatusCode::CREATED, Json(summary(&library))))
    })
    .await
}

#[derive(Deserialize)]
struct Rename {
    name: String,
}

async fn rename(
    State(s): State<SyncService>,
    Device(p): Device,
    Path(id): Path<String>,
    Payload(body): Payload,
) -> Result<Json<Value>> {
    let input: Rename = serde_json::from_slice(&body)?;
    let name = name(&input.name)?;
    if id.contains('\0') {
        return Err(Error::NotFound);
    }
    s.db.write_checked(Some(&p.user_id), async |tx| {
        require_session(tx, &p).await?;
        let count = sql::statement(
            "UPDATE libraries SET name = $1, updated_at = $2
             WHERE user_id = $3 AND library_id = $4 AND deleted_at IS NULL",
        )
        .bind(name)
        .bind(now())
        .bind(&p.user_id)
        .bind(&id)
        .exec(tx)
        .await?;
        if count == 0 {
            return Err(Error::NotFound);
        }
        let row = active(tx, &p.user_id, &id).await?.ok_or(Error::NotFound)?;
        Ok(Json(summary(&row)))
    })
    .await
}

fn current(library: Library) -> Head {
    Head {
        commit: library.head_sha,
        seq: library.head_seq,
    }
}

pub(super) async fn head(s: &SyncService, user: &str, id: &str) -> Result<Head> {
    load(s, user, id).await.map(current)
}

async fn get_head(
    State(s): State<SyncService>,
    Device(p): Device,
    Path(id): Path<String>,
) -> Result<Json<Head>> {
    head(&s, &p.user_id, &id).await.map(Json)
}

#[derive(Deserialize)]
struct Move {
    // The first push must send an explicit null. A missing precondition is invalid.
    #[serde(deserialize_with = "Option::deserialize")]
    expect: Option<String>,
    commit: String,
}

impl Move {
    fn parse(body: &[u8]) -> Result<Self> {
        let input: Self = serde_json::from_slice(body)?;
        if !model::valid_sha(&input.commit)
            || input
                .expect
                .as_deref()
                .is_some_and(|id| !model::valid_sha(id))
        {
            return Err(Error::Invalid);
        }
        Ok(input)
    }
}

async fn move_head(
    State(s): State<SyncService>,
    Device(p): Device,
    Path(id): Path<String>,
    Payload(body): Payload,
) -> Result<Json<Head>> {
    let seen = head(&s, &p.user_id, &id).await?;
    publish(&s, &p, &id, seen, Move::parse(&body)?, None).await
}

async fn commit(
    State(s): State<SyncService>,
    Device(p): Device,
    Path(id): Path<String>,
    Payload(body): Payload,
) -> Result<Json<Head>> {
    // Authorize the target library before storing any frames, even for stale pushes.
    let mut seen = head(&s, &p.user_id, &id).await?;
    let end = body
        .iter()
        .position(|b| *b == b'\n')
        .ok_or(Error::Invalid)?;
    let input = Move::parse(&body[..end])?;
    let frames = model::frames(body.slice(end + 1..))?;
    drop(body);
    if !frames.is_empty() {
        objects::upload(&s, &p, frames).await?;
        seen = head(&s, &p.user_id, &id).await?;
    }
    publish(&s, &p, &id, seen, input, None).await
}

async fn publish(
    s: &SyncService,
    p: &Principal,
    id: &str,
    seen: Head,
    input: Move,
    restore: Option<&str>,
) -> Result<Json<Head>> {
    if seen.commit != input.expect {
        return Err(Error::HeadMoved(seen));
    }
    let user = p.user_id.as_str();
    let (old, new) = graph::snapshots(s, user, input.expect.as_deref(), &input.commit).await?;
    let commit = new.commit.as_ref().ok_or(Error::BadObject)?;
    let delta = index::Delta::between(&old, &new, &s.config.limits)?;
    let seq = seen.seq.checked_add(1).ok_or(Error::Internal)?;
    s.db.write_checked(Some(user), async |tx| {
        require_session(tx, p).await?;
        if let Some(target) = restore {
            retained(tx, user, id, target).await?.ok_or(Error::NotFound)?;
        }
        let time = now();
        let guard = if input.expect.is_some() {
            "head_sha = $8"
        } else {
            "head_sha IS NULL"
        };
        let mut update = sql::statement(format!(
            "UPDATE libraries SET head_sha = $1, bytes = $2, files = $3, updated_at = $4, head_seq = head_seq + 1
             WHERE user_id = $5 AND library_id = $6 AND deleted_at IS NULL AND head_seq = $7 AND {guard}",
        ))
        .bind(&input.commit)
        .bind(delta.bytes)
        .bind(delta.files)
        .bind(time)
        .bind(user)
        .bind(id)
        .bind(seen.seq);
        if let Some(expect) = &input.expect {
            update = update.bind(expect);
        }
        if update.exec(tx).await? == 0 {
            let row = active(tx, user, id).await?.ok_or(Error::NotFound)?;
            return Err(Error::HeadMoved(current(row)));
        }
        create!(LibraryCommit {
            user_id: user,
            library_id: id,
            seq: seq,
            commit_sha: &input.commit,
            parent_sha: input.expect.clone(),
            authored_at: commit.time,
            committed_at: time,
            device_name: &commit.device_name,
            message: &commit.message,
        })
        .exec(tx)
        .await?;
        delta.apply(tx, user, id, seq, time).await
    })
    .await?;
    let moved = Head {
        commit: Some(input.commit),
        seq,
    };
    s.live.publish(p, id, input.expect, moved.clone());
    Ok(Json(moved))
}

pub(super) use trash::expire;

async fn retained(
    tx: &mut dyn Executor,
    user: &str,
    id: &str,
    target: &str,
) -> toasty::Result<Option<LibraryCommit>> {
    let f = LibraryCommit::fields();
    LibraryCommit::filter(
        f.user_id()
            .eq(user)
            .and(f.library_id().eq(id))
            .and(f.commit_sha().eq(target)),
    )
    .first()
    .exec(tx)
    .await
}

async fn stored_commit(s: &SyncService, user: &str, sha: &str) -> Result<model::Commit> {
    let frame = objects::read(s, user, sha)
        .await?
        .filter(|frame| frame.kind == model::Kind::Commit)
        .ok_or(Error::Unavailable)?;
    model::commit(&frame.body).map_err(|_| Error::Unavailable)
}

// Preserve the protocol's commit field order when generating a new object on the server.
#[derive(serde::Serialize)]
struct RestoredCommit<'a> {
    v: i64,
    tree: String,
    parent: &'a str,
    device: String,
    device_name: &'a str,
    time: i64,
    message: String,
    enc: &'static str,
    format: i64,
    app: &'static str,
}

pub(super) async fn restore(
    s: &SyncService,
    p: &Principal,
    id: &str,
    target: &str,
) -> Result<Json<Head>> {
    use crate::db::models::Session;

    let user = p.user_id.as_str();
    let seen = head(s, user, id).await?;
    let parent = seen.commit.as_deref().ok_or(Error::NotFound)?;
    let entry =
        s.db.read(async |conn| retained(conn, user, id, target).await)
            .await?
            .ok_or(Error::NotFound)?;
    let version = stored_commit(s, user, target).await?;
    if target == parent || stored_commit(s, user, parent).await?.tree == version.tree {
        return s
            .db
            .write_checked(Some(user), async |tx| {
                require_session(tx, p).await?;
                retained(tx, user, id, target)
                    .await?
                    .ok_or(Error::NotFound)?;
                let current = current(active(tx, user, id).await?.ok_or(Error::NotFound)?);
                if current != seen {
                    return Err(Error::HeadMoved(current));
                }
                Ok(Json(current))
            })
            .await;
    }

    let session =
        s.db.read(async |conn| {
            let f = Session::fields();
            Session::filter(f.user_id().eq(user).and(f.session_id().eq(&p.session_id)))
                .first()
                .exec(conn)
                .await
        })
        .await?
        .ok_or(Error::NotFound)?;
    let body = serde_json::to_vec(&RestoredCommit {
        v: 1,
        tree: version.tree,
        parent,
        device: session.device_id.ok_or(Error::Invalid)?,
        device_name: session
            .device_name
            .as_deref()
            .filter(|name| !name.is_empty())
            .unwrap_or("Quiet"),
        time: now(),
        message: format!("Restored version {}", entry.seq),
        enc: "none",
        format: 6,
        app: "quiet-sync",
    })?;
    let sha = model::hash(model::Kind::Commit, &body);
    let frame = model::Frame {
        sha: sha.clone(),
        kind: model::Kind::Commit,
        body: body.into(),
    };
    objects::upload_restore(s, p, frame).await?;
    let input = Move {
        expect: seen.commit.clone(),
        commit: sha,
    };
    publish(s, p, id, seen, input, Some(target)).await
}

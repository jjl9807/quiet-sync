//! Trashed libraries keep their history but stop contributing to current usage.

use super::*;
use crate::sync::{live::StateChange, space};

async fn owned(s: &SyncService, p: &Principal, id: &str, deleted: bool) -> Result<Library> {
    if id.contains('\0') {
        return Err(Error::NotFound);
    }
    s.db.read(async |conn| {
        Library::filter_by_user_id_and_library_id(&p.user_id, id)
            .first()
            .exec(conn)
            .await
    })
    .await?
    .filter(|row| row.deleted_at.is_some() == deleted)
    .ok_or(Error::NotFound)
}

async fn unchanged(tx: &mut dyn Executor, seen: &Library) -> Result<Library> {
    let row = Library::filter_by_user_id_and_library_id(&seen.user_id, &seen.library_id)
        .first()
        .exec(tx)
        .await?
        .ok_or(Error::NotFound)?;
    if row.history_rev != seen.history_rev
        || row.deleted_at != seen.deleted_at
        || row.head_sha != seen.head_sha
        || row.head_seq != seen.head_seq
    {
        return Err(Error::Conflict);
    }
    Ok(row)
}

async fn transition(s: &SyncService, p: &Principal, id: &str, restore: bool) -> Result<Library> {
    let user = p.user_id.as_str();
    let seen = owned(s, p, id, restore).await?;
    if seen.purge_at.is_some_and(|at| now() >= at) {
        return Err(Error::Gone);
    }
    let snapshot = graph::snapshot(s, user, seen.head_sha.as_deref()).await?;
    let row = s.db.write_checked(Some(user), async |tx| {
        require_session(tx, p).await?;
        let mut row = unchanged(tx, &seen).await?;
        let time = now();
        if restore {
            if row.purge_at.is_none_or(|at| time >= at) {
                return Err(Error::Gone);
            }
            sql::statement(
                "UPDATE libraries SET deleted_at = NULL, purge_at = NULL, history_rev = history_rev + 1
                 WHERE user_id = $1 AND library_id = $2",
            ).bind(user).bind(id).exec(tx).await?;
            row.deleted_at = None;
            row.purge_at = None;
        } else {
            let due = time.saturating_add(s.config.data.trash_days * 86_400_000);
            sql::statement(
                "UPDATE libraries SET deleted_at = $1, purge_at = $2, history_rev = history_rev + 1
                 WHERE user_id = $3 AND library_id = $4",
            ).bind(time).bind(due).bind(user).bind(id).exec(tx).await?;
            row.deleted_at = Some(time);
            row.purge_at = Some(due);
        }
        row.history_rev += 1;
        index::activate(tx, user, &snapshot, restore, time).await?;
        Ok::<_, Error>(row)
    }).await?;
    let state = if restore {
        StateChange::Active
    } else {
        StateChange::Trashed
    };
    s.live.change(user, id, row.history_rev, state);
    Ok(row)
}

pub(super) async fn remove(
    State(s): State<SyncService>,
    Device(p): Device,
    Path(id): Path<String>,
) -> Result<Json<Value>> {
    transition(&s, &p, &id, false).await?;
    Ok(Json(json!({})))
}

pub(super) async fn undelete(
    State(s): State<SyncService>,
    Device(p): Device,
    Path(id): Path<String>,
) -> Result<Json<Value>> {
    let row = transition(&s, &p, &id, true).await?;
    Ok(Json(summary(&row)))
}

pub(super) async fn purge(
    State(s): State<SyncService>,
    Device(p): Device,
    Path(id): Path<String>,
) -> Result<Json<Value>> {
    let seen = owned(&s, &p, &id, true).await?;
    erase(&s, &seen, Some(&p), now()).await?;
    Ok(Json(space::summary(&s, &p.user_id).await?))
}

pub(in crate::sync) async fn expire(s: &SyncService, seen: &Library, time: i64) -> Result<()> {
    erase(s, seen, None, time).await
}

async fn erase(
    s: &SyncService,
    seen: &Library,
    principal: Option<&Principal>,
    time: i64,
) -> Result<()> {
    let user = seen.user_id.as_str();
    let id = seen.library_id.as_str();
    s.db.write_checked(Some(user), async |tx| {
        if let Some(p) = principal {
            require_session(tx, p).await?;
        }
        let row = unchanged(tx, seen).await?;
        if row
            .purge_at
            .is_none_or(|deadline| principal.is_none() && deadline > time)
        {
            return Err(Error::NotFound);
        }
        // The commit foreign key cascades to file_versions. Exports have their own pinned roots.
        for table in ["library_commits", "library_paths", "libraries"] {
            sql::statement(format!(
                "DELETE FROM {table} WHERE user_id = $1 AND library_id = $2"
            ))
            .bind(user)
            .bind(id)
            .exec(tx)
            .await?;
        }
        Ok::<_, Error>(())
    })
    .await?;
    s.live.change(
        user,
        id,
        seen.history_rev.saturating_add(1),
        StateChange::Purged,
    );
    Ok(())
}

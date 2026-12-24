use super::*;
use crate::{
    db::Database,
    storage::{ObjectStore, StorageError},
};

pub(in crate::sync) async fn recover(
    db: &Database,
    store: &ObjectStore,
    config: &Config,
) -> Result<()> {
    scan(db, store, config, None).await
}

pub(in crate::sync) async fn recover_pending(s: &SyncService) -> Result<()> {
    scan(&s.db, &s.store, &s.config, Some(s)).await
}

async fn scan(
    db: &Database,
    store: &ObjectStore,
    config: &Config,
    running: Option<&SyncService>,
) -> Result<()> {
    let mut after = String::new();
    loop {
        let rows = db
            .read(async |conn| {
                let f = Object::fields();
                Object::filter(f.state().eq("writing").and(f.storage_key().gt(&after)))
                    .order_by(f.storage_key().asc())
                    .limit(64)
                    .exec(conn)
                    .await
            })
            .await?;
        if rows.is_empty() {
            return Ok(());
        }
        for row in rows {
            after.clone_from(&row.storage_key);
            let _guard = if let Some(s) = running {
                let lock = s.gc_lock(&row.user_id).read_owned().await;
                let Some(active) = s.traffic.claim(vec![row.storage_key.clone()])? else {
                    continue;
                };
                // A request may have completed after our page was selected but before we checked the active keys.
                let current = db
                    .read(async |conn| {
                        Object::filter_by_storage_key(&row.storage_key)
                            .first()
                            .exec(conn)
                            .await
                    })
                    .await?;
                if current.is_none_or(|current| current.state != "writing") {
                    continue;
                }
                Some((lock, active))
            } else {
                None
            };
            if let Err(error) = recover_one(db, store, config, &row).await {
                if running.is_none() {
                    return Err(error);
                }
                tracing::warn!(%error, "Could not recover a pending upload");
            }
        }
    }
}

async fn recover_one(
    db: &Database,
    store: &ObjectStore,
    config: &Config,
    row: &Object,
) -> Result<()> {
    let (key, kind) = metadata(row)?;
    let edges = store
        .recover_upload(&key, row.size_bytes as u64, |body| {
            Frame {
                sha: row.sha.clone(),
                kind,
                body: body.into(),
            }
            .validate()
            .ok()
        })
        .await;
    let edges = match edges {
        Ok(edges) => edges,
        Err(StorageError::NotFound) => {
            // A timed-out S3 PUT can still complete. Keep its reservation and check again on the next pass.
            tracing::warn!("An S3 upload has not yet become visible");
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    writes::finish(
        db,
        config,
        &row.user_id,
        &row.sha,
        &key,
        row.size_bytes,
        edges.as_deref(),
    )
    .await
}

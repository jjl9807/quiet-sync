use std::time::Duration;

use tokio::time::sleep;

use super::*;
use crate::db::models::ExportRoot;

pub(in crate::sync) async fn run(s: &SyncService) {
    let mut stop = s.stop.clone();
    loop {
        if let Err(error) = scan(s).await {
            tracing::warn!(%error, "Could not scan export jobs");
        }
        tokio::select! {
            _ = stop.changed() => return,
            _ = s.exports.wake.notified() => {},
            _ = sleep(Duration::from_secs(30)) => {},
        }
    }
}

pub(super) async fn scan(s: &SyncService) -> Result<()> {
    let rows =
        s.db.read(async |conn| {
            let f = Export::fields();
            let clean = f
                .archive_key()
                .is_some()
                .and(f.state().ne("ready").or(f.expires_at().le(now())));
            Export::filter(f.state().eq("running").or(clean))
                .order_by(f.created_at().asc())
                .exec(conn)
                .await
        })
        .await?;
    for job in rows {
        if s.stop.has_changed().unwrap_or(true) {
            break;
        }
        let result = if job.state == "running" {
            build(s, job).await
        } else {
            cleanup(s, &job).await
        };
        if let Err(error) = result {
            tracing::warn!(%error, "Export work remains pending");
        }
    }
    Ok(())
}

async fn build(s: &SyncService, mut job: Export) -> Result<()> {
    let user = &job.user_id;
    let id = &job.export_id;
    let _gc = s.gc_lock(user).read_owned().await;
    let lease = s.exports.lease(user)?.read_owned().await;
    // A crash can leave an incomplete multipart write or a complete but unpublished ZIP. Keep the same roots and allocate a fresh destination.
    if job.archive_key.is_some() {
        s.store.purge_archive(&archive_key(&job)?).await?;
    }
    let key = ObjectKey::archive(user, id)?;
    let claimed =
        s.db.write(Some(user), async |tx| {
            sql::statement(
                "UPDATE exports SET archive_key=$1 WHERE user_id=$2 AND export_id=$3 AND state='running'
                 AND EXISTS (SELECT 1 FROM users WHERE user_id=$2 AND state='active')"
            ).bind(key.as_str()).bind(user).bind(id).exec(tx).await
        })
        .await?;
    if claimed != 1 {
        return Ok(());
    }
    let roots =
        s.db.read(async |conn| {
            let f = ExportRoot::fields();
            ExportRoot::filter(f.user_id().eq(user).and(f.export_id().eq(id)))
                .exec(conn)
                .await
        })
        .await?;
    let result = package::build(s, &job, &key, roots).await;
    let stats = match result {
        Ok(stats) => Some(stats),
        Err(Error::TooLarge | Error::BadObject | Error::Invalid) => None,
        Err(error) => return Err(error),
    };
    s.db.write(Some(user), async |tx| {
        let changed = if let Some((bytes, files)) = stats {
            let time = now();
            let expiry = time.saturating_add(s.config.data.export_ttl_hours * 3_600_000);
            sql::statement(
                "UPDATE exports SET state='ready',bytes=$1,files=$2,ready_at=$3,expires_at=$4
                 WHERE user_id=$5 AND export_id=$6 AND state='running' AND archive_key=$7"
            ).bind(bytes).bind(files).bind(time).bind(expiry)
                .bind(user).bind(id).bind(key.as_str()).exec(tx).await?
        } else {
            sql::statement(
                "UPDATE exports SET state='failed' WHERE user_id=$1 AND export_id=$2 AND state='running' AND archive_key=$3"
            ).bind(user).bind(id).bind(key.as_str()).exec(tx).await?
        };
        if changed == 1 {
            sql::statement("DELETE FROM export_roots WHERE user_id=$1 AND export_id=$2")
                .bind(user).bind(id).exec(tx).await?;
        }
        Ok(())
    }).await?;
    drop(lease);
    if stats.is_none() {
        job.state = "failed".into();
        job.archive_key = Some(key.as_str().into());
        cleanup(s, &job).await?;
    }
    Ok(())
}

async fn cleanup(s: &SyncService, job: &Export) -> Result<()> {
    let user = &job.user_id;
    let id = &job.export_id;
    if job.state == "ready" {
        let changed =
            s.db.write(Some(user), async |tx| {
                sql::statement(
                    "UPDATE exports SET state='expired', download_digest=NULL
                     WHERE user_id=$1 AND export_id=$2 AND state='ready' AND expires_at<=$3",
                )
                .bind(user)
                .bind(id)
                .bind(now())
                .exec(tx)
                .await
            })
            .await?;
        if changed != 1 {
            return Ok(());
        }
    }
    // Invalidate the link immediately. Outstanding browser responses keep their read leases until EOF or disconnect.
    let Ok(_exclusive) = s.exports.lease(user)?.try_write_owned() else {
        return Ok(());
    };
    let key = archive_key(job)?;
    s.store.purge_archive(&key).await?;
    s.db.write(Some(user), async |tx| {
        sql::statement(
            "UPDATE exports SET archive_key=NULL WHERE user_id=$1 AND export_id=$2 AND archive_key=$3 AND state IN ('failed','cancelled','expired')"
        ).bind(user).bind(id).bind(key.as_str()).exec(tx).await?;
        Ok(())
    }).await?;
    Ok(())
}

pub(in crate::sync) async fn remove_user(s: &SyncService, user: &str) -> Result<()> {
    let _exclusive = s
        .exports
        .lease(user)?
        .try_write_owned()
        .map_err(|_| Error::Unavailable)?;
    s.exports
        .tickets
        .lock()
        .map_err(|_| Error::Internal)?
        .retain(|_, t| t.user != user);
    let jobs =
        s.db.read(async |conn| {
            let f = Export::fields();
            Export::filter(f.user_id().eq(user).and(f.archive_key().is_some()))
                .exec(conn)
                .await
        })
        .await?;
    for job in jobs {
        s.store.purge_archive(&archive_key(&job)?).await?;
    }
    s.db.write(Some(user), async |tx| {
        sql::statement("DELETE FROM exports WHERE user_id=$1")
            .bind(user)
            .exec(tx)
            .await?;
        Ok(())
    })
    .await?;
    Ok(())
}

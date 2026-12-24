//! Record only the file and object changes between the two complete snapshots.

use std::collections::HashMap;

use sha2::{Digest, Sha256};
use toasty::{Executor, create, sql};
use toasty_core::stmt::Value;
use uuid::Uuid;

use super::{
    Error, Result,
    graph::{File, Snapshot},
};
use crate::{
    config::Limits,
    db::models::{FileVersion, LibraryPath},
};

// Seven bound columns per file version, within even a 999-variable SQLite build.
const BATCH: usize = 128;

struct Change {
    path: String,
    key: String,
    file: Option<File>,
}

impl Change {
    fn new(path: &str, file: Option<&File>) -> Self {
        Self {
            path: path.to_owned(),
            key: path_key(path),
            file: file.cloned(),
        }
    }
}

pub(in crate::sync) fn path_key(path: &str) -> String {
    format!("{:x}", Sha256::digest(path))
}

pub(in crate::sync) struct Versions(Vec<Change>);

impl Versions {
    pub(in crate::sync) fn between(old: &Snapshot, new: &Snapshot) -> Self {
        let mut changes = Vec::new();
        for (path, file) in &new.files {
            if old.files.get(path) != Some(file) {
                changes.push(Change::new(path, Some(file)));
            }
        }
        for path in old.files.keys() {
            if !new.files.contains_key(path) {
                changes.push(Change::new(path, None));
            }
        }
        Self(changes)
    }

    pub(in crate::sync) async fn write(
        &self,
        tx: &mut dyn Executor,
        user: &str,
        id: &str,
        seq: i64,
    ) -> Result<()> {
        for batch in self.0.chunks(BATCH) {
            versions(tx, user, id, seq, batch).await?;
        }
        Ok(())
    }
}

pub(super) struct Delta<'a> {
    pub(super) bytes: i64,
    pub(super) files: i64,
    changes: Versions,
    added: Vec<&'a str>,
    removed: Vec<&'a str>,
}

impl<'a> Delta<'a> {
    pub(super) fn between(old: &'a Snapshot, new: &'a Snapshot, limits: &Limits) -> Result<Self> {
        let files = i64::try_from(new.files.len()).map_err(|_| Error::TooLarge)?;
        if limits.max_files_per_library.is_some_and(|max| files > max) {
            return Err(Error::TooLarge);
        }
        let mut bytes = 0_i64;
        for file in new.files.values() {
            if file.size > limits.max_file_size {
                return Err(Error::TooLarge);
            }
            bytes = bytes.checked_add(file.size).ok_or(Error::TooLarge)?;
        }
        Ok(Self {
            bytes,
            files,
            changes: Versions::between(old, new),
            added: new
                .objects
                .difference(&old.objects)
                .map(String::as_str)
                .collect(),
            removed: old
                .objects
                .difference(&new.objects)
                .map(String::as_str)
                .collect(),
        })
    }

    pub(super) async fn apply(
        &self,
        tx: &mut dyn Executor,
        user: &str,
        id: &str,
        seq: i64,
        time: i64,
    ) -> Result<()> {
        self.changes.write(tx, user, id, seq).await?;
        usage(tx, user, time, &self.added, &self.removed).await
    }
}

pub(super) async fn activate(
    tx: &mut dyn Executor,
    user: &str,
    snapshot: &Snapshot,
    active: bool,
    time: i64,
) -> Result<()> {
    let objects = snapshot
        .objects
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>();
    if active {
        usage(tx, user, time, &objects, &[]).await
    } else {
        usage(tx, user, time, &[], &objects).await
    }
}

async fn usage(
    tx: &mut dyn Executor,
    user: &str,
    time: i64,
    added: &[&str],
    removed: &[&str],
) -> Result<()> {
    let mut current = 0_i64;
    let mut pending = 0_i64;
    for (step, objects) in [(1_i64, added), (-1, removed)] {
        for batch in objects.chunks(BATCH) {
            // Count first use separately. Two publications can share a millisecond.
            if step == 1 {
                let first = object_update(
                    "first_committed_at = $1",
                    time,
                    user,
                    batch,
                    "AND first_committed_at IS NULL",
                )
                .exec(tx)
                .await?;
                for row in first {
                    let Value::I64(size) = row.as_record_unwrap()[0] else {
                        return Err(Error::Internal);
                    };
                    pending = pending.checked_add(size).ok_or(Error::Internal)?;
                }
            }
            let changed = object_update("active_heads = active_heads + $1", step, user, batch, "")
                .exec(tx)
                .await?;
            if changed.len() != batch.len() {
                return Err(Error::Unavailable);
            }
            for row in changed {
                let fields = row.as_record_unwrap();
                let (Value::I64(size), Value::I64(heads)) = (&fields[0], &fields[1]) else {
                    return Err(Error::Internal);
                };
                if (step == 1 && *heads == 1) || (step == -1 && *heads == 0) {
                    current = current.checked_add(step * size).ok_or(Error::Internal)?;
                }
            }
        }
    }
    sql::statement(
        "UPDATE users SET current_bytes = current_bytes + $1, pending_bytes = pending_bytes - $2
             WHERE user_id = $3",
    )
    .bind(current)
    .bind(pending)
    .bind(user)
    .exec(tx)
    .await?;
    Ok(())
}

fn object_update(set: &str, value: i64, user: &str, batch: &[&str], guard: &str) -> sql::Query {
    let vars = (3..3 + batch.len())
        .map(|i| format!("${i}"))
        .collect::<Vec<_>>()
        .join(",");
    let mut update = sql::query(format!(
        "UPDATE objects SET {set} WHERE user_id = $2 AND state = 'ready' AND sha IN ({vars}) {guard}
         RETURNING size_bytes, active_heads"
    ))
    .bind(value)
    .bind(user);
    for sha in batch {
        update = update.bind(*sha);
    }
    update
}

async fn versions(
    tx: &mut dyn Executor,
    user: &str,
    id: &str,
    seq: i64,
    batch: &[Change],
) -> Result<()> {
    let keys = batch.iter().map(|c| &c.key).collect::<Vec<_>>();
    let f = LibraryPath::fields();
    let paths = LibraryPath::filter(
        f.user_id()
            .eq(user)
            .and(f.library_id().eq(id))
            .and(f.path_key().in_list(keys)),
    )
    .exec(tx)
    .await?;
    // The digest narrows the lookup. Only the exact original UTF-8 path identifies a file.
    let existing: HashMap<_, _> = paths.into_iter().map(|p| (p.path, p.path_id)).collect();
    let mut insert_paths = LibraryPath::create_many();
    let mut insert_versions = FileVersion::create_many();
    for change in batch {
        let path_id = if let Some(path_id) = existing.get(&change.path) {
            path_id.clone()
        } else {
            let path_id = Uuid::new_v4().simple().to_string();
            insert_paths = insert_paths.item(create!(LibraryPath {
                user_id: user,
                library_id: id,
                path_id: &path_id,
                path: &change.path,
                path_key: &change.key,
            }));
            path_id
        };
        insert_versions = insert_versions.item(create!(FileVersion {
            user_id: user,
            library_id: id,
            path_id: path_id,
            seq: seq,
            file_sha: change.file.as_ref().map(|file| file.sha.clone()),
            chunks_sha: change.file.as_ref().and_then(|file| file.chunks.clone()),
            size_bytes: change.file.as_ref().map_or(0, |file| file.size),
        }));
    }
    insert_paths.exec(tx).await?;
    insert_versions.exec(tx).await?;
    Ok(())
}

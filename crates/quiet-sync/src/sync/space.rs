//! Quiet 0.2.16 space views. Logical file sizes and physical account usage have different deduplication rules.

use std::collections::{BTreeMap, HashMap, HashSet};

use axum::{
    Json, Router,
    extract::{Path, Query, State, rejection::QueryRejection},
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use toasty::sql;
use toasty_core::stmt::Value as Sql;

use super::{Device, Error, Result, SyncService, gc, library};
use crate::{
    auth::{Principal, now},
    db::models::{Library, User},
};

pub(super) fn routes() -> Router<SyncService> {
    Router::new()
        .route("/v1/me/space", get(space))
        .route("/api/space", get(space))
        .route("/api/space/overview", get(overview))
        .route("/v1/me/space/pending/clear", post(pending))
        .route("/v1/libraries/{id}/space/files", get(files))
}

async fn space(State(s): State<SyncService>, Device(p): Device) -> Result<Json<Value>> {
    Ok(Json(summary(&s, &p).await?))
}

// Read the account center in one snapshot without scanning every file version.
async fn overview(State(s): State<SyncService>, Device(p): Device) -> Result<Json<Value>> {
    let (owner, active, trash) =
        s.db.snapshot(async |tx| {
            let owner = User::filter_by_user_id(&p.user_id).get(tx).await?;
            let active = library::summaries(tx, &p.user_id, false).await?;
            let trash = library::summaries(tx, &p.user_id, true).await?;
            Ok((owner, active, trash))
        })
        .await?;
    Ok(Json(
        json!({"usage": s.auth.usage(&owner, &p)?, "active": active, "trash": trash}),
    ))
}

async fn pending(State(s): State<SyncService>, Device(p): Device) -> Result<Json<Value>> {
    gc::collect(&s, &p.user_id, true, Some(&p)).await?;
    Ok(Json(summary(&s, &p).await?))
}

#[derive(Default, Serialize)]
struct Amount {
    bytes: i64,
    files: usize,
}

#[derive(Default, Serialize)]
struct File {
    path: String,
    sha: Option<String>,
    time: i64,
    size: i64,
    versions: usize,
    history_bytes: i64,
    deleted: bool,
    copies: usize,
    group: Option<String>,
    #[serde(skip)]
    old: HashMap<String, i64>,
}

impl File {
    fn internal(&self) -> bool {
        self.path
            .get(..7)
            .is_some_and(|p| p.eq_ignore_ascii_case(".quiet/"))
    }

    fn assets(&self) -> bool {
        self.path
            .split('/')
            .rev()
            .skip(1)
            .any(|p| p.eq_ignore_ascii_case(".assets"))
    }

    fn extension(&self) -> String {
        self.path
            .rsplit_once('.')
            .map_or(String::new(), |(_, ext)| ext.to_ascii_lowercase())
    }

    fn kind(&self) -> &'static str {
        if self
            .path
            .get(..13)
            .is_some_and(|p| p.eq_ignore_ascii_case(".quiet/trash/"))
        {
            "trash"
        } else if self.internal() {
            "other"
        } else if self.assets()
            || matches!(
                self.extension().as_str(),
                "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "pdf"
            )
        {
            "attachments"
        } else {
            "documents"
        }
    }

    fn category(&self) -> &'static str {
        match self.extension().as_str() {
            "sqlite" => "tables",
            "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "svg" | "heic" | "avif" | "tif"
            | "tiff" => "pictures",
            "xml" | "md" | "markdown" | "mdown" | "mdx" | "excalidraw" if !self.assets() => {
                "documents"
            }
            _ => "files",
        }
    }
}

struct Folder {
    library: Library,
    entries: Vec<File>,
}

// One row per distinct content ID at a path, plus its most recent tombstone. Order preserves the last non-deleted version of a removed file.
const INDEX: &str = "WITH versions AS (
    SELECT library_id, path_id, file_sha, MAX(seq) AS seq FROM file_versions
    WHERE user_id = $1 AND ($2 = '' OR library_id = $2)
    GROUP BY library_id, path_id, file_sha
)
SELECT v.library_id, p.path, v.file_sha, f.size_bytes, c.authored_at
FROM versions v
JOIN file_versions f ON f.user_id = $1 AND f.library_id = v.library_id AND f.path_id = v.path_id AND f.seq = v.seq
JOIN library_paths p ON p.user_id = f.user_id AND p.library_id = f.library_id AND p.path_id = f.path_id
JOIN library_commits c ON c.user_id = f.user_id AND c.library_id = f.library_id AND c.seq = f.seq
ORDER BY v.seq";

async fn load(s: &SyncService, user: &str, id: &str) -> Result<(User, Vec<Folder>)> {
    let (owner, libraries, rows) =
        s.db.snapshot(async |tx| {
            let owner = User::filter_by_user_id(user).get(tx).await?;
            let f = Library::fields();
            let mut filter = f.user_id().eq(user);
            if !id.is_empty() {
                filter = filter
                    .and(f.library_id().eq(id))
                    .and(f.deleted_at().is_none());
            }
            let libraries = Library::filter(filter)
                .order_by(f.created_at().asc())
                .exec(tx)
                .await?;
            let rows = sql::query(INDEX).bind(user).bind(id).exec(tx).await?;
            Ok((owner, libraries, rows))
        })
        .await?;
    let mut paths: HashMap<String, BTreeMap<String, File>> = HashMap::new();
    for row in rows {
        let row = row.as_record_unwrap();
        let (Some(lib), Some(path), Sql::I64(size), Sql::I64(time)) =
            (row[0].as_str(), row[1].as_str(), &row[3], &row[4])
        else {
            return Err(Error::Internal);
        };
        let file = paths
            .entry(lib.to_owned())
            .or_default()
            .entry(path.to_owned())
            .or_insert_with(|| File {
                path: path.to_owned(),
                ..Default::default()
            });
        file.time = (*time).max(0);
        file.deleted = row[2].as_str().is_none();
        if let Some(sha) = row[2].as_str() {
            file.sha = Some(sha.to_owned());
            file.size = *size;
            file.old.insert(sha.to_owned(), *size);
        }
    }
    let time = now();
    let mut folders = Vec::new();
    for library in libraries {
        if library.purge_at.is_some_and(|end| time >= end) {
            continue;
        }
        let mut entries: Vec<_> = paths
            .remove(&library.library_id)
            .unwrap_or_default()
            .into_values()
            .collect();
        let mut current = HashMap::new();
        for file in entries.iter().filter(|f| !f.deleted) {
            let sha = file.sha.clone().ok_or(Error::Internal)?;
            *current.entry(sha).or_insert(0) += usize::from(!file.internal());
        }
        for file in &mut entries {
            file.old.retain(|sha, _| !current.contains_key(sha));
            file.versions = file.old.len();
            file.history_bytes = file.old.values().sum();
            if !file.deleted {
                file.copies = file
                    .sha
                    .as_ref()
                    .and_then(|sha| current.get(sha))
                    .copied()
                    .unwrap_or(0);
            }
        }
        folders.push(Folder { library, entries });
    }
    Ok((owner, folders))
}

impl Folder {
    fn summary(&self) -> Value {
        let l = &self.library;
        let mut kinds = ["documents", "attachments", "trash", "other"]
            .map(|k| (k, Amount::default()))
            .into_iter()
            .collect::<BTreeMap<_, _>>();
        let mut active: Vec<_> = self.entries.iter().filter(|f| !f.deleted).collect();
        let mut grouped = HashSet::new();
        let mut copies = 0;
        let mut extra = 0;
        for f in &active {
            let k = kinds.get_mut(f.kind()).unwrap();
            k.bytes += f.size;
            k.files += 1;
            if !f.internal() && f.size > 0 && f.copies > 1 && grouped.insert(&f.sha) {
                copies += f.copies;
                extra += f.size * (f.copies - 1) as i64;
            }
        }
        let mut old: Vec<_> = self.entries.iter().filter(|f| f.versions > 0).collect();
        let contents: HashMap<_, _> = old.iter().flat_map(|f| f.old.iter()).collect();
        let history = Amount {
            bytes: contents.values().copied().sum(),
            files: old.len(),
        };
        active.sort_by_key(|f| std::cmp::Reverse(f.size));
        old.sort_by_key(|f| std::cmp::Reverse(f.history_bytes));
        let largest: Vec<_> = active
            .iter()
            .take(20)
            .map(|f| json!({"path":f.path,"size":f.size}))
            .collect();
        let largest_history: Vec<_> = old.iter().take(20).map(|f| {
            json!({"path": f.path, "bytes": f.history_bytes, "versions": f.versions, "deleted": f.deleted})
        }).collect();
        // Presence of types advertises per-file history removal. Keep complete snapshots until that operation is supported.
        json!({"id":l.library_id,"name":l.name,"deleted":l.deleted_at,
               "current":{"bytes":l.bytes,"files":l.files},"kinds":kinds,"history":history,
               "largest":largest,"largest_history":largest_history,
               "duplicates":{"groups":grouped.len(),"files":copies,"bytes":extra}})
    }
}

pub(super) async fn summary(s: &SyncService, viewer: &Principal) -> Result<Value> {
    let (owner, folders) = load(s, &viewer.user_id, "").await?;
    let (mut libraries, mut deleted) = (vec![], vec![]);
    for folder in folders {
        if folder.library.deleted_at.is_some() {
            deleted.push(folder.summary())
        } else {
            libraries.push(folder.summary())
        }
    }
    Ok(json!({"usage":s.auth.usage(&owner, viewer)?,"libraries":libraries,"deleted":deleted}))
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Filter {
    view: String,
    r#type: String,
    sort: String,
    limit: Option<i64>,
    offset: i64,
}

async fn files(
    State(s): State<SyncService>,
    Device(p): Device,
    Path(id): Path<String>,
    query: std::result::Result<Query<Filter>, QueryRejection>,
) -> Result<Json<Value>> {
    let Query(q) = query.map_err(|_| Error::Invalid)?;
    if id.contains('\0') {
        return Err(Error::NotFound);
    }
    let (_, mut folders) = load(&s, &p.user_id, &id).await?;
    let mut files = folders.pop().ok_or(Error::NotFound)?.entries;
    let duplicates = q.view == "duplicates";
    files.retain(|file| {
        !file.internal()
            && (!matches!(
                q.r#type.as_str(),
                "pictures" | "documents" | "tables" | "files"
            ) || file.category() == q.r#type)
            && match q.view.as_str() {
                "history" => file.history_bytes > 0,
                "duplicates" => !file.deleted && file.copies > 1 && file.size > 0,
                _ => !file.deleted,
            }
    });
    files.sort_by(|a, b| {
        let order = if duplicates {
            (b.size * b.copies as i64)
                .cmp(&(a.size * a.copies as i64))
                .then(a.sha.cmp(&b.sha))
        } else {
            match q.sort.as_str() {
                "name" => a
                    .path
                    .to_ascii_lowercase()
                    .cmp(&b.path.to_ascii_lowercase()),
                "time" => b.time.cmp(&a.time),
                "versions" => b
                    .versions
                    .cmp(&a.versions)
                    .then(b.history_bytes.cmp(&a.history_bytes)),
                _ if q.view == "history" => b.history_bytes.cmp(&a.history_bytes),
                _ => b.size.cmp(&a.size),
            }
        };
        order.then(a.path.cmp(&b.path))
    });
    let total = files.len();
    let mut items: Vec<_> = files
        .into_iter()
        .skip(q.offset.max(0) as usize)
        .take(q.limit.filter(|n| *n != 0).unwrap_or(50).clamp(1, 200) as usize)
        .collect();
    if duplicates {
        for f in &mut items {
            f.group.clone_from(&f.sha);
        }
    }
    Ok(Json(json!({"total":total,"items":items})))
}

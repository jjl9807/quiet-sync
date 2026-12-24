use std::collections::{HashMap, HashSet};

use super::{BATCH, Candidate, Error, ObjectKey, Result, Scope};
use crate::db::Database;
use crate::db::models::{ExportRoot, Library, LibraryCommit, Object, ObjectEdge};

struct Graph<'a> {
    nodes: HashMap<&'a str, &'a Object>,
    edges: HashMap<&'a str, Vec<&'a ObjectEdge>>,
}

impl<'a> Graph<'a> {
    fn new(rows: &'a [Object], edges: &'a [ObjectEdge]) -> Self {
        let mut graph = Self {
            nodes: rows.iter().map(|row| (row.sha.as_str(), row)).collect(),
            edges: HashMap::new(),
        };
        for edge in edges {
            graph.edges.entry(&edge.source_sha).or_default().push(edge);
        }
        graph
    }

    fn walk(
        &self,
        start: &str,
        kind: &str,
        strict: bool,
        keep: &mut HashSet<&'a str>,
    ) -> Result<()> {
        let mut stack = vec![(start, kind)];
        while let Some((id, expected)) = stack.pop() {
            let Some(&node) = self.nodes.get(id).filter(|node| node.state == "ready") else {
                if strict {
                    return Err(Error::Internal);
                }
                continue;
            };
            if strict && node.kind != expected {
                return Err(Error::Internal);
            }
            if !keep.insert(&node.sha) {
                continue;
            }
            let edges = self.edges.get(id).map(Vec::as_slice).unwrap_or_default();
            let valid = match node.kind.as_str() {
                "blob" => edges.is_empty(),
                "commit" => edges.len() == 1 && edges[0].target_kind == "tree",
                "tree" => true,
                "chunks" => {
                    !edges.is_empty() && edges.iter().all(|edge| edge.target_kind == "blob")
                }
                _ => false,
            };
            if !valid
                || edges
                    .iter()
                    .any(|edge| edge.ordinal as usize >= edges.len())
            {
                return Err(Error::Internal);
            }
            for edge in edges {
                stack.push((edge.target_sha.as_str(), edge.target_kind.as_str()));
            }
        }
        Ok(())
    }

    fn retained(
        &self,
        libraries: &[Library],
        logs: &[LibraryCommit],
        exports: &[ExportRoot],
        time: i64,
    ) -> Result<HashSet<&'a str>> {
        let mut keep = HashSet::new();
        let mut latest = HashMap::new();
        // The log is ordered by sequence. Parent links intentionally do not keep history alive.
        for entry in logs {
            self.walk(&entry.commit_sha, "commit", true, &mut keep)?;
            latest.insert(&entry.library_id, (entry.seq, entry.commit_sha.as_str()));
        }
        for root in exports {
            if let Some(sha) = &root.commit_sha {
                self.walk(sha, "commit", true, &mut keep)?;
            }
        }
        let mut active = HashMap::new();
        let mut seen = HashSet::new();
        for library in libraries {
            let head = library.head_sha.as_deref().map(|id| (library.head_seq, id));
            if latest.remove(&library.library_id) != head {
                return Err(Error::Internal);
            }
            if library.deleted_at.is_none()
                && let Some((_, sha)) = head
            {
                seen.clear();
                self.walk(sha, "commit", true, &mut seen)?;
                for id in &seen {
                    *active.entry(*id).or_insert(0_i64) += 1;
                }
            }
        }
        if !latest.is_empty() {
            return Err(Error::Internal);
        }
        for (&id, row) in &self.nodes {
            if row.active_heads != active.get(id).copied().unwrap_or(0) {
                return Err(Error::Internal);
            }
            // A protected upload may refer to objects still in transit. Retain all the parts that have arrived.
            if row.state == "ready" && row.protect_until > time {
                self.walk(id, &row.kind, false, &mut keep)?;
            }
        }
        Ok(keep)
    }
}

pub(super) async fn candidates(
    db: &Database,
    user: &str,
    scope: Scope,
    dry_run: bool,
    time: i64,
) -> Result<Vec<Candidate>> {
    let (rows, edges, libraries, logs, exports) = db
        .snapshot(async |conn| {
            let rows = Object::filter(Object::fields().user_id().eq(user))
                .exec(conn)
                .await?;
            let edges = ObjectEdge::filter(ObjectEdge::fields().user_id().eq(user))
                .exec(conn)
                .await?;
            let libraries = Library::filter(Library::fields().user_id().eq(user))
                .exec(conn)
                .await?;
            let log = LibraryCommit::fields();
            let logs = LibraryCommit::filter(log.user_id().eq(user))
                .order_by(log.seq().asc())
                .exec(conn)
                .await?;
            let exports = ExportRoot::filter(ExportRoot::fields().user_id().eq(user))
                .exec(conn)
                .await?;
            Ok((rows, edges, libraries, logs, exports))
        })
        .await?;
    let graph = Graph::new(&rows, &edges);
    let retained = graph
        .retained(&libraries, &logs, &exports, time)
        .inspect_err(|_| {
            tracing::error!(
                "Inconsistent object references or activity counters, aborting garbage collection"
            );
        })?;
    let mut batch = Vec::new();
    for row in &rows {
        let pending = row.first_committed_at.is_none();
        if scope == Scope::Pending && !pending {
            continue;
        }
        let deleting = row.state == "deleting";
        let eligible = if deleting {
            !dry_run
        } else {
            scope != Scope::Retry
                && row.state == "ready"
                && row.active_heads == 0
                && row.protect_until <= time
                && !retained.contains(row.sha.as_str())
        };
        if !eligible {
            continue;
        }
        batch.push(Candidate {
            key: ObjectKey::from_stored(user, &row.sha, &row.storage_key)?,
            sha: row.sha.clone(),
            size: row.size_bytes,
            pending,
            deleting,
        });
        if !dry_run && batch.len() == BATCH {
            break;
        }
    }
    Ok(batch)
}

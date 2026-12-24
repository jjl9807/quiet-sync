//! Snapshot differences, shared by HTTP pulls and live notifications.

use std::collections::{BTreeSet, HashSet};

use axum::{
    extract::{Path, State},
    http::header,
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Deserializer, Serialize};

use super::{
    Device, Error, Head, Payload, Result, SyncService, graph, library,
    model::{self, Kind},
    objects,
};

#[derive(Deserialize)]
struct Pull {
    #[serde(deserialize_with = "Option::deserialize")]
    from: Option<String>,
    #[serde(default, deserialize_with = "target")]
    to: Option<Option<String>>,
    budget: Option<u64>,
}

// An omitted target selects the current head. Explicit null selects an empty tree.
fn target<'de, D: Deserializer<'de>>(
    d: D,
) -> std::result::Result<Option<Option<String>>, D::Error> {
    Option::<String>::deserialize(d).map(Some)
}

pub(super) async fn pull(
    State(s): State<SyncService>,
    Device(p): Device,
    Path(id): Path<String>,
    Payload(body): Payload,
) -> Result<Response> {
    let input: Pull = serde_json::from_slice(&body)?;
    let head = library::head(&s, &p.user_id, &id).await?;
    let to = input.to.as_ref().unwrap_or(&head.commit).as_deref();
    let from = input.from.as_deref();
    if [from, to]
        .into_iter()
        .flatten()
        .any(|id| !model::valid_sha(id))
    {
        return Err(Error::Invalid);
    }
    let budget = input.budget.unwrap_or(u64::MAX).min(8 << 20);
    let data = encode(&s, &p.user_id, &head, from, to, budget, false).await?;
    Ok(([(header::CONTENT_TYPE, "application/octet-stream")], data).into_response())
}

#[derive(Serialize)]
struct Change<'a> {
    path: &'a str,
    before: Option<&'a str>,
    sha: Option<&'a str>,
    size: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    chunks: Option<&'a str>,
}

fn changed(diff: &graph::Diff) -> Vec<Change<'_>> {
    let paths: BTreeSet<_> = diff.before.keys().chain(diff.after.keys()).collect();
    let mut list = Vec::new();
    for path in paths {
        let old = diff.before.get(path);
        let new = diff.after.get(path);
        if old == new {
            continue;
        }
        list.push(Change {
            path,
            before: old.map(|f| f.sha.as_str()),
            sha: new.map(|f| f.sha.as_str()),
            size: new.map_or(0, |f| f.size),
            chunks: new.and_then(|f| f.chunks.as_deref()),
        });
    }
    list
}

#[derive(Serialize)]
struct Header<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    from: Option<Option<&'a str>>,
    head: &'a Head,
    to: Option<&'a str>,
    changes: Option<Vec<Change<'a>>>,
}

pub(super) async fn encode(
    s: &SyncService,
    user: &str,
    head: &Head,
    from: Option<&str>,
    to: Option<&str>,
    mut budget: u64,
    live: bool,
) -> Result<Vec<u8>> {
    let diff = if from == to {
        None
    } else {
        graph::diff(s, user, from, to).await?
    };
    let header = Header {
        from: live.then_some(from),
        head,
        to,
        changes: if from == to {
            Some(vec![])
        } else {
            diff.as_ref().map(changed)
        },
    };
    let mut data = serde_json::to_vec(&header)?;
    data.push(b'\n');
    let (Some(diff), Some(list)) = (&diff, header.changes) else {
        return Ok(data);
    };
    for frame in &diff.inline {
        frame.append_to(&mut data);
    }
    if budget > 0 {
        let mut seen = HashSet::new();
        let mut blobs = Vec::new();
        for change in list {
            if let Some(sha) = change.sha
                && change.chunks.is_none()
                && seen.insert(sha)
            {
                blobs.push((change.size as u64, sha));
            }
        }
        blobs.sort_by_key(|(size, _)| *size);
        for (size, sha) in blobs {
            if size > budget {
                break;
            }
            let frame = objects::read(s, user, sha)
                .await?
                .ok_or(Error::Unavailable)?;
            if frame.kind != Kind::Blob || frame.body.len() as u64 != size {
                return Err(Error::Unavailable);
            }
            frame.append_to(&mut data);
            budget -= size;
        }
    }
    Ok(data)
}

use std::collections::HashSet;

use serde::{Deserialize, Deserializer};
use toasty::sql;
use toasty_core::stmt::Value;

use super::{Error, History, Library, Result, SyncService};
use crate::{
    auth::{Principal, require_session},
    sync::{graph, library::index::Versions},
};

pub(super) const DAY: i64 = 86_400_000;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Clear {
    #[serde(default, deserialize_with = "millis")]
    before: Option<i64>,
}

fn millis<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<Option<i64>, D::Error> {
    i64::deserialize(d).map(Some)
}

// Reject unsupported filters, nulls and arrays instead of interpreting them as "all history".
pub(super) fn cutoff(body: &[u8]) -> Result<Option<i64>> {
    if body.is_empty() {
        return Ok(None);
    }
    if !body.trim_ascii_start().starts_with(b"{") {
        return Err(Error::Invalid);
    }
    Ok(serde_json::from_slice::<Clear>(body)?.before)
}

pub(super) enum Policy<'a> {
    Manual(&'a Principal, Option<i64>),
    Automatic(i64),
}

// Consume commits in descending sequence order. The largest sequence wins each UTC bucket.
pub(super) fn retain(history: &History, time: i64, at: i64, seen: &mut HashSet<(u8, i64)>) -> bool {
    let History::Tiered {
        full_days,
        hourly_until_days,
        daily_until_days,
        weekly_until_days,
    } = *history
    else {
        return true;
    };
    let age = time.saturating_sub(at);
    if age <= full_days * DAY {
        true
    } else if age <= hourly_until_days * DAY {
        seen.insert((0, at.div_euclid(3_600_000)))
    } else if age <= daily_until_days * DAY {
        seen.insert((1, at.div_euclid(DAY)))
    } else if age <= weekly_until_days * DAY {
        // 1970-01-01 was a Thursday. Shift the start of a week back to Monday.
        seen.insert((2, (at.div_euclid(DAY) + 3).div_euclid(7)))
    } else {
        false
    }
}

struct Repair {
    previous: i64,
    next: i64,
    versions: Versions,
}

pub(super) async fn prune(s: &SyncService, row: &Library, policy: Policy<'_>) -> Result<()> {
    let Some(head) = row.head_sha.as_deref() else {
        return Ok(());
    };
    let user = row.user_id.as_str();
    let id = row.library_id.as_str();
    let rows =
        s.db.read(async |conn| {
            sql::query(
                "SELECT seq, commit_sha, committed_at FROM library_commits
                    WHERE user_id = $1 AND library_id = $2 ORDER BY seq DESC",
            )
            .bind(user)
            .bind(id)
            .exec(conn)
            .await
        })
        .await?;
    let mut seen = HashSet::new();
    let mut kept = Vec::new();
    for (index, entry) in rows.iter().enumerate() {
        let fields = entry.as_record_unwrap();
        let (Value::I64(seq), Some(sha), Value::I64(at)) =
            (&fields[0], fields[1].as_str(), &fields[2])
        else {
            return Err(Error::Internal);
        };
        if index == 0 && (*seq != row.head_seq || sha != head) {
            return Err(Error::Conflict);
        }
        let keep = match policy {
            Policy::Manual(_, before) => before.is_some_and(|cutoff| *at >= cutoff),
            Policy::Automatic(time) => retain(&s.config.data.history, time, *at, &mut seen),
        };
        if keep || index == 0 {
            kept.push((index, *seq, sha));
        }
    }
    if kept.is_empty() {
        return Err(Error::Unavailable);
    }
    // Only the first survivor after each gap needs a new file delta.
    let mut repairs = Vec::new();
    let mut previous = (rows.len(), 0, None);
    let mut revision = row.history_rev;
    for (index, seq, sha) in kept.into_iter().rev() {
        if previous.0 != index + 1 {
            let from = graph::snapshot(s, user, previous.2).await?;
            let to = graph::snapshot(s, user, Some(sha)).await?;
            repairs.push(Repair {
                previous: previous.1,
                next: seq,
                versions: Versions::between(&from, &to),
            });
            // Background thinning can span hundreds of gaps. Bound memory to one repair, and keep a manual request atomic.
            if matches!(policy, Policy::Automatic(_)) {
                apply(s, row, revision, None, &repairs).await?;
                repairs.clear();
                revision += 1;
            }
        }
        previous = (index, seq, Some(sha));
    }
    if let Policy::Manual(p, _) = policy
        && !repairs.is_empty()
    {
        apply(s, row, revision, Some(p), &repairs).await?;
    }
    Ok(())
}

async fn apply(
    s: &SyncService,
    row: &Library,
    revision: i64,
    principal: Option<&Principal>,
    repairs: &[Repair],
) -> Result<()> {
    let user = row.user_id.as_str();
    let id = row.library_id.as_str();
    let head = row.head_sha.as_deref().ok_or(Error::Internal)?;
    s.db.write_checked(Some(user), async |tx| {
        if let Some(p) = principal {
            require_session(tx, p).await?;
        }
        let updated = sql::statement(
            "UPDATE libraries SET history_rev = history_rev + 1
             WHERE user_id = $1 AND library_id = $2 AND deleted_at IS NULL
             AND head_seq = $3 AND head_sha = $4 AND history_rev = $5",
        )
        .bind(user)
        .bind(id)
        .bind(row.head_seq)
        .bind(head)
        .bind(revision)
        .exec(tx)
        .await?;
        if updated != 1 {
            return Err(Error::Conflict);
        }
        for repair in repairs {
            sql::statement(
                "DELETE FROM library_commits WHERE user_id = $1 AND library_id = $2
                            AND seq > $3 AND seq < $4",
            )
            .bind(user)
            .bind(id)
            .bind(repair.previous)
            .bind(repair.next)
            .exec(tx)
            .await?;
            sql::statement(
                "DELETE FROM file_versions WHERE user_id = $1 AND library_id = $2 AND seq = $3",
            )
            .bind(user)
            .bind(id)
            .bind(repair.next)
            .exec(tx)
            .await?;
            repair.versions.write(tx, user, id, repair.next).await?;
        }
        sql::statement(
            "DELETE FROM library_paths WHERE user_id = $1 AND library_id = $2
             AND NOT EXISTS (SELECT 1 FROM file_versions v WHERE v.user_id = $1
             AND v.library_id = $2 AND v.path_id = library_paths.path_id)",
        )
        .bind(user)
        .bind(id)
        .exec(tx)
        .await?;
        Ok(())
    })
    .await
}

use std::{fs, sync::Arc};

use tempfile::TempDir;
use tokio::sync::watch;

use super::*;
use crate::{
    auth::AuthService,
    config::{Config, Storage},
    db::{
        Database,
        models::{Object, User},
    },
    storage::{ObjectStore, StorageError},
};

async fn fixture(storage: Option<Storage>) -> (TempDir, SyncService) {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("config.toml");
    fs::write(&file, "server.public_url = 'http://localhost'").unwrap();
    let mut config = Config::load(file).unwrap();
    if let Some(storage) = storage {
        config.storage = storage;
    }
    let db = Database::open(&config.database).await.unwrap();
    db.migrate().await.unwrap();
    let store = ObjectStore::open(&config.storage).await.unwrap();
    let s = SyncService::new(
        AuthService::new(db, Arc::new(config)),
        store,
        watch::channel(()).1,
    );
    run_sql(&s, "INSERT INTO users (user_id) VALUES ('alice'), ('bob')").await;
    (tmp, s)
}

async fn run_sql(s: &SyncService, stmt: &str) {
    s.db.write(None, async |tx| sql::statement(stmt).exec(tx).await)
        .await
        .unwrap();
}

fn sha(n: u16) -> String {
    format!("{n:040x}")
}

async fn object(s: &SyncService, user: &str, n: u16, kind: &str) -> ObjectKey {
    let key = ObjectKey::new(user, &sha(n)).unwrap();
    s.store.write(&key, vec![0, 1]).await.unwrap();
    s.db.write(Some(user), async |tx| {
        sql::statement(
            "INSERT INTO objects(user_id, sha, kind, size_bytes, state, storage_key, protect_until, changed_at)
             VALUES ($1, $2, $3, 2, 'ready', $4, 0, 0)"
        ).bind(user).bind(sha(n)).bind(kind).bind(key.as_str()).exec(tx).await?;
        sql::statement("UPDATE users SET used_bytes = used_bytes + 2, pending_bytes = pending_bytes + 2 WHERE user_id = $1")
            .bind(user).exec(tx).await
    }).await.unwrap();
    key
}

async fn usage(s: &SyncService, user: &str) -> (i64, i64) {
    let row =
        s.db.read(async |conn| User::filter_by_user_id(user).get(conn).await)
            .await
            .unwrap();
    (row.used_bytes, row.pending_bytes)
}

async fn seed(s: &SyncService) {
    for (i, kind) in [
        "commit", "tree", "blob", "commit", "tree", "chunks", "blob", "commit", "tree", "commit",
        "tree", "tree", "blob", "blob", "blob", "commit",
    ]
    .iter()
    .enumerate()
    {
        object(s, "alice", (i + 1) as u16, kind).await;
    }
    s.db.write(Some("alice"), async |tx| {
        sql::statement("UPDATE objects SET first_committed_at = 1 WHERE sha < $1 OR sha > $2")
            .bind(sha(12)).bind(sha(14)).exec(tx).await?;
        sql::statement("UPDATE objects SET active_heads = 1 WHERE sha <= $1").bind(sha(3)).exec(tx).await?;
        sql::statement("UPDATE objects SET protect_until = 9223372036854775807 WHERE sha = $1").bind(sha(12)).exec(tx).await?;
        sql::statement("UPDATE users SET current_bytes = 6, pending_bytes = 6 WHERE user_id = 'alice'").exec(tx).await?;
        for (source, ordinal, target, kind) in [
            (1,0,2,"tree"),(2,0,3,"blob"),(4,0,5,"tree"),(5,0,6,"chunks"),
            (6,0,7,"blob"),(6,1,7,"blob"),(8,0,9,"tree"),(9,0,3,"blob"),
            (10,0,11,"tree"),(12,0,13,"blob"),(12,1,99,"blob"),(16,0,11,"tree"),
        ] {
            sql::statement("INSERT INTO object_edges VALUES ('alice',$1,$2,$3,$4)")
                .bind(sha(source)).bind(i64::from(ordinal)).bind(sha(target)).bind(kind).exec(tx).await?;
        }
        sql::statement("INSERT INTO libraries (user_id, library_id, name, head_sha, head_seq, deleted_at, purge_at)
            VALUES ('alice','active','A',$1,3,NULL,NULL), ('alice','trash','B',$2,1,1,2)")
            .bind(sha(1)).bind(sha(8)).exec(tx).await?;
        sql::statement("INSERT INTO library_commits VALUES ('alice','active',1,$1,NULL,1,1,'',''),
            ('alice','active',3,$2,$3,3,3,'',''), ('alice','trash',1,$4,NULL,1,1,'','')")
            .bind(sha(4)).bind(sha(1)).bind(sha(16)).bind(sha(8)).exec(tx).await?;
        sql::statement("INSERT INTO exports(user_id, export_id, state, history, created_at)
            VALUES ('alice','zip','running',FALSE,1)").exec(tx).await?;
        sql::statement("INSERT INTO export_roots VALUES ('alice','zip','gone','C',1,$1)")
            .bind(sha(10)).exec(tx).await?;
        Ok(())
    }).await.unwrap();
}

#[tokio::test]
async fn protects_current_history_trash_exports_and_partial_uploads_but_not_commit_parents() {
    let (_tmp, s) = fixture(None).await;
    seed(&s).await;
    let bob = object(&s, "bob", 14, "blob").await;
    let plan = preview(&s.db, "alice").await.unwrap();
    assert_eq!((plan.objects, plan.bytes), (3, 6));
    assert_eq!(usage(&s, "alice").await, (32, 6));
    let pending = collect(&s, "alice", true, None).await.unwrap();
    assert_eq!((pending.objects, pending.bytes), (1, 2));
    assert_eq!(usage(&s, "alice").await, (30, 4));
    let rest = collect(&s, "alice", false, None).await.unwrap();
    assert_eq!((rest.objects, rest.bytes), (2, 4));
    assert_eq!(usage(&s, "alice").await, (26, 4));
    let mut ids =
        s.db.read(async |conn| {
            Object::filter(Object::fields().user_id().eq("alice"))
                .exec(conn)
                .await
        })
        .await
        .unwrap()
        .into_iter()
        .map(|row| row.sha)
        .collect::<Vec<_>>();
    ids.sort();
    assert_eq!(ids, (1..=13).map(sha).collect::<Vec<_>>());
    assert_eq!(s.store.read(&bob).await.unwrap(), [0, 1]);
    assert_eq!(usage(&s, "bob").await, (2, 2));
}

#[tokio::test]
async fn inconsistent_snapshots_abort_before_marking() {
    let (_tmp, s) = fixture(None).await;
    seed(&s).await;
    for (damage, repair) in [
        (
            "UPDATE libraries SET head_seq = 2 WHERE library_id = 'active'",
            "UPDATE libraries SET head_seq = 3 WHERE library_id = 'active'",
        ),
        (
            "UPDATE objects SET active_heads = 2 WHERE active_heads = 1",
            "UPDATE objects SET active_heads = 1 WHERE active_heads = 2",
        ),
        (
            "UPDATE object_edges SET target_kind = 'tree' WHERE target_kind = 'chunks'",
            "",
        ),
    ] {
        run_sql(&s, damage).await;
        assert!(collect(&s, "alice", false, None).await.is_err());
        assert_eq!(usage(&s, "alice").await, (32, 6));
        if !repair.is_empty() {
            run_sql(&s, repair).await;
        }
    }
}

#[tokio::test]
async fn lost_storage_preserves_billing_and_recovery_settles_only_the_original_key() {
    let (tmp, s) = fixture(None).await;
    let old = object(&s, "alice", 1, "blob").await;
    let Storage::Fs { root } = &s.config.storage else {
        unreachable!()
    };
    let moved = tmp.path().join("moved");
    fs::rename(root, &moved).unwrap();
    assert!(collect(&s, "alice", false, None).await.is_err());
    assert_eq!(usage(&s, "alice").await, (2, 2));
    let row =
        s.db.read(async |conn| Object::filter_by_storage_key(old.as_str()).get(conn).await)
            .await
            .unwrap();
    assert_eq!(row.state, "deleting");
    fs::rename(moved, root).unwrap();
    s.store.purge(&old).await.unwrap();
    recover(&s).await.unwrap();
    assert_eq!(usage(&s, "alice").await, (0, 0));
    let new = object(&s, "alice", 1, "blob").await;
    assert!(
        !settle(
            &s,
            "alice",
            &Candidate {
                key: old,
                sha: sha(1),
                size: 2,
                pending: true,
                deleting: true
            }
        )
        .await
        .unwrap()
    );
    assert_eq!(s.store.read(&new).await.unwrap(), [0, 1]);
    assert_eq!(usage(&s, "alice").await, (2, 2));
}

#[tokio::test]
async fn concurrent_collection_settles_once_and_honors_the_deleting_accounts_protection() {
    let (_tmp, s) = fixture(None).await;
    let key = object(&s, "alice", 1, "blob").await;
    run_sql(
        &s,
        "UPDATE users SET state = 'deleting' WHERE user_id = 'alice'",
    )
    .await;
    run_sql(&s, "UPDATE objects SET protect_until = 9223372036854775807").await;
    assert_eq!(collect(&s, "alice", false, None).await.unwrap().objects, 0);
    run_sql(&s, "UPDATE objects SET protect_until = 0").await;
    let (a, b) = tokio::join!(
        collect(&s, "alice", false, None),
        collect(&s, "alice", false, None)
    );
    assert_eq!(a.unwrap().objects + b.unwrap().objects, 1);
    assert_eq!(usage(&s, "alice").await, (0, 0));
    assert_eq!(s.store.read(&key).await, Err(StorageError::NotFound));
}

#[tokio::test]
#[ignore = "requires a disposable S3 prefix with ListObjectVersions support"]
async fn s3_purge_confirms_removal_before_releasing_usage() {
    let storage = Config::load(std::env::var_os("QUIET_SYNC_TEST_CONFIG").unwrap())
        .unwrap()
        .storage;
    assert!(matches!(storage, Storage::S3(_)));
    let (_tmp, s) = fixture(Some(storage)).await;
    let key = object(&s, "alice", 1, "blob").await;
    assert_eq!(preview(&s.db, "alice").await.unwrap().bytes, 2);
    assert_eq!(s.store.read(&key).await.unwrap(), [0, 1]);
    assert_eq!(collect(&s, "alice", false, None).await.unwrap().bytes, 2);
    assert_eq!(s.store.read(&key).await, Err(StorageError::NotFound));
    assert_eq!(usage(&s, "alice").await, (0, 0));
}

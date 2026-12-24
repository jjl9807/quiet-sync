use std::{fs, path::PathBuf, sync::Arc};

use sha2::{Digest, Sha256};
use tempfile::TempDir;
use toasty::create;
use tokio::sync::watch;

use super::*;
use crate::{
    auth::AuthService,
    config::Storage,
    db::{
        Database,
        models::{ObjectEdge, Session, User},
    },
    storage::ObjectStore,
};

async fn setup(extra: &str) -> (TempDir, SyncService) {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("config.toml");
    fs::write(
        &path,
        format!("server.public_url = 'http://localhost'\n{extra}"),
    )
    .unwrap();
    let config = Config::load(path).unwrap();
    (tmp, service(config).await)
}

async fn service(config: Config) -> SyncService {
    let db = Database::open(&config.database).await.unwrap();
    db.migrate().await.unwrap();
    let store = ObjectStore::open(&config.storage).await.unwrap();
    SyncService::new(
        AuthService::new(db, Arc::new(config)),
        store,
        watch::channel(()).1,
    )
}

async fn device(s: &SyncService, id: &str) -> Principal {
    let raw = format!("qs_{id:0>43}");
    let digest = format!("{:x}", Sha256::digest(format!("device\0{raw}")));
    s.db.write(None, async |tx| {
        create!(User { user_id: id }).exec(tx).await?;
        create!(Session {
            session_id: id,
            user_id: id,
            scope: "device",
            token_digest: digest,
            device_id: "device",
            kind: "desktop",
            created_at: now(),
            last_seen_at: now(),
            expires_at: now() + 3600000,
        })
        .exec(tx)
        .await?;
        Ok(())
    })
    .await
    .unwrap();
    s.auth.authenticate(&raw, "device").await.unwrap()
}

fn frame(kind: Kind, bytes: &[u8]) -> Frame {
    Frame {
        sha: model::hash(kind, bytes),
        kind,
        body: Bytes::copy_from_slice(bytes),
    }
}

async fn usage(s: &SyncService, who: &str) -> (i64, i64, i64) {
    let user =
        s.db.read(async |conn| User::filter_by_user_id(who).get(conn).await)
            .await
            .unwrap();
    (user.used_bytes, user.pending_bytes, user.reserved_bytes)
}

#[tokio::test]
async fn concurrent_uploads_deduplicate_per_user_and_reserve_only_available_bytes() {
    let (_tmp, s) = setup("data.default_quota = '4B'").await;
    let (alice, bob) = (device(&s, "alice").await, device(&s, "bob").await);
    let first = frame(Kind::Blob, b"a\0");
    let (a, b) = tokio::join!(
        upload(&s, &alice, vec![first.clone(), first.clone()]),
        upload(&s, &alice, vec![first.clone()]),
    );
    a.unwrap();
    b.unwrap();
    assert_eq!(usage(&s, "alice").await, (2, 2, 0));
    assert!(read(&s, "bob", &first.sha).await.unwrap().is_none());
    upload(&s, &bob, vec![first.clone()]).await.unwrap();
    assert_eq!(usage(&s, "bob").await, (2, 2, 0));
    assert_ne!(
        ready(&s, "alice", &first.sha)
            .await
            .unwrap()
            .unwrap()
            .storage_key,
        ready(&s, "bob", &first.sha)
            .await
            .unwrap()
            .unwrap()
            .storage_key
    );

    let (a, b) = tokio::join!(
        upload(&s, &alice, vec![frame(Kind::Blob, b"xy")]),
        upload(&s, &alice, vec![frame(Kind::Blob, b"yz")]),
    );
    assert!(matches!(
        (a, b),
        (Err(Error::Quota), Ok(())) | (Ok(()), Err(Error::Quota))
    ));
    upload(&s, &alice, vec![first, frame(Kind::Blob, b"")])
        .await
        .unwrap();
    assert_eq!(usage(&s, "alice").await, (4, 4, 0));
}

#[tokio::test]
async fn hourly_transfer_counts_duplicates_across_restarts_and_resets_in_the_next_hour() {
    let (tmp, s) = setup("limits.max_upload_per_hour = '4B'").await;
    let alice = device(&s, "alice").await;
    let blob = frame(Kind::Blob, b"ab");
    upload(&s, &alice, vec![blob.clone(), blob.clone()])
        .await
        .unwrap();
    drop(s);
    let s = service(Config::load(tmp.path().join("config.toml")).unwrap()).await;
    assert!(matches!(
        upload(&s, &alice, vec![blob.clone()]).await,
        Err(Error::RateLimited(1..=3600))
    ));
    s.db.write(Some("alice"), async |tx| {
        sql::statement("UPDATE users SET upload_hour = upload_hour - 1 WHERE user_id = 'alice'")
            .exec(tx)
            .await
    })
    .await
    .unwrap();
    upload(&s, &alice, vec![blob]).await.unwrap();
    let owner =
        s.db.read(async |conn| User::filter_by_user_id("alice").get(conn).await)
            .await
            .unwrap();
    assert_eq!(owner.upload_bytes, 2);
    assert_eq!(usage(&s, "alice").await, (2, 2, 0));
}

#[tokio::test]
async fn waiting_for_an_abandoned_upload_charges_traffic_once() {
    let (_tmp, s) = setup("limits.max_upload_per_hour = '2B'").await;
    let alice = device(&s, "alice").await;
    let blob = frame(Kind::Blob, b"ab");
    interrupted(&s, "alice", &blob).await;
    let (request, recovery) = tokio::join!(upload(&s, &alice, vec![blob]), async {
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        recover_pending(&s).await
    });
    recovery.unwrap();
    request.unwrap();
    let owner =
        s.db.read(async |conn| User::filter_by_user_id("alice").get(conn).await)
            .await
            .unwrap();
    assert_eq!(owner.upload_bytes, 2);
    assert_eq!(usage(&s, "alice").await, (2, 2, 0));
}

fn path(s: &SyncService, key: &str) -> PathBuf {
    let Storage::Fs { root } = &s.config.storage else {
        unreachable!()
    };
    root.join(key)
}

async fn interrupted(s: &SyncService, owner: &str, object: &Frame) -> ObjectKey {
    let key = ObjectKey::new(owner, &object.sha).unwrap();
    let size = object.body.len() as i64;
    s.db.write(Some(owner), async |tx| {
        create!(Object {
            user_id: owner,
            sha: &object.sha,
            kind: object.kind.as_str(),
            size_bytes: size,
            state: "writing",
            storage_key: key.as_str(),
            protect_until: 0,
            changed_at: now(),
        })
        .exec(tx)
        .await?;
        sql::statement("UPDATE users SET reserved_bytes = reserved_bytes + $1 WHERE user_id = $2")
            .bind(size)
            .bind(owner)
            .exec(tx)
            .await?;
        Ok(())
    })
    .await
    .unwrap();
    key
}

#[tokio::test]
async fn recovery_validates_the_final_key_and_only_the_associated_part() {
    let (_tmp, s) = setup("").await;
    device(&s, "alice").await;
    let file = frame(Kind::Blob, b"abc");
    let manifest = frame(
        Kind::Tree,
        &serde_json::to_vec(&json!([
            {"name":"a","kind":"file","size":3,"sha":file.sha},
            {"name":"b","kind":"file","size":3,"sha":file.sha},
        ]))
        .unwrap(),
    );
    let file_key = interrupted(&s, "alice", &file).await;
    s.store.write(&file_key, file.body.to_vec()).await.unwrap();
    let tree_key = interrupted(&s, "alice", &manifest).await;
    let tree_part = path(&s, tree_key.as_str()).with_extension("part");
    fs::create_dir_all(tree_part.parent().unwrap()).unwrap();
    fs::write(&tree_part, &manifest.body).unwrap();

    let truncated = frame(Kind::Blob, b"truncated");
    let broken = interrupted(&s, "alice", &truncated).await;
    let broken_part = path(&s, broken.as_str()).with_extension("part");
    fs::create_dir_all(broken_part.parent().unwrap()).unwrap();
    fs::write(&broken_part, b"tr").unwrap();
    let unrelated = broken_part.with_file_name("unrelated.part");
    fs::write(&unrelated, b"keep").unwrap();

    let wrong = frame(Kind::Blob, b"xyz");
    let wrong_key = interrupted(&s, "alice", &wrong).await;
    s.store.write(&wrong_key, b"zyx".to_vec()).await.unwrap();
    interrupted(&s, "alice", &frame(Kind::Blob, b"absent")).await;

    assert!(read(&s, "alice", &file.sha).await.unwrap().is_none());
    recover(&s.db, &s.store, &s.config).await.unwrap();
    recover(&s.db, &s.store, &s.config).await.unwrap();
    let total = manifest.body.len() as i64 + 3;
    assert_eq!(usage(&s, "alice").await, (total, total, 0));
    assert!(!tree_part.exists() && !broken_part.exists() && !path(&s, wrong_key.as_str()).exists());
    assert_eq!(fs::read(unrelated).unwrap(), b"keep");
    assert_eq!(
        read(&s, "alice", &manifest.sha)
            .await
            .unwrap()
            .unwrap()
            .body,
        manifest.body
    );
    let edges =
        s.db.read(async |conn| {
            ObjectEdge::all()
                .order_by(ObjectEdge::fields().ordinal().asc())
                .exec(conn)
                .await
        })
        .await
        .unwrap();
    assert_eq!(edges.len(), 2);
    for (n, edge) in edges.iter().enumerate() {
        assert_eq!(edge.ordinal, n as i64);
        assert_eq!(edge.target_sha, file.sha);
        assert_eq!(edge.target_kind, "blob");
    }
}

#[tokio::test]
async fn background_recovery_skips_active_keys_until_the_request_drops() {
    let (_tmp, s) = setup("").await;
    device(&s, "alice").await;
    let blob = frame(Kind::Blob, b"123");
    let key = interrupted(&s, "alice", &blob).await;
    let guard = s
        .traffic
        .claim(vec![key.as_str().to_owned()])
        .unwrap()
        .unwrap();
    recover_pending(&s).await.unwrap();
    assert_eq!(usage(&s, "alice").await, (0, 0, 3));
    drop(guard);
    recover_pending(&s).await.unwrap();
    assert_eq!(usage(&s, "alice").await, (0, 0, 0));
}

#[tokio::test]
#[ignore = "requires QUIET_SYNC_TEST_CONFIG with a dedicated S3 prefix"]
async fn s3_redelivery_completes_a_reserved_or_late_upload_once() {
    let path = std::env::var_os("QUIET_SYNC_TEST_CONFIG").unwrap();
    let storage = Config::load(path).unwrap().storage;
    assert!(matches!(storage, Storage::S3(_)));
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("config.toml");
    fs::write(&path, "server.public_url = 'http://localhost'").unwrap();
    let mut config = Config::load(path).unwrap();
    config.storage = storage;
    let s = service(config).await;
    let alice = device(&s, "alice").await;
    let absent = frame(Kind::Blob, b"abc");
    let late = frame(Kind::Blob, b"123");
    let a = interrupted(&s, "alice", &absent).await;
    let b = interrupted(&s, "alice", &late).await;
    recover(&s.db, &s.store, &s.config).await.unwrap();
    assert_eq!(usage(&s, "alice").await, (0, 0, 6));
    s.store.write(&b, late.body.to_vec()).await.unwrap();
    upload(&s, &alice, vec![absent.clone(), late.clone()])
        .await
        .unwrap();
    assert_eq!(usage(&s, "alice").await, (6, 6, 0));
    for (frame, key) in [(absent, a), (late, b)] {
        let row = ready(&s, "alice", &frame.sha).await.unwrap().unwrap();
        assert_eq!(row.storage_key, key.as_str());
        assert_eq!(load(&s, &row).await.unwrap().body, frame.body);
        s.store.delete(&key).await.unwrap();
    }
}

fn payload(shas: &[String]) -> Payload {
    Payload(serde_json::to_vec(&json!({"shas":shas})).unwrap().into())
}

#[tokio::test]
async fn missing_checks_a_thousand_ids_and_only_extends_ready_objects() {
    let (_tmp, s) = setup("").await;
    let alice = device(&s, "alice").await;
    let blob = frame(Kind::Blob, b"x");
    let tree = frame(Kind::Tree, b"[]");
    let writing = frame(Kind::Blob, b"y");
    upload(&s, &alice, vec![blob.clone(), tree.clone()])
        .await
        .unwrap();
    interrupted(&s, "alice", &writing).await;
    s.db.write(Some("alice"), async |tx| {
        sql::statement("UPDATE objects SET protect_until = CASE WHEN kind = 'tree' THEN 9223372036854775807 ELSE 0 END").exec(tx).await
    }).await.unwrap();
    let mut ids: Vec<_> = (0..997).map(|n| format!("{n:040x}")).collect();
    ids.push(writing.sha.clone());
    let expected = ids.clone();
    ids.extend([blob.sha.clone(), tree.sha.clone()]);
    let time = now();
    let Json(data) = missing(State(s.clone()), Device(alice.clone()), payload(&ids))
        .await
        .unwrap();
    assert_eq!(data, json!({"missing":expected}));
    assert!(
        ready(&s, "alice", &blob.sha)
            .await
            .unwrap()
            .unwrap()
            .protect_until
            >= deadline(&s.config, time)
    );
    assert_eq!(
        ready(&s, "alice", &tree.sha)
            .await
            .unwrap()
            .unwrap()
            .protect_until,
        i64::MAX
    );
    ids.push(blob.sha.clone());
    assert!(matches!(
        missing(State(s.clone()), Device(alice), payload(&ids)).await,
        Err(Error::Invalid)
    ));
}

#[tokio::test]
async fn batch_keeps_binary_bytes_and_reports_corruption_of_ready_objects() {
    let (_tmp, s) = setup("").await;
    let alice = device(&s, "alice").await;
    let blob = frame(Kind::Blob, b"\n\0");
    let tree = frame(Kind::Tree, b"[ ]");
    let mut data = vec![];
    for frame in [&blob, &tree] {
        frame.append_to(&mut data);
    }
    let Json(reply) = upload_batch(
        State(s.clone()),
        Device(alice.clone()),
        Payload(data.clone().into()),
    )
    .await
    .unwrap();
    assert_eq!(reply, json!({}));
    let query = [blob.sha.clone(), "0".repeat(40), tree.sha.clone()];
    let result = batch(State(s.clone()), Device(alice.clone()), payload(&query))
        .await
        .unwrap();
    assert_eq!(result.headers()[header::CONTENT_TYPE], MIME);
    assert_eq!(
        axum::body::to_bytes(result.into_body(), 1024)
            .await
            .unwrap(),
        data
    );
    let row = ready(&s, "alice", &blob.sha).await.unwrap().unwrap();
    let file = path(&s, &row.storage_key);
    fs::write(&file, b"xx").unwrap();
    assert!(matches!(
        batch(State(s.clone()), Device(alice.clone()), payload(&query)).await,
        Err(Error::Unavailable)
    ));
    assert!(matches!(
        upload(&s, &alice, vec![blob.clone()]).await,
        Err(Error::Unavailable)
    ));
    fs::remove_file(file).unwrap();
    assert!(matches!(
        read(&s, "alice", &blob.sha).await,
        Err(Error::Unavailable)
    ));
}

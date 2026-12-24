use serde_json::json;
use toasty::{create, sql};

use super::*;
use crate::{
    auth::AuthService,
    config::Config,
    db::{Database, models::Object},
    storage::{ObjectKey, ObjectStore},
};

fn entries(value: serde_json::Value) -> Vec<Entry> {
    model::tree(&serde_json::to_vec(&value).unwrap()).unwrap()
}

#[test]
fn changed_directories_and_replaced_files() -> Result<()> {
    let sha = "a".repeat(40);
    let dir = |name| json!({"name":name,"kind":"dir","sha":sha});
    let file = |name| json!({"name":name,"kind":"file","sha":sha,"size":0});
    let before = entries(json!([file("a"), dir("b"), dir("same")]));
    let after = entries(json!([dir("a"), file("b"), dir("same")]));
    let mut diff = Diff::default();
    let mut stack = vec![];
    diff.compare("notes/", &before, &after, &mut stack)?;
    assert_eq!(diff.paths, 2);
    assert_eq!(diff.before["notes/a"].size, 0);
    assert_eq!(diff.after["notes/b"].size, 0);
    assert_eq!(
        stack,
        [
            ("notes/a/".into(), None, Some(sha.clone())),
            ("notes/b/".into(), Some(sha), None),
        ]
    );
    Ok(())
}

#[test]
fn diff_counts_added_and_deleted_paths_together() -> Result<()> {
    let file =
        entries(json!([{"name":".quiet-folder","kind":"file","sha":"b".repeat(40),"size":0}]));
    let mut diff = Diff::default();
    for n in 0..MAX_CHANGES {
        diff.compare(&format!("{n}/"), &file, &[], &mut vec![])?;
    }
    assert!(matches!(
        diff.compare("", &[], &file, &mut vec![]),
        Err(Error::TooLarge)
    ));
    Ok(())
}

// Seed confirmed objects directly to exercise traversal independently of the upload routes.
async fn save(s: &SyncService, kind: Kind, data: impl Into<Vec<u8>>) -> Result<String> {
    let body = data.into();
    let sha = model::hash(kind, &body);
    let size = body.len() as i64;
    let key = ObjectKey::new("owner", &sha)?;
    s.store.write(&key, body).await?;
    s.db.write(Some("owner"), async |tx| {
        create!(Object {
            user_id: "owner",
            sha: &sha,
            kind: kind.as_str(),
            size_bytes: size,
            state: "ready",
            storage_key: key.as_str(),
            changed_at: 1,
            protect_until: 100,
        })
        .exec(tx)
        .await?;
        Ok(())
    })
    .await?;
    Ok(sha)
}

#[tokio::test]
async fn chunked_file_requires_every_block_in_order_and_an_exact_file_id() -> Result<()> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, r#"server.public_url = "https://sync.example.org""#).unwrap();
    let cfg = Config::load(path).unwrap();
    let store = ObjectStore::open(&cfg.storage).await?;
    let db = Database::open(&cfg.database).await?;
    db.migrate().await?;
    db.write(None, async |tx| {
        sql::statement("INSERT INTO users (user_id) VALUES ('owner')")
            .exec(tx)
            .await?;
        Ok(())
    })
    .await?;
    let auth = AuthService::new(db, Arc::new(cfg));
    let s = SyncService::new(auth, store, tokio::sync::watch::channel(()).1);

    // The whole file is four identical 8 MiB runs of 'y' followed by 'x'.
    let whole = "cd484290fe0b2eee0bab2081b4e0be987d04da4e";
    let size = CHUNK_SIZE * 4 + 1;
    let part = save(&s, Kind::Blob, vec![b'y'; CHUNK_SIZE as usize]).await?;
    let last = model::hash(Kind::Blob, b"x");
    let list =
        |sha: &str| json!({"size":size,"sha":sha,"chunks":[part,part,part,part,last]}).to_string();
    let manifest = save(&s, Kind::Chunks, list(whole)).await?;
    let tree = save(
        &s,
        Kind::Tree,
        json!([{
            "kind":"file","name":"notes.bin","sha":whole,"size":size,"chunks":manifest
        }])
        .to_string(),
    )
    .await?;
    let id = save(
        &s,
        Kind::Commit,
        json!({
            "v":1,"tree":tree,"parent":null,"time":1,"device":"d","device_name":"d",
            "enc":"none","format":6,"message":"","app":"0.2.16"
        })
        .to_string(),
    )
    .await?;
    assert!(
        matches!(snapshots(&s, "owner", None, &id).await, Err(Error::Missing(ids)) if ids == [last.as_str()])
    );
    assert!(
        matches!(snapshots(&s, "other", None, &id).await, Err(Error::Missing(ids)) if ids == [id.as_str()])
    );
    // Changes need only the two metadata frames, even before the last block arrives.
    let delta = diff(&s, "owner", None, Some(&id)).await?.unwrap();
    assert_eq!(delta.after["notes.bin"].sha, whole);
    assert_eq!(delta.inline.len(), 2);
    assert!(diff(&s, "owner", Some(whole), Some(&id)).await?.is_none());
    assert_eq!(save(&s, Kind::Blob, b"x").await?, last);
    let (_, snap) = snapshots(&s, "owner", None, &id).await?;
    assert_eq!(snap.files["notes.bin"].sha, whole);
    let wrong = "0".repeat(40);
    let mut file = File {
        sha: whole.to_owned(),
        size,
        chunks: Some(save(&s, Kind::Chunks, list(&wrong)).await?),
    };
    assert_eq!(
        snap.objects,
        HashSet::from([id, tree, manifest, part, last])
    );
    let mut reader = Reader::new(&s, "owner");
    let mut ids = HashSet::new();
    assert!(matches!(
        reader.verify(&file, false, &mut ids).await,
        Err(Error::BadObject)
    ));
    file.sha = wrong;
    assert!(matches!(
        reader.verify(&file, false, &mut ids).await,
        Err(Error::BadObject)
    ));
    Ok(())
}

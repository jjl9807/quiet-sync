use std::fs;

use super::*;

const SHA: &str = "abcdef0123456789abcdef0123456789abcdef01";

#[test]
fn persisted_keys_belong_to_the_exact_user_and_object() {
    let key = ObjectKey::new("user_1", SHA).unwrap();
    assert!(
        key.as_str()
            .starts_with(&format!("objects/user_1/ab/{SHA}-"))
    );
    let load = ObjectKey::from_stored;
    assert_eq!(load("user_1", SHA, key.as_str()).unwrap(), key);
    assert!(load("user_2", SHA, key.as_str()).is_err());
    assert!(load("user_1", &"0".repeat(40), key.as_str()).is_err());
    assert!(load("user_1", SHA, &format!("{}.part", key.as_str())).is_err());
    assert!(load("user_1", SHA, &key.as_str().replace("/ab/", "/00/")).is_err());
    for user in ["", "../user_1", ".", "a/b", "x\\y"] {
        assert_eq!(ObjectKey::new(user, SHA), Err(StorageError::InvalidKey));
    }
    for sha in ["bad", &SHA.to_uppercase(), &"g".repeat(40), &"é".repeat(20)] {
        assert_eq!(ObjectKey::new("user_1", sha), Err(StorageError::InvalidKey));
    }
}

#[tokio::test]
async fn immutable_keys_survive_restart_and_late_deletion() {
    let tmp = tempfile::tempdir().unwrap();
    let config = Storage::Fs {
        root: tmp.path().join("a/b"),
    };
    exercise_store(&config).await;
}

#[tokio::test]
#[ignore = "requires QUIET_SYNC_TEST_CONFIG with a dedicated S3 prefix"]
async fn s3_round_trip() {
    let path = std::env::var_os("QUIET_SYNC_TEST_CONFIG").unwrap();
    let config = crate::config::Config::load(path).unwrap();
    assert!(matches!(config.storage, Storage::S3(_)));
    exercise_store(&config.storage).await;
}

async fn exercise_store(config: &Storage) {
    let store = ObjectStore::open(config).await.unwrap();
    store.check().await.unwrap();
    assert!(store.available().await);
    let old = ObjectKey::new("alice", SHA).unwrap();
    let new = ObjectKey::new("alice", SHA).unwrap();
    let other = ObjectKey::new("bob", SHA).unwrap();
    assert_ne!(old, new);
    store.write(&old, vec![0xff, 0]).await.unwrap();
    assert_eq!(
        store.write(&old, vec![9]).await,
        Err(StorageError::AlreadyExists)
    );
    store.write(&other, vec![]).await.unwrap();
    drop(store);
    let store = ObjectStore::open(config).await.unwrap();
    store.verify_size(&old, 2).await.unwrap();
    assert_eq!(
        store.verify_size(&old, 3).await,
        Err(StorageError::Verification)
    );
    assert_eq!(store.read(&old).await.unwrap(), [0xff, 0]);
    store.delete(&old).await.unwrap();
    store.write(&new, vec![2]).await.unwrap();
    store.delete(&old).await.unwrap();
    assert_eq!(store.read(&old).await, Err(StorageError::NotFound));
    assert_eq!(
        store.verify_size(&old, 0).await,
        Err(StorageError::NotFound)
    );
    assert_eq!(store.read(&new).await.unwrap(), [2]);
    assert!(store.read(&other).await.unwrap().is_empty());
    store.delete(&new).await.unwrap();
    store.delete(&other).await.unwrap();
}

#[tokio::test]
async fn concurrent_publication_has_exactly_one_winner() {
    let tmp = tempfile::tempdir().unwrap();
    let store = ObjectStore::open(&Storage::Fs {
        root: tmp.path().into(),
    })
    .await
    .unwrap();
    let key = ObjectKey::new("alice", SHA).unwrap();
    let (a, b) = tokio::join!(store.write(&key, vec![1]), store.write(&key, vec![2]));
    let expected = match (a, b) {
        (Ok(()), Err(StorageError::AlreadyExists)) => 1,
        (Err(StorageError::AlreadyExists), Ok(())) => 2,
        results => panic!("unexpected results {results:?}"),
    };
    assert_eq!(store.read(&key).await.unwrap(), [expected]);
    assert!(
        !tmp.path()
            .join(key.as_str())
            .with_extension("part")
            .exists()
    );
}

#[tokio::test]
async fn interrupted_writes_are_neither_published_nor_overwritten() {
    let tmp = tempfile::tempdir().unwrap();
    let store = ObjectStore::open(&Storage::Fs {
        root: tmp.path().into(),
    })
    .await
    .unwrap();
    let key = ObjectKey::new("alice", SHA).unwrap();
    let part = tmp.path().join(key.as_str()).with_extension("part");
    fs::create_dir_all(part.parent().unwrap()).unwrap();
    fs::write(&part, b"interrupted").unwrap();
    assert_eq!(
        store.write(&key, vec![3]).await,
        Err(StorageError::AlreadyExists)
    );
    assert_eq!(store.read(&key).await, Err(StorageError::NotFound));
    assert_eq!(fs::read(part).unwrap(), b"interrupted");
}

#[tokio::test]
async fn a_lost_root_is_not_an_absent_object() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("store");
    let store = ObjectStore::open(&Storage::Fs { root: root.clone() })
        .await
        .unwrap();
    let key = ObjectKey::new("alice", SHA).unwrap();
    store.write(&key, vec![1]).await.unwrap();
    fs::rename(&root, tmp.path().join("old")).unwrap();
    assert!(!store.available().await);
    assert_eq!(store.read(&key).await, Err(StorageError::Unavailable));
    assert_eq!(
        store.verify_size(&key, 1).await,
        Err(StorageError::Unavailable)
    );
    assert_eq!(store.delete(&key).await, Err(StorageError::Unavailable));
    assert_eq!(
        store.write(&key, vec![]).await,
        Err(StorageError::Unavailable)
    );
    assert!(!root.exists());
    #[cfg(unix)]
    {
        fs::create_dir(&root).unwrap();
        assert!(!store.available().await);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn refuses_symlinks_inside_the_store() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("store");
    let store = ObjectStore::open(&Storage::Fs { root: root.clone() })
        .await
        .unwrap();
    std::os::unix::fs::symlink(tmp.path(), root.join("objects")).unwrap();
    let key = ObjectKey::new("alice", SHA).unwrap();
    assert_eq!(
        store.write(&key, vec![]).await,
        Err(StorageError::Unavailable)
    );
    assert_eq!(store.read(&key).await, Err(StorageError::Unavailable));
    assert_eq!(store.delete(&key).await, Err(StorageError::Unavailable));
}

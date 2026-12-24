//! Permanent deletion for objects and archives. Only the database owner can authorize a physical key.

use super::{ObjectKey, ObjectStore, Result, StorageError};

impl ObjectStore {
    pub(crate) async fn purge(&self, key: &ObjectKey) -> Result<()> {
        if self.local.is_some() {
            return self.delete(key).await;
        }
        let path = key.as_str();
        for (_, id) in self.versions(path).await? {
            self.operator.delete_with(path).version(&id).await?;
        }
        if !self.versions(path).await?.is_empty() || self.operator.exists(path).await? {
            return Err(StorageError::Verification);
        }
        if !self.available().await {
            return Err(StorageError::Unavailable);
        }
        Ok(())
    }

    async fn versions(&self, path: &str) -> Result<Vec<(bool, String)>> {
        let mut entries = self
            .operator
            .list_with(path)
            .recursive(true)
            .versions(true)
            .deleted(true)
            .await?;
        // Purge hidden data before the current version and all data before any delete markers.
        entries.sort_by_key(|entry| (entry.metadata().is_deleted(), entry.metadata().is_current()));
        let mut versions = Vec::new();
        for entry in entries {
            if entry.path() != path {
                continue;
            }
            // "null" is an actual S3 version ID, including objects created before versioning was enabled.
            let meta = entry.metadata();
            let id = meta
                .version()
                .filter(|id| !id.is_empty())
                .ok_or(StorageError::Verification)?;
            versions.push((meta.is_deleted(), id.to_owned()));
        }
        Ok(versions)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, Storage};

    #[tokio::test]
    #[ignore = "requires a disposable S3 prefix with ListObjectVersions support"]
    async fn s3_purge_removes_versions_and_markers_for_only_the_exact_key() {
        let mut config = Config::load(std::env::var_os("QUIET_SYNC_TEST_CONFIG").unwrap()).unwrap();
        let Storage::S3(bucket) = &mut config.storage else {
            panic!("this test requires S3 storage");
        };
        bucket.prefix = format!(
            "{}/gc-{}/",
            bucket.prefix.trim_end_matches('/'),
            uuid::Uuid::new_v4()
        );
        let store = ObjectStore::open(&config.storage).await.unwrap();
        store.check().await.unwrap();
        let probes = store
            .operator
            .list_with("checks/")
            .versions(true)
            .deleted(true)
            .await
            .unwrap();
        assert!(probes.is_empty());
        let key = ObjectKey::new("gc", &"0".repeat(40)).unwrap();
        let neighbor = ObjectKey(format!("{}-other", key.as_str()));
        store.write(&neighbor, vec![9]).await.unwrap();

        let path = key.as_str();
        store.operator.write(path, vec![1]).await.unwrap();
        store.operator.write(path, vec![2]).await.unwrap();
        let data = store.versions(path).await.unwrap();
        let versioned = data.len() == 2;
        if !versioned {
            assert_eq!(data, vec![(false, "null".to_owned())]);
        }
        store.operator.delete(path).await.unwrap();
        let hidden = store.versions(path).await.unwrap();
        if versioned {
            assert_eq!(hidden.len(), 3);
            assert_eq!(hidden.iter().filter(|(marker, _)| *marker).count(), 1);
        } else {
            assert!(hidden.is_empty());
        }
        store.operator.write(path, vec![3]).await.unwrap();
        store.purge(&key).await.unwrap();
        store.purge(&key).await.unwrap();
        assert!(store.versions(path).await.unwrap().is_empty());
        assert_eq!(store.read(&neighbor).await.unwrap(), [9]);
        store.purge(&neighbor).await.unwrap();
    }
}

//! Each ZIP attempt has its own key. Only a complete, durable archive can become downloadable.

use std::io::{self, Write};

use tokio::runtime::Handle;
use uuid::Uuid;

use super::{ObjectKey, ObjectStore, Result, StorageError, lower_hex};

impl ObjectKey {
    fn archive_prefix(user: &str, id: &str) -> Result<String> {
        if [user, id].iter().any(|s| {
            s.is_empty()
                || !s
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        }) {
            return Err(StorageError::InvalidKey);
        }
        Ok(format!("exports/{user}/{id}/"))
    }

    pub(crate) fn archive(user: &str, id: &str) -> Result<Self> {
        let dir = Self::archive_prefix(user, id)?;
        Ok(Self(format!("{dir}{}.zip", Uuid::new_v4().simple())))
    }

    pub(crate) fn stored_archive(user: &str, id: &str, key: &str) -> Result<Self> {
        let dir = Self::archive_prefix(user, id)?;
        let attempt = key
            .strip_prefix(&dir)
            .and_then(|p| p.strip_suffix(".zip"))
            .ok_or(StorageError::InvalidKey)?;
        if !lower_hex(attempt, 32) {
            return Err(StorageError::InvalidKey);
        }
        Ok(Self(key.to_owned()))
    }
}

impl ObjectStore {
    pub(crate) async fn purge_archive(&self, key: &ObjectKey) -> Result<()> {
        if self.local.is_some() {
            self.purge(&ObjectKey(format!("{}.part", key.as_str())))
                .await?;
        }
        self.purge(key).await
    }

    pub(crate) async fn archive_stream(
        &self,
        key: &ObjectKey,
        size: u64,
    ) -> Result<opendal::FuturesBytesStream> {
        self.verify_size(key, size).await?;
        let reader = self
            .operator
            .reader_with(key.as_str())
            .chunk(1024 * 1024)
            .await?;
        Ok(reader.into_bytes_stream(0..size).await?)
    }

    pub(crate) async fn archive_writer(
        &self,
        key: &ObjectKey,
        limit: i64,
    ) -> Result<ArchiveWriter> {
        let path = key.as_str();
        let destination = if let Some(root) = &self.local {
            root.validate(path, true).await?;
            format!("{path}.part")
        } else {
            path.to_owned()
        };
        let writer = self
            .operator
            .writer_with(&destination)
            .if_not_exists(true)
            .chunk(8 << 20)
            .await?;
        Ok(ArchiveWriter {
            writer,
            limit,
            size: 0,
            exceeded: false,
        })
    }
}

// Used only on the ZIP worker's blocking thread. OpenDAL applies backpressure to each bounded write.
pub(crate) struct ArchiveWriter {
    writer: opendal::Writer,
    limit: i64,
    size: i64,
    pub(crate) exceeded: bool,
}

impl Write for ArchiveWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() as i64 > self.limit - self.size {
            self.exceeded = true;
            return Err(io::Error::other("export limit exceeded"));
        }
        let n = bytes.len().min(1 << 20);
        Handle::current()
            .block_on(self.writer.write(bytes[..n].to_owned()))
            .map_err(|_| io::Error::other("archive write failed"))?;
        self.size += n as i64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl ArchiveWriter {
    pub(crate) async fn abort(&mut self) {
        if self.writer.abort().await.is_err() {
            tracing::warn!("Could not abort an unfinished archive upload");
        }
    }

    pub(crate) async fn finish(mut self, store: &ObjectStore, key: &ObjectKey) -> Result<i64> {
        if let Err(error) = self.writer.close().await {
            self.abort().await;
            return Err(error.into());
        }
        let path = key.as_str();
        if let Some(root) = &store.local {
            root.commit_part(&store.operator, path, &format!("{path}.part"))
                .await?;
        } else if store.operator.read_with(path).range(0..2).await?.to_vec() != b"PK" {
            return Err(StorageError::Verification);
        }
        store.verify_size(key, self.size as u64).await?;
        Ok(self.size)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, Storage};
    use futures_util::TryStreamExt;

    #[test]
    fn archive_key_is_scoped_to_the_job() {
        let key = ObjectKey::archive("owner", "first").unwrap();
        assert!(ObjectKey::stored_archive("other", "first", key.as_str()).is_err());
        assert!(ObjectKey::stored_archive("owner", "second", key.as_str()).is_err());
        assert!(
            ObjectKey::stored_archive("owner", "first", &format!("{}.part", key.as_str())).is_err()
        );
    }

    #[tokio::test]
    #[ignore = "requires disposable S3 storage at QUIET_SYNC_TEST_CONFIG"]
    async fn multipart_round_trip() -> Result<()> {
        let config = Config::load(std::env::var("QUIET_SYNC_TEST_CONFIG").unwrap()).unwrap();
        assert!(matches!(config.storage, Storage::S3(_)));
        let store = ObjectStore::open(&config.storage).await?;
        let key = ObjectKey::archive(&Uuid::new_v4().simple().to_string(), "roundtrip")?;
        let mut writer = store.archive_writer(&key, 16 << 20).await?;
        let writer = tokio::task::spawn_blocking(move || {
            writer.write_all(b"PK").unwrap();
            writer.write_all(&vec![7; 9 << 20]).unwrap();
            writer
        })
        .await
        .unwrap();
        let size = writer.finish(&store, &key).await?;
        let blocks: Vec<_> = store
            .archive_stream(&key, size as u64)
            .await?
            .try_collect()
            .await
            .unwrap();
        let data = blocks.concat();
        assert_eq!(&data[..2], b"PK");
        assert_eq!(data.len(), (9 << 20) + 2);
        assert!(data[2..].iter().all(|&b| b == 7));
        store.purge_archive(&key).await?;
        assert!(matches!(
            store.verify_size(&key, size as u64).await,
            Err(StorageError::NotFound)
        ));
        Ok(())
    }
}

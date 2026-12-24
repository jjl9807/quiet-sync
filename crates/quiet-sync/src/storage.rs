//! Immutable object bytes. The database owns the association between a user, an object ID and a physical key.

mod archive;
mod gc;
mod local;

#[cfg(test)]
mod tests;

use std::{sync::Arc, time::Duration};

use opendal::{ErrorKind, Operator, layers::TimeoutLayer, services};
use thiserror::Error;
use uuid::Uuid;

use crate::config::{S3, Storage};
use local::LocalRoot;

type Result<T> = std::result::Result<T, StorageError>;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum StorageError {
    #[error("invalid object storage key")]
    InvalidKey,
    #[error("object already exists")]
    AlreadyExists,
    #[error("object not found")]
    NotFound,
    #[error("object storage root is unavailable")]
    Unavailable,
    #[error("object storage verification failed")]
    Verification,
    #[error("object storage operation failed ({0})")]
    Backend(ErrorKind),
    #[error("local object storage operation failed ({0})")]
    Local(std::io::ErrorKind),
}

// SDK diagnostics may contain credentials, request URLs or response bodies.
impl From<opendal::Error> for StorageError {
    fn from(error: opendal::Error) -> Self {
        match error.kind() {
            ErrorKind::AlreadyExists | ErrorKind::ConditionNotMatch => Self::AlreadyExists,
            kind => Self::Backend(kind),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObjectKey(String);

impl ObjectKey {
    /// Allocate a fresh key before reserving an upload. Retries after deletion must use a new key.
    pub fn new(user_id: &str, sha: &str) -> Result<Self> {
        let prefix = Self::prefix(user_id, sha)?;
        Ok(Self(format!("{prefix}{}", Uuid::new_v4().simple())))
    }

    /// Validate the database key against the owning row before using it for I/O.
    pub fn from_stored(user_id: &str, sha: &str, stored: &str) -> Result<Self> {
        let prefix = Self::prefix(user_id, sha)?;
        let id = stored
            .strip_prefix(&prefix)
            .ok_or(StorageError::InvalidKey)?;
        if !lower_hex(id, 32) {
            return Err(StorageError::InvalidKey);
        }
        Ok(Self(stored.to_owned()))
    }

    fn prefix(user_id: &str, sha: &str) -> Result<String> {
        if user_id.is_empty()
            || !user_id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
            || !lower_hex(sha, 40)
        {
            return Err(StorageError::InvalidKey);
        }
        Ok(format!("objects/{user_id}/{}/{sha}-", &sha[..2]))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

fn lower_hex(value: &str, width: usize) -> bool {
    value.len() == width
        && value
            .bytes()
            .all(|c| c.is_ascii_digit() || matches!(c, b'a'..=b'f'))
}

#[derive(Clone)]
pub struct ObjectStore {
    operator: Operator,
    local: Option<Arc<LocalRoot>>,
}

impl ObjectStore {
    pub async fn open(config: &Storage) -> Result<Self> {
        let (operator, local) = match config {
            Storage::Fs { root } => {
                let root = root.clone();
                let (operator, local) = tokio::task::spawn_blocking(move || LocalRoot::open(root))
                    .await
                    .map_err(|_| StorageError::Unavailable)??;
                (operator, Some(Arc::new(local)))
            }
            Storage::S3(settings) => (s3_operator(settings)?, None),
        };
        Ok(Self { operator, local })
    }

    /// Exercise the same conditional writes, reads and deletions as regular objects in a private namespace.
    pub async fn check(&self) -> Result<()> {
        let key = ObjectKey(format!("checks/{}", Uuid::new_v4().simple()));
        let payload = b"quiet-sync";
        self.write(&key, payload.to_vec()).await?;
        let check = async {
            if self.read(&key).await? != payload {
                return Err(StorageError::Verification);
            }
            match self.write(&key, Vec::new()).await {
                Err(StorageError::AlreadyExists) => Ok(()),
                Err(error) => Err(error),
                Ok(()) => Err(StorageError::Verification),
            }
        }
        .await;
        // The fresh probe has only one version. Remove it directly instead of leaving a marker on each restart.
        if self.local.is_none()
            && let Some(version) = self.operator.stat(key.as_str()).await?.version()
        {
            self.operator
                .delete_with(key.as_str())
                .version(version)
                .await?;
            if self.operator.exists(key.as_str()).await? {
                return Err(StorageError::Verification);
            }
        } else {
            self.delete(&key).await?;
        }
        check
    }

    /// Check the root itself. A missing bucket must not be mistaken for an absent object.
    pub async fn available(&self) -> bool {
        match &self.local {
            Some(root) => root.available().await,
            None => self.operator.list("checks/").await.is_ok(),
        }
    }

    pub async fn write(&self, key: &ObjectKey, bytes: Vec<u8>) -> Result<()> {
        let path = key.as_str();
        let size = bytes.len() as u64;
        if let Some(root) = &self.local {
            root.publish(&self.operator, path, bytes).await?;
        } else {
            let first = bytes.first().copied();
            self.operator
                .write_with(path, bytes)
                .if_not_exists(true)
                .await?;
            let sample = if size == 0 {
                self.operator.read(path).await?
            } else {
                self.operator.read_with(path).range(0..1).await?
            };
            if sample.to_vec() != first.as_slice() {
                return Err(StorageError::Verification);
            }
        }
        self.verify_size(key, size).await
    }

    pub async fn verify_size(&self, key: &ObjectKey, expected: u64) -> Result<()> {
        if let Some(root) = &self.local {
            root.validate(key.as_str(), false).await?;
        }
        let metadata = self.lookup(self.operator.stat(key.as_str()).await).await?;
        if !metadata.is_file() || metadata.content_length() != expected {
            return Err(StorageError::Verification);
        }
        Ok(())
    }

    pub async fn read(&self, key: &ObjectKey) -> Result<Vec<u8>> {
        if let Some(root) = &self.local {
            root.validate(key.as_str(), false).await?;
        }
        let bytes = self.lookup(self.operator.read(key.as_str()).await).await?;
        Ok(bytes.to_vec())
    }

    /// Recover only the key of an abandoned upload. A missing S3 key may still be in flight.
    pub(crate) async fn recover_upload<T>(
        &self,
        key: &ObjectKey,
        size: u64,
        validate: impl Fn(Vec<u8>) -> Option<T>,
    ) -> Result<Option<T>> {
        let check = async |key: &ObjectKey| {
            self.verify_size(key, size).await?;
            let bytes = self.read(key).await?;
            if bytes.len() as u64 != size {
                return Err(StorageError::Verification);
            }
            validate(bytes).ok_or(StorageError::Verification)
        };
        let result = check(key).await;
        let Some(root) = &self.local else {
            return result.map(Some);
        };
        let part = ObjectKey(format!("{}.part", key.as_str()));
        root.validate(part.as_str(), false).await?;
        let recovered = match result {
            Ok(data) => Some(data),
            Err(StorageError::NotFound | StorageError::Verification) => {
                if matches!(result, Err(StorageError::Verification)) {
                    self.delete(key).await?;
                }
                match check(&part).await {
                    Ok(data) => {
                        root.sync_file(part.as_str()).await?;
                        root.commit_part(&self.operator, key.as_str(), part.as_str())
                            .await?;
                        self.verify_size(key, size).await?;
                        return Ok(Some(data));
                    }
                    Err(StorageError::NotFound | StorageError::Verification) => None,
                    Err(error) => return Err(error),
                }
            }
            Err(error) => return Err(error),
        };
        self.operator.delete(part.as_str()).await?;
        root.sync_parent(key.as_str()).await?;
        Ok(recovered)
    }

    async fn lookup<T>(&self, result: opendal::Result<T>) -> Result<T> {
        match result {
            Ok(value) => Ok(value),
            Err(e) if e.kind() == ErrorKind::NotFound => {
                if self.available().await {
                    Err(StorageError::NotFound)
                } else {
                    Err(StorageError::Unavailable)
                }
            }
            Err(error) => Err(error.into()),
        }
    }

    /// Idempotently remove the current object and confirm its absence. Versioned buckets need separate version cleanup.
    pub async fn delete(&self, key: &ObjectKey) -> Result<()> {
        let path = key.as_str();
        if let Some(root) = &self.local {
            root.validate(path, false).await?;
        }
        self.operator.delete(path).await?;
        if let Some(root) = &self.local {
            root.sync_parent(path).await?;
        }
        if self.operator.exists(path).await? {
            return Err(StorageError::Verification);
        }
        if !self.available().await {
            return Err(StorageError::Unavailable);
        }
        Ok(())
    }
}

fn s3_operator(config: &S3) -> Result<Operator> {
    // A static provider replaces the entire discovery chain, including container credentials.
    let mut provider = services::reqsign_aws_v4::StaticCredentialProvider::new(
        config.access_key_id.expose(),
        config.secret_access_key.expose(),
    );
    if let Some(token) = &config.session_token {
        provider = provider.with_session_token(token.expose());
    }
    let mut builder = services::S3::default()
        .endpoint(config.endpoint.as_str())
        .region(&config.region)
        .bucket(&config.bucket)
        .root(&config.prefix)
        .disable_config_load()
        .credential_provider(provider);
    if !config.path_style {
        builder = builder.enable_virtual_host_style();
    }
    Ok(Operator::new(builder)?.layer(
        TimeoutLayer::new()
            .with_timeout(Duration::from_secs(10))
            .with_io_timeout(Duration::from_secs(120)),
    ))
}

use std::{fs::File, io::ErrorKind, path::PathBuf};

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

use opendal::{Operator, services};
use tokio::fs;

use super::{Result, StorageError};

impl From<std::io::Error> for StorageError {
    fn from(error: std::io::Error) -> Self {
        match error.kind() {
            ErrorKind::AlreadyExists => Self::AlreadyExists,
            kind => Self::Local(kind),
        }
    }
}

pub(super) struct LocalRoot {
    path: PathBuf,
    #[cfg(unix)]
    handle: fs::File,
}

impl LocalRoot {
    pub(super) fn open(path: PathBuf) -> Result<(Operator, Self)> {
        let mut missing = Vec::new();
        for dir in path.ancestors() {
            if dir.try_exists()? {
                break;
            }
            missing.push(dir);
        }
        for dir in missing.into_iter().rev() {
            std::fs::create_dir(dir)?;
            File::open(dir.parent().ok_or(StorageError::Unavailable)?)?.sync_all()?;
        }
        if !path.symlink_metadata()?.is_dir() {
            return Err(StorageError::Unavailable);
        }
        let operator = Operator::new(
            services::Fs::default().root(path.to_str().ok_or(StorageError::Unavailable)?),
        )?;
        let local = Self {
            #[cfg(unix)]
            handle: fs::File::from_std(File::open(&path)?),
            path,
        };
        Ok((operator, local))
    }

    pub(super) async fn available(&self) -> bool {
        self.check().await.is_ok() && fs::read_dir(&self.path).await.is_ok()
    }

    async fn check(&self) -> Result<()> {
        let current = fs::symlink_metadata(&self.path)
            .await
            .map_err(|_| StorageError::Unavailable)?;
        if !current.is_dir() {
            return Err(StorageError::Unavailable);
        }
        // Keep the opened directory pinned so a replacement mount cannot silently take its place.
        #[cfg(unix)]
        {
            let original = self.handle.metadata().await?;
            if original.dev() != current.dev() || original.ino() != current.ino() {
                return Err(StorageError::Unavailable);
            }
        }
        Ok(())
    }

    pub(super) async fn validate(&self, key: &str, create: bool) -> Result<()> {
        self.check().await?;
        let mut dir = self.path.clone();
        let (parents, name) = key.rsplit_once('/').ok_or(StorageError::InvalidKey)?;
        for component in parents.split('/') {
            let child = dir.join(component);
            match fs::symlink_metadata(&child).await {
                Ok(meta) if meta.is_dir() => {}
                Ok(_) => return Err(StorageError::Unavailable),
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    if !create {
                        return Ok(());
                    }
                    match fs::create_dir(&child).await {
                        Ok(()) => {}
                        Err(e)
                            if e.kind() == ErrorKind::AlreadyExists
                                && fs::symlink_metadata(&child).await?.is_dir() => {}
                        Err(e) => return Err(e.into()),
                    }
                }
                Err(e) => return Err(e.into()),
            }
            // A concurrent or cancelled publisher may have created this directory without syncing it.
            if create {
                fs::File::open(&dir).await?.sync_all().await?;
            }
            dir = child;
        }
        match fs::symlink_metadata(dir.join(name)).await {
            Ok(meta) if !meta.is_file() => Err(StorageError::Unavailable),
            Ok(_) if create => Err(StorageError::AlreadyExists),
            Ok(_) => Ok(()),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    pub(super) async fn publish(&self, op: &Operator, key: &str, bytes: Vec<u8>) -> Result<()> {
        self.validate(key, true).await?;
        let part = format!("{key}.part");
        // OpenDAL's FS writer opens with create_new and syncs the file on close. A stale part belongs to recovery.
        op.write_with(&part, bytes).if_not_exists(true).await?;
        self.commit_part(op, key, &part).await
    }

    /// A crash may have interrupted the writer before it synced the temporary file.
    pub(super) async fn sync_file(&self, key: &str) -> Result<()> {
        self.validate(key, false).await?;
        fs::File::open(self.path.join(key))
            .await?
            .sync_all()
            .await?;
        Ok(())
    }

    pub(super) async fn commit_part(&self, op: &Operator, key: &str, part: &str) -> Result<()> {
        #[cfg(target_os = "linux")]
        let result = op
            .rename_with(part, key)
            .if_not_exists(true)
            .await
            .map_err(StorageError::from);
        #[cfg(not(target_os = "linux"))]
        let result = fs::hard_link(self.path.join(part), self.path.join(key))
            .await
            .map_err(StorageError::from);
        if let Err(error) = result {
            if error == StorageError::AlreadyExists {
                op.delete(part).await?;
            }
            return Err(error);
        }
        #[cfg(not(target_os = "linux"))]
        op.delete(part).await?;
        self.sync_parent(key).await
    }

    pub(super) async fn sync_parent(&self, key: &str) -> Result<()> {
        let path = self.path.join(key);
        let dir = path.parent().ok_or(StorageError::InvalidKey)?;
        match fs::File::open(dir).await {
            Ok(file) => file.sync_all().await?,
            Err(e) if e.kind() == ErrorKind::NotFound => self.check().await?,
            Err(e) => return Err(e.into()),
        }
        Ok(())
    }
}

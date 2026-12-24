//! Metadata persistence. All SQLite writers share one permit per running instance.

pub mod models;

use std::{fmt, path::PathBuf, sync::Arc, time::Duration};

use toasty::{
    Db,
    db::{Connection, Transaction},
    migration::{MigrationFile, MigrationReport, MigrationSet},
    sql,
};
use toasty_core::driver::operation::{IsolationLevel, TransactionMode};
use toasty_driver_sqlite::{JournalMode, Sqlite, Synchronous};
use tokio::sync::Mutex;

use crate::config::{self, DatabaseBackend};

const MIGRATIONS: MigrationSet = MigrationSet::new(&[
    MigrationFile::new(
        1,
        "0001_initial.sql",
        include_str!("../migrations/0001_initial.sql"),
    ),
    MigrationFile::new(
        2,
        "0002_upload_traffic.sql",
        include_str!("../migrations/0002_upload_traffic.sql"),
    ),
]);

#[derive(Clone)]
pub struct Database {
    pool: Db,
    sqlite: Option<Arc<SqliteFile>>,
}

struct SqliteFile {
    writer: Mutex<()>,
    path: PathBuf,
    #[cfg(unix)]
    identity: (u64, u64),
}

#[cfg(unix)]
fn identity(meta: &std::fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (meta.dev(), meta.ino())
}

#[derive(thiserror::Error)]
pub enum DatabaseError {
    #[error("failed to create the SQLite parent directory")]
    Directory,
    #[error("cannot open the metadata database")]
    Connect,
    #[error("database migration history is incompatible with this build")]
    History,
    #[error("failed to apply embedded database migrations")]
    Migration,
    #[error("database schema does not match the registered models")]
    Schema,
    #[error("user does not exist")]
    MissingUser,
    #[error("database operation failed")]
    Query(toasty::Error),
    #[error("could not confirm database commit")]
    Commit,
    #[error("could not roll back database transaction")]
    Rollback,
}

// Driver diagnostics can include credentials, bind parameters and row contents.
impl fmt::Debug for DatabaseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl Database {
    pub async fn open(config: &config::Database) -> Result<Self, DatabaseError> {
        if !config::Database::valid_pool_size(config.pool_size) {
            return Err(DatabaseError::Connect);
        }
        let mut builder = Db::builder();
        builder
            .models(models::models())
            .max_pool_size(config.pool_size)
            .pool_create_timeout(Some(Duration::from_secs(10)))
            .pool_wait_timeout(Some(Duration::from_secs(10)));

        let (pool, sqlite) = match &config.backend {
            DatabaseBackend::Sqlite { path } => {
                if let Some(parent) = path.parent() {
                    tokio::fs::create_dir_all(parent)
                        .await
                        .map_err(|_| DatabaseError::Directory)?;
                }
                let driver = Sqlite::open(path)
                    .foreign_keys(true)
                    .journal_mode(JournalMode::Wal)
                    .synchronous(Synchronous::Full);
                let pool = builder
                    .build(driver)
                    .await
                    .map_err(|_| DatabaseError::Connect)?;
                let file = SqliteFile {
                    writer: Mutex::new(()),
                    path: path.clone(),
                    #[cfg(unix)]
                    identity: identity(
                        &tokio::fs::metadata(path)
                            .await
                            .map_err(|_| DatabaseError::Connect)?,
                    ),
                };
                (pool, Some(Arc::new(file)))
            }
            DatabaseBackend::Postgres { url } => (
                builder
                    .connect(url.expose())
                    .await
                    .map_err(|_| DatabaseError::Connect)?,
                None,
            ),
        };
        Ok(Self { pool, sqlite })
    }

    /// Called under the instance lock before accepting requests or by the offline CLI.
    pub async fn migrate(&self) -> Result<MigrationReport, DatabaseError> {
        let _writer = self.writer_permit().await;
        // Initialize Toasty's ledger without applying DDL from a potentially older binary.
        MigrationSet::default()
            .apply(&self.pool)
            .await
            .map_err(|_| DatabaseError::Migration)?;
        let mut db = self.pool.clone();
        let applied = sql::query("SELECT id, name FROM __toasty_migrations ORDER BY id")
            .exec(&mut db)
            .await
            .map_err(|_| DatabaseError::History)?;
        let known = MIGRATIONS.migrations();
        if applied.len() > known.len()
            || applied
                .iter()
                .zip(known)
                .any(|(row, file)| *row != (file.id() as i64, file.name()))
        {
            return Err(DatabaseError::History);
        }
        let report = MIGRATIONS
            .apply(&self.pool)
            .await
            .map_err(|_| DatabaseError::Migration)?;
        // A recorded migration alone cannot prove the tables still exist after a partial restore.
        for table in &self.pool.schema().db.tables {
            let columns = table
                .columns
                .iter()
                .map(|column| column.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            let query = format!("SELECT {columns} FROM {} LIMIT 0", table.name);
            sql::query(query)
                .exec(&mut db)
                .await
                .map_err(|_| DatabaseError::Schema)?;
        }
        Ok(report)
    }

    async fn writer_permit(&self) -> Option<tokio::sync::MutexGuard<'_, ()>> {
        match &self.sqlite {
            Some(file) => Some(file.writer.lock().await),
            None => None,
        }
    }

    /// Run a read on a dedicated connection. Mutations must use `write`.
    pub async fn read<T>(
        &self,
        query: impl AsyncFnOnce(&mut Connection) -> toasty::Result<T>,
    ) -> Result<T, DatabaseError> {
        let mut conn = self
            .pool
            .connection()
            .await
            .map_err(|_| DatabaseError::Connect)?;
        query(&mut conn).await.map_err(DatabaseError::Query)
    }

    /// Read counters, library heads and their version indexes from a single consistent snapshot.
    pub(crate) async fn snapshot<T>(
        &self,
        operation: impl AsyncFnOnce(&mut Transaction<'_>) -> toasty::Result<T>,
    ) -> Result<T, DatabaseError> {
        self.read(async |conn| {
            let mut builder = conn.transaction_builder();
            if self.sqlite.is_none() {
                builder = builder
                    .isolation(IsolationLevel::RepeatableRead)
                    .read_only(true);
            }
            let mut tx = builder.begin().await?;
            let value = operation(&mut tx).await?;
            tx.commit().await?;
            Ok(value)
        })
        .await
    }

    /// Lock the owner before changing any of their rows. Use None only when no user exists yet.
    pub async fn write<T>(
        &self,
        user_id: Option<&str>,
        operation: impl AsyncFnOnce(&mut Transaction<'_>) -> toasty::Result<T>,
    ) -> Result<T, DatabaseError> {
        self.write_checked(user_id, async |tx| {
            operation(tx).await.map_err(DatabaseError::Query)
        })
        .await
    }

    /// A domain error (such as a failed session check) must roll back the entire transaction.
    pub async fn write_checked<T, E: From<DatabaseError>>(
        &self,
        user_id: Option<&str>,
        operation: impl AsyncFnOnce(&mut Transaction<'_>) -> Result<T, E>,
    ) -> Result<T, E> {
        // Queue before checkout so waiting SQLite writers cannot exhaust the pool or block Tokio.
        let _writer = self.writer_permit().await;
        let mut conn = self
            .pool
            .connection()
            .await
            .map_err(|_| DatabaseError::Connect)?;
        let mode = if self.sqlite.is_some() {
            TransactionMode::Immediate
        } else {
            TransactionMode::Default
        };
        let mut tx = conn
            .transaction_builder()
            .mode(mode)
            .begin()
            .await
            .map_err(DatabaseError::Query)?;
        let result = async {
            if let Some(id) = user_id {
                let query = if self.sqlite.is_some() {
                    "SELECT user_id FROM users WHERE user_id = $1"
                } else {
                    "SELECT user_id FROM users WHERE user_id = $1 FOR UPDATE"
                };
                if sql::query(query)
                    .bind(id)
                    .exec(&mut tx)
                    .await
                    .map_err(DatabaseError::Query)?
                    .is_empty()
                {
                    return Err(DatabaseError::MissingUser.into());
                }
            }
            operation(&mut tx).await
        }
        .await;
        match result {
            Ok(value) => {
                tx.commit().await.map_err(|_| DatabaseError::Commit)?;
                Ok(value)
            }
            Err(error) => {
                tx.rollback().await.map_err(|_| DatabaseError::Rollback)?;
                Err(error)
            }
        }
    }

    /// The startup probe only samples confirmed data. Workers resume all unfinished transitions.
    pub async fn startup_sample(&self) -> Result<Option<models::Object>, DatabaseError> {
        let mut db = self.pool.clone();
        Ok(
            models::Object::filter(models::Object::fields().state().eq("ready"))
                .limit(1)
                .exec(&mut db)
                .await
                .map_err(DatabaseError::Query)?
                .pop(),
        )
    }

    pub async fn available(&self) -> bool {
        // Pooled SQLite connections can still read the original file after a rename or unmount.
        if let Some(file) = &self.sqlite {
            let Ok(meta) = tokio::fs::metadata(&file.path).await else {
                return false;
            };
            if !meta.is_file() {
                return false;
            }
            #[cfg(unix)]
            if identity(&meta) != file.identity {
                return false;
            }
        }
        sql::query("SELECT user_id FROM users LIMIT 0")
            .exec(&mut self.pool.clone())
            .await
            .is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn upgrading_existing_users_preserves_usage_and_initializes_hourly_traffic() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&config::Database {
            backend: DatabaseBackend::Sqlite {
                path: dir.path().join("db.sqlite3"),
            },
            pool_size: 2,
        })
        .await
        .unwrap();
        MigrationSet::new(&MIGRATIONS.migrations()[..1])
            .apply(&db.pool)
            .await
            .unwrap();
        db.write(None, async |tx| {
            sql::statement("INSERT INTO users (user_id, used_bytes) VALUES ('alice', 123)")
                .exec(tx)
                .await
        })
        .await
        .unwrap();
        let report = db.migrate().await.unwrap();
        assert_eq!((report.applied(), report.skipped()), (1, 1));
        let owner = db
            .read(async |conn| models::User::filter_by_user_id("alice").get(conn).await)
            .await
            .unwrap();
        assert_eq!(owner.used_bytes, 123);
        assert_eq!((owner.upload_hour, owner.upload_bytes), (0, 0));
    }
}

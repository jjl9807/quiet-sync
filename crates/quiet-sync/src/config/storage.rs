use std::path::{Path, PathBuf};

use serde::Deserialize;
use url::Url;

use super::{ConfigError, LOCK_FILE, Secret, required, resolve_path};

#[derive(Debug)]
pub struct Database {
    pub backend: DatabaseBackend,
    pub pool_size: usize,
}

impl Database {
    pub(crate) fn valid_pool_size(size: usize) -> bool {
        // The connection pool reserves its full slot array during initialization.
        (1..=u16::MAX as usize).contains(&size)
    }
}

#[derive(Debug)]
pub enum DatabaseBackend {
    Sqlite { path: PathBuf },
    Postgres { url: Secret },
}

#[derive(Debug)]
pub enum Storage {
    Fs { root: PathBuf },
    S3(Box<S3>),
}

#[derive(Debug)]
pub struct S3 {
    pub endpoint: Url,
    pub region: String,
    pub bucket: String,
    pub access_key_id: Secret,
    pub secret_access_key: Secret,
    pub session_token: Option<Secret>,
    pub prefix: String,
    pub path_style: bool,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawDatabase {
    backend: Option<String>,
    pool_size: Option<usize>,
    path: Option<String>,
    url: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawStorage {
    backend: Option<String>,
    root: Option<String>,
    endpoint: Option<String>,
    region: Option<String>,
    bucket: Option<String>,
    access_key_id: Option<String>,
    secret_access_key: Option<String>,
    session_token: Option<String>,
    prefix: Option<String>,
    path_style: Option<bool>,
}

pub(super) fn validate(
    database: RawDatabase,
    storage: RawStorage,
    config_files: &[&Path],
    data_dir: &Path,
) -> Result<(Database, Storage), ConfigError> {
    let lock = resolve_path(data_dir, LOCK_FILE, "server.data_dir")?;
    let socket = data_dir.join(super::ADMIN_SOCKET);
    if config_files
        .iter()
        .any(|file| overlaps(file, &lock) || overlaps(file, &socket))
    {
        return Err(ConfigError::field(
            "server.data_dir",
            "instance lock or local socket conflicts with the config file",
        ));
    }
    let mut reserved = config_files.to_vec();
    reserved.push(&lock);
    reserved.push(&socket);
    let database = database.validate(data_dir)?;
    let sqlite_paths;
    if let DatabaseBackend::Sqlite { path } = &database.backend {
        // SQLite appends these suffixes directly to the database filename.
        sqlite_paths = ["", "-wal", "-shm", "-journal"].map(|suffix| {
            let mut name = path.as_os_str().to_owned();
            name.push(suffix);
            PathBuf::from(name)
        });
        for file in &sqlite_paths {
            if reserved.iter().any(|other| overlaps(other, file)) {
                return Err(ConfigError::field(
                    "database.path",
                    "database or journal conflicts with an instance file",
                ));
            }
            if file.symlink_metadata().is_ok_and(|meta| !meta.is_file()) {
                return Err(ConfigError::field(
                    "database.path",
                    "expected regular database and journal files",
                ));
            }
            reserved.push(file);
        }
    }
    let storage = storage.validate(data_dir)?;
    if let Storage::Fs { root } = &storage
        && reserved.iter().any(|file| overlaps(file, root))
    {
        return Err(ConfigError::field(
            "storage.root",
            "must be separate from the config file, lock, local socket and database",
        ));
    }
    Ok((database, storage))
}

fn overlaps(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

fn service_url(raw: &str) -> Option<Url> {
    let (_, address) = raw.split_once("://")?;
    if address.starts_with('/')
        || raw.contains('\\')
        || raw.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return None;
    }
    Url::parse(raw)
        .ok()
        .filter(|url| url.has_host() && url.fragment().is_none())
}

impl RawDatabase {
    fn validate(self, data_dir: &Path) -> Result<Database, ConfigError> {
        let pool_size = self.pool_size.unwrap_or(4);
        if !Database::valid_pool_size(pool_size) {
            return Err(ConfigError::field(
                "database.pool_size",
                "expected 1 to 65535",
            ));
        }
        let backend = match self.backend.as_deref().unwrap_or("sqlite") {
            "sqlite" => {
                if self.url.is_some() {
                    return Err(ConfigError::field(
                        "database.url",
                        "only valid for PostgreSQL",
                    ));
                }
                let path = self.path.as_deref().unwrap_or("quiet-sync.sqlite3");
                let invalid =
                    || ConfigError::field("database.path", "expected a persistent file path");
                if path == ":memory:" || path.starts_with("file:") || path.ends_with('/') {
                    return Err(invalid());
                }
                let path = resolve_path(data_dir, path, "database.path")?;
                DatabaseBackend::Sqlite { path }
            }
            "postgresql" => {
                if self.path.is_some() {
                    return Err(ConfigError::field("database.path", "only valid for SQLite"));
                }
                let raw = required(self.url, "database.url")?;
                let valid = service_url(&raw).is_some_and(|url| {
                    matches!(url.scheme(), "postgres" | "postgresql")
                        && url
                            .path()
                            .strip_prefix('/')
                            .is_some_and(|name| !name.is_empty() && !name.contains('/'))
                });
                if !valid {
                    return Err(ConfigError::field(
                        "database.url",
                        "expected a PostgreSQL URL with a host and database name",
                    ));
                }
                DatabaseBackend::Postgres {
                    url: Secret::new(raw),
                }
            }
            _ => {
                return Err(ConfigError::field(
                    "database.backend",
                    "expected sqlite or postgresql",
                ));
            }
        };
        Ok(Database { backend, pool_size })
    }
}

impl RawStorage {
    fn validate(self, data_dir: &Path) -> Result<Storage, ConfigError> {
        match self.backend.as_deref().unwrap_or("fs") {
            "fs" => {
                for (field, present) in [
                    ("storage.endpoint", self.endpoint.is_some()),
                    ("storage.region", self.region.is_some()),
                    ("storage.bucket", self.bucket.is_some()),
                    ("storage.access_key_id", self.access_key_id.is_some()),
                    (
                        "storage.secret_access_key",
                        self.secret_access_key.is_some(),
                    ),
                    ("storage.session_token", self.session_token.is_some()),
                    ("storage.prefix", self.prefix.is_some()),
                    ("storage.path_style", self.path_style.is_some()),
                ] {
                    if present {
                        return Err(ConfigError::field(field, "only valid for S3"));
                    }
                }
                let root = resolve_path(
                    data_dir,
                    self.root.as_deref().unwrap_or("store"),
                    "storage.root",
                )?;
                if root.exists() && !root.is_dir() {
                    return Err(ConfigError::field("storage.root", "expected a directory"));
                }
                Ok(Storage::Fs { root })
            }
            "s3" => Ok(Storage::S3(Box::new(self.s3()?))),
            _ => Err(ConfigError::field("storage.backend", "expected fs or s3")),
        }
    }

    fn s3(self) -> Result<S3, ConfigError> {
        if self.root.is_some() {
            return Err(ConfigError::field(
                "storage.root",
                "only valid for local storage",
            ));
        }
        let raw = required(self.endpoint, "storage.endpoint")?;
        let endpoint = service_url(&raw)
            .filter(|url| {
                matches!(url.scheme(), "http" | "https")
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.query().is_none()
            })
            .ok_or_else(|| {
                ConfigError::field(
                    "storage.endpoint",
                    "expected an HTTP(S) endpoint without credentials, query or fragment",
                )
            })?;
        let region = required(self.region, "storage.region")?;
        let bucket = required(self.bucket, "storage.bucket")?;
        if bucket.contains(['/', '\\'])
            || bucket.contains(char::is_whitespace)
            || matches!(bucket.as_str(), "." | "..")
        {
            return Err(ConfigError::field(
                "storage.bucket",
                "expected a bucket name without a prefix",
            ));
        }
        let prefix = self.prefix.unwrap_or_else(|| "quiet-sync/".into());
        if prefix.trim().is_empty()
            || prefix.starts_with('/')
            || prefix.contains("://")
            || prefix.contains('\\')
            || prefix.split('/').any(|part| matches!(part, "." | ".."))
        {
            return Err(ConfigError::field(
                "storage.prefix",
                "expected a relative prefix without . or .. components",
            ));
        }
        Ok(S3 {
            endpoint,
            region,
            bucket,
            access_key_id: Secret::new(required(self.access_key_id, "storage.access_key_id")?),
            secret_access_key: Secret::new(required(
                self.secret_access_key,
                "storage.secret_access_key",
            )?),
            session_token: self
                .session_token
                .map(|token| required(Some(token), "storage.session_token").map(Secret::new))
                .transpose()?,
            prefix,
            path_style: self.path_style.unwrap_or(true),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const POSTGRES: &str = r#"
        backend = "postgresql"
        url = "postgres://user:private-pass@db.example.com/quiet?sslmode=require"
        pool_size = 8
    "#;
    const BUCKET: &str = r#"
        backend = "s3"
        endpoint = "http://127.0.0.1:9000"
        region = "us-east-1"
        bucket = "quiet-sync"
        access_key_id = "private-id"
        secret_access_key = "private-key"
        session_token = "private-token"
    "#;

    fn parse(db: &str, store: &str) -> Result<(Database, Storage), ConfigError> {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap();
        validate(
            toml::from_str(db).unwrap(),
            toml::from_str(store).unwrap(),
            &[&dir.join("config.toml")],
            &dir.join("data"),
        )
    }

    #[test]
    fn backends_are_independent_and_credentials_are_redacted() {
        for db in ["", POSTGRES] {
            for store in ["", BUCKET] {
                let (database, storage) = parse(db, store).unwrap();
                assert!(!format!("{database:?} {storage:?}").contains("private-"));
                assert_eq!(database.pool_size, if db.is_empty() { 4 } else { 8 });
                match database.backend {
                    DatabaseBackend::Sqlite { path } => {
                        assert!(db.is_empty() && path.ends_with("data/quiet-sync.sqlite3"))
                    }
                    DatabaseBackend::Postgres { url } => assert!(db.contains(url.expose())),
                }
                match storage {
                    Storage::Fs { root } => {
                        assert!(store.is_empty() && root.ends_with("data/store"))
                    }
                    Storage::S3(s3) => {
                        assert_eq!(s3.prefix, "quiet-sync/");
                        assert!(s3.path_style);
                        assert_eq!(s3.session_token.unwrap().expose(), "private-token");
                    }
                }
            }
        }
    }

    #[test]
    fn rejects_path_and_backend_conflicts() {
        for (db, store) in [
            ("path = 'nested/../store/db'", ""),
            ("path = '../config.toml'", ""),
            ("path = 'quiet-sync.lock'", ""),
            ("path = 'quiet-sync.sock'", ""),
            (POSTGRES, "root = 'quiet-sync.sock'"),
            ("path = 'metadata'", "root = 'metadata-shm'"),
            ("path = 'metadata'", "root = 'metadata-journal/objects'"),
            (POSTGRES, "root = 'quiet-sync.lock'"),
            (POSTGRES, "root = '..'"),
            ("path = ':memory:'", BUCKET),
            ("path = 'file:db?mode=memory'", ""),
            ("pool_size = 0", ""),
            ("pool_size = 65536", ""),
            ("url = 'postgres://host/db'", ""),
            ("backend = 'postgresql'\npath = 'db'", ""),
            ("", "path_style = false"),
            ("", "backend = 's3'\nroot = 'store'"),
        ] {
            assert!(parse(db, store).is_err());
        }
    }

    #[test]
    fn sqlite_cannot_use_the_config_file_as_its_wal() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("meta-wal");
        std::fs::write(
            &file,
            "server.public_url = 'http://localhost'\nserver.data_dir = '.'\ndatabase.path = 'meta'",
        )
        .unwrap();
        let error = crate::config::Config::load(file).unwrap_err();
        assert!(error.to_string().contains("database.path"));
    }

    #[cfg(unix)]
    #[test]
    fn sqlite_cannot_alias_the_config_file() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap();
        let config = dir.join("config.toml");
        std::fs::write(&config, "").unwrap();
        std::os::unix::fs::symlink(&config, dir.join("quiet-sync.sqlite3")).unwrap();
        let error = validate(
            RawDatabase::default(),
            RawStorage::default(),
            &[&config],
            &dir,
        )
        .unwrap_err();
        assert!(error.to_string().contains("database.path"));
    }

    #[test]
    fn rejects_incomplete_or_malformed_remote_settings() {
        for url in ["postgres:///db", "postgresql://host/", "https://host/db"] {
            assert!(parse(&format!("backend = 'postgresql'\nurl = '{url}'"), "").is_err());
        }
        for store in [
            BUCKET.replace("private-key", ""),
            BUCKET.replace("http://", "file://"),
            BUCKET.replace("http://", "https:///"),
            BUCKET.replace("quiet-sync", "bucket/path"),
            format!("{BUCKET}prefix = 'root/../escape'"),
            format!("{BUCKET}prefix = '/root'"),
        ] {
            let error = parse("", &store).unwrap_err().to_string();
            assert!(error.contains("storage.") && !error.contains("private-"));
        }
    }
}

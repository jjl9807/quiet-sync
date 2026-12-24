//! Deployment settings shared by the server and local commands.

mod auth;
mod data;
mod load;
mod server;
mod storage;

use std::{
    fmt,
    path::{Path, PathBuf},
};

use serde::Deserialize;

pub use auth::*;
pub use data::*;
pub use server::*;
pub use storage::*;

use load::resolve_path;

pub const LOCK_FILE: &str = "quiet-sync.lock";
pub const ADMIN_SOCKET: &str = "quiet-sync.sock";

#[derive(Debug)]
pub struct Config {
    pub server: Server,
    pub database: Database,
    pub storage: Storage,
    pub auth: Auth,
    pub limits: Limits,
    pub data: Data,
    pub observability: Observability,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RawConfig {
    server: server::RawServer,
    database: storage::RawDatabase,
    storage: storage::RawStorage,
    auth: auth::RawAuth,
    limits: data::RawLimits,
    data: data::RawData,
    observability: Observability,
}

impl Config {
    /// Load and validate configuration without creating files or connecting to any backend.
    pub fn load(path: impl AsRef<Path>) -> Result<Self, ConfigError> {
        let path = path.as_ref();
        let read_error = |source| ConfigError::Read {
            file: path.to_owned(),
            source,
        };
        let file = path.canonicalize().map_err(read_error)?;
        let text = std::fs::read_to_string(&file).map_err(read_error)?;
        let raw = load::parse(&text, path, |name| std::env::var(name).ok())?;
        // Rotating a symlink to a new configuration must not move the instance directory.
        let base = path
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .unwrap_or(Path::new("."))
            .canonicalize()
            .map_err(read_error)?;
        let server = raw.server.validate(&base, &raw.observability)?;
        let selected = base.join(path.file_name().unwrap_or_default());
        let (database, storage) = storage::validate(
            raw.database,
            raw.storage,
            &[&file, &selected],
            &server.data_dir,
        )?;
        Ok(Self {
            server,
            database,
            storage,
            auth: raw.auth.validate()?,
            limits: raw.limits.validate()?,
            data: raw.data.validate()?,
            observability: raw.observability,
        })
    }
}

/// Credentials and connection strings must be explicitly unwrapped before use.
pub struct Secret(String);

impl Secret {
    fn new(value: String) -> Self {
        Self(value)
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[redacted]")
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("cannot read {}: {source}", file.display())]
    Read {
        file: PathBuf,
        source: std::io::Error,
    },
    #[error("{}:{line}:{column}: invalid TOML", file.display())]
    Syntax {
        file: PathBuf,
        line: usize,
        column: usize,
    },
    #[error("{path}: {reason}")]
    Field { path: String, reason: &'static str },
    #[error("{path}: missing or non-Unicode environment variable {name}")]
    Environment { path: String, name: String },
}

impl ConfigError {
    fn field(path: impl Into<String>, reason: &'static str) -> Self {
        Self::Field {
            path: path.into(),
            reason,
        }
    }
}

fn required(value: Option<String>, path: &str) -> Result<String, ConfigError> {
    value
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| ConfigError::field(path, "a nonempty string is required"))
}

fn positive(value: i64, path: &str) -> Result<i64, ConfigError> {
    if value <= 0 {
        return Err(ConfigError::field(path, "expected a positive integer"));
    }
    Ok(value)
}

const MINUTE_MS: i64 = 60_000;
const HOUR_MS: i64 = 60 * MINUTE_MS;
const DAY_MS: i64 = 24 * HOUR_MS;

fn duration(value: i64, unit_ms: i64, path: &str) -> Result<i64, ConfigError> {
    use std::time::{SystemTime, UNIX_EPOCH};
    positive(value, path)?;
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    if now_ms + value as u128 * unit_ms as u128 > i64::MAX as u128 {
        return Err(ConfigError::field(
            path,
            "duration exceeds the millisecond range",
        ));
    }
    Ok(value)
}

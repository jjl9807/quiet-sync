//! Account and device authentication for the single running instance.

mod accounts;
mod device;
mod external;
pub(crate) mod policy;
mod web;

use std::{
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use axum::{
    Json, Router,
    extract::DefaultBodyLimit,
    http::{HeaderMap, StatusCode, header},
    middleware,
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use rand::{RngCore, rngs::OsRng};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use toasty::{Executor, create, sql};
use toasty_core::stmt::Value;
use uuid::Uuid;

use crate::{
    config::Config,
    db::{Database, DatabaseError, models::Session},
};

#[derive(Clone)]
pub struct AuthService {
    pub(crate) db: Database,
    pub(crate) config: Arc<Config>,
    pub(crate) revoked: tokio::sync::broadcast::Sender<Arc<str>>,
    flows: Arc<external::Flows>,
    policy: Arc<policy::Policy>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Principal {
    pub(crate) user_id: String,
    pub(crate) session_id: String,
    pub(crate) device_id: Option<String>,
    scope: &'static str,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    pub provider: String,
    pub subject: String,
}

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error, Serialize, Deserialize)]
pub enum Error {
    #[error("invalid request")]
    Invalid,
    #[error("authentication failed")]
    Unauthorized,
    #[error("operation not allowed")]
    Forbidden,
    #[error("resource not found")]
    NotFound,
    #[error("account or identity conflict")]
    Conflict,
    #[error("too many requests")]
    RateLimited,
    #[error("service temporarily unavailable")]
    Unavailable,
    #[error("internal server error")]
    Internal,
    #[error("Quiet Protocol 4 required")]
    Upgrade,
}

impl From<DatabaseError> for Error {
    fn from(value: DatabaseError) -> Self {
        match value {
            DatabaseError::MissingUser => Self::Unauthorized,
            _ => Self::Unavailable,
        }
    }
}

impl From<toasty::Error> for Error {
    fn from(_: toasty::Error) -> Self {
        Self::Internal
    }
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let (status, code) = match self {
            Self::Invalid => (StatusCode::BAD_REQUEST, "bad_request"),
            Self::Unauthorized => (StatusCode::UNAUTHORIZED, "unauthorized"),
            Self::Forbidden => (StatusCode::FORBIDDEN, "forbidden"),
            Self::NotFound => (StatusCode::NOT_FOUND, "not_found"),
            Self::Conflict => (StatusCode::CONFLICT, "conflict"),
            Self::RateLimited => (StatusCode::TOO_MANY_REQUESTS, "rate_limited"),
            Self::Unavailable => (StatusCode::SERVICE_UNAVAILABLE, "unavailable"),
            Self::Internal => (StatusCode::INTERNAL_SERVER_ERROR, "internal"),
            Self::Upgrade => (StatusCode::UPGRADE_REQUIRED, "upgrade_required"),
        };
        let mut error = json!({"code": code, "message": self.to_string()});
        if self == Self::RateLimited {
            error["retry_after"] = 60.into();
        }
        let mut response = (status, Json(json!({"error": error}))).into_response();
        if self == Self::RateLimited {
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, "60".parse().unwrap());
        }
        response
    }
}

pub(crate) fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

pub(crate) fn token(prefix: &str) -> String {
    let mut bytes = [0; 32];
    OsRng.fill_bytes(&mut bytes);
    format!("{prefix}{}", URL_SAFE_NO_PAD.encode(bytes))
}

pub(crate) fn digest(purpose: &str, raw: &str) -> String {
    let hash = Sha256::new()
        .chain_update(purpose)
        .chain_update([0])
        .chain_update(raw)
        .finalize();
    format!("{hash:x}")
}

pub(crate) fn bearer(headers: &HeaderMap) -> Result<&str> {
    let mut values = headers.get_all(header::AUTHORIZATION).iter();
    let (scheme, value) = values
        .next()
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split_once(' '))
        .ok_or(Error::Unauthorized)?;
    if values.next().is_some() || !scheme.eq_ignore_ascii_case("Bearer") || value.is_empty() {
        return Err(Error::Unauthorized);
    }
    Ok(value)
}

async fn issue_web(tx: &mut dyn Executor, config: &Config, user_id: &str) -> Result<String> {
    let raw = token("qw_");
    let time = now();
    create!(Session {
        session_id: Uuid::new_v4().simple().to_string(),
        user_id: user_id,
        scope: "web",
        token_digest: digest("web", &raw),
        created_at: time,
        last_seen_at: time,
        expires_at: time.saturating_add(config.auth.web_session_hours * 3_600_000),
    })
    .exec(tx)
    .await?;
    Ok(raw)
}

/// Recheck under the owner's write lock so a concurrent revocation cannot race a mutation.
pub(crate) async fn require_session(tx: &mut dyn Executor, p: &Principal) -> Result<()> {
    session_expiry(tx, p)
        .await?
        .map(|_| ())
        .ok_or(Error::Unauthorized)
}

async fn session_expiry(tx: &mut dyn Executor, p: &Principal) -> toasty::Result<Option<i64>> {
    let rows = sql::query(
        "SELECT s.expires_at FROM sessions s JOIN users u ON u.user_id = s.user_id
         WHERE s.session_id = $1 AND s.user_id = $2 AND s.scope = $3
         AND s.revoked_at IS NULL AND s.expires_at > $4 AND u.state = 'active'",
    )
    .bind(p.session_id.as_str())
    .bind(p.user_id.as_str())
    .bind(p.scope)
    .bind(now())
    .exec(tx)
    .await?;
    Ok(rows
        .first()
        .and_then(|row| match row.as_record_unwrap()[0] {
            Value::I64(expires) => Some(expires),
            _ => None,
        }))
}

impl AuthService {
    pub(crate) async fn expires(&self, p: &Principal) -> Result<i64> {
        self.db
            .read(async |conn| session_expiry(conn, p).await)
            .await?
            .ok_or(Error::Unauthorized)
    }

    pub fn new(db: Database, config: Arc<Config>) -> Self {
        Self {
            db,
            config,
            flows: Arc::default(),
            policy: Arc::default(),
            revoked: tokio::sync::broadcast::Sender::new(64),
        }
    }

    pub(crate) async fn authenticate(&self, raw: &str, scope: &'static str) -> Result<Principal> {
        let prefix = match scope {
            "web" => "qw_",
            "device" => "qs_",
            _ => return Err(Error::Unauthorized),
        };
        if raw.len() != 46 || !raw.starts_with(prefix) {
            return Err(Error::Unauthorized);
        }
        let hash = digest(scope, raw);
        let rows = self
            .db
            .read(async |conn| {
                sql::query(
                    "SELECT s.user_id, s.session_id, s.last_seen_at, s.device_id FROM sessions s
                 JOIN users u ON u.user_id = s.user_id WHERE s.token_digest = $1 AND s.scope = $2
                 AND s.revoked_at IS NULL AND s.expires_at > $3 AND u.state = 'active'",
                )
                .bind(hash.as_str())
                .bind(scope)
                .bind(now())
                .exec(conn)
                .await
            })
            .await?;
        let row = rows.first().ok_or(Error::Unauthorized)?.as_record_unwrap();
        let p = Principal {
            user_id: row[0].as_str().ok_or(Error::Internal)?.to_owned(),
            session_id: row[1].as_str().ok_or(Error::Internal)?.to_owned(),
            scope,
            device_id: row[3].as_str().map(str::to_owned),
        };
        let Value::I64(seen) = row[2] else {
            return Err(Error::Internal);
        };
        if scope == "device" && now().saturating_sub(seen) >= 60_000 {
            self.db
                .write_checked(Some(&p.user_id), async |tx| {
                    require_session(tx, &p).await?;
                    let time = now();
                    let expires =
                        time.saturating_add(self.config.auth.device_idle_days * 86_400_000);
                    let refreshed = sql::statement(
                        "UPDATE sessions SET last_seen_at = $1, expires_at = $2
                         WHERE session_id = $3 AND user_id = $4 AND scope = 'device'
                         AND revoked_at IS NULL AND expires_at > $1 AND last_seen_at = $5",
                    )
                    .bind(time)
                    .bind(expires)
                    .bind(p.session_id.as_str())
                    .bind(p.user_id.as_str())
                    .bind(seen)
                    .exec(tx)
                    .await?;
                    if refreshed == 0 {
                        // Another request may have already renewed this same session.
                        require_session(tx, &p).await?;
                    }
                    Ok::<_, Error>(())
                })
                .await?;
        }
        Ok(p)
    }
}

pub fn routes(auth: AuthService) -> Router {
    device::routes()
        .merge(web::routes())
        .layer(DefaultBodyLimit::max(32 * 1024))
        .layer(middleware::from_fn_with_state(
            auth.clone(),
            policy::protect,
        ))
        .with_state(auth)
}

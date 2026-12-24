//! Protocol 4 library and object endpoints shared by native and web clients.

mod changes;
mod export;
mod gc;
mod graph;
mod history;
mod library;
mod lifecycle;
mod live;
mod model;
mod objects;
mod space;

pub use lifecycle::preview_gc;

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, Weak},
    time::Duration,
};

use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{FromRequestParts, Request, State},
    http::{Method, StatusCode, header, request::Parts},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
};
use http_body_util::BodyExt;
use serde::Serialize;
use serde_json::json;
use tokio::{
    sync::{Notify, RwLock, Semaphore, watch},
    time::timeout,
};

use crate::{
    auth::{self, AuthService, Principal},
    config::Config,
    db::{Database, DatabaseError},
    storage::{ObjectStore, StorageError},
};

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
struct Head {
    commit: Option<String>,
    seq: i64,
}

type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
enum Error {
    #[error(transparent)]
    Auth(#[from] auth::Error),
    #[error("invalid request")]
    Invalid,
    #[error("operation conflicts with current state")]
    Conflict,
    #[error("resource no longer available")]
    Gone,
    #[error("invalid object or reference")]
    BadObject,
    #[error("transfer or library limit exceeded")]
    TooLarge,
    #[error("storage quota exceeded")]
    Quota,
    #[error("hourly upload limit exceeded")]
    RateLimited(u64),
    #[error("resource not found")]
    NotFound,
    #[error("service temporarily unavailable")]
    Unavailable,
    #[error("internal server error")]
    Internal,
    #[error("unsupported library format")]
    Upgrade,
    #[error("library head has moved")]
    HeadMoved(Head),
    #[error("missing objects")]
    Missing(Vec<String>),
}

impl From<DatabaseError> for Error {
    fn from(value: DatabaseError) -> Self {
        Self::Auth(value.into())
    }
}

impl From<toasty::Error> for Error {
    fn from(_: toasty::Error) -> Self {
        Self::Internal
    }
}

impl From<StorageError> for Error {
    fn from(_: StorageError) -> Self {
        Self::Unavailable
    }
}

impl From<serde_json::Error> for Error {
    fn from(_: serde_json::Error) -> Self {
        Self::Invalid
    }
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let (status, code) = match self {
            Self::Auth(e) => return e.into_response(),
            Self::Invalid => return auth::Error::Invalid.into_response(),
            Self::NotFound => return auth::Error::NotFound.into_response(),
            Self::Unavailable => return auth::Error::Unavailable.into_response(),
            Self::Internal => return auth::Error::Internal.into_response(),
            Self::Conflict => (StatusCode::CONFLICT, "conflict"),
            Self::Gone => (StatusCode::GONE, "gone"),
            Self::Upgrade => (StatusCode::UPGRADE_REQUIRED, "upgrade_required"),
            Self::BadObject => (StatusCode::BAD_REQUEST, "bad_object"),
            Self::TooLarge => (StatusCode::PAYLOAD_TOO_LARGE, "too_large"),
            Self::Quota => (StatusCode::PAYLOAD_TOO_LARGE, "quota_exceeded"),
            Self::RateLimited(_) => (StatusCode::TOO_MANY_REQUESTS, "rate_limited"),
            Self::HeadMoved(_) => (StatusCode::CONFLICT, "head_moved"),
            Self::Missing(_) => (StatusCode::CONFLICT, "missing_objects"),
        };
        let mut error = json!({"code":code, "message":self.to_string()});
        match &self {
            Self::HeadMoved(head) => error["head"] = json!(head),
            Self::Missing(ids) => error["missing"] = json!(&ids[..ids.len().min(100)]),
            Self::RateLimited(seconds) => error["retry_after"] = json!(seconds),
            _ => {}
        }
        let mut response = (status, Json(json!({"error":error}))).into_response();
        if let Self::RateLimited(seconds) = self {
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, seconds.into());
        }
        response
    }
}

#[derive(Clone)]
pub struct SyncService {
    auth: AuthService,
    db: Database,
    config: Arc<Config>,
    store: ObjectStore,
    live: Arc<live::Hub>,
    exports: Arc<export::Exports>,
    cleanup: Arc<Notify>,
    traffic: Arc<objects::Traffic>,
    buffers: Arc<Semaphore>,
    snapshots: Arc<UserLocks<RwLock<()>>>,
    collectors: Arc<UserLocks<tokio::sync::Mutex<()>>>,
    stop: watch::Receiver<()>,
}

impl SyncService {
    pub fn new(auth: AuthService, store: ObjectStore, stop: watch::Receiver<()>) -> Self {
        Self {
            db: auth.db.clone(),
            config: auth.config.clone(),
            auth,
            store,
            live: Arc::default(),
            exports: Arc::default(),
            cleanup: Arc::default(),
            traffic: Arc::default(),
            buffers: Arc::new(Semaphore::new(8)),
            snapshots: Arc::default(),
            collectors: Arc::default(),
            stop,
        }
    }

    pub fn routes(&self) -> Router {
        objects::routes()
            .merge(library::routes())
            .merge(history::routes())
            .merge(export::routes())
            .merge(space::routes())
            .route("/api/account", delete(lifecycle::delete_account))
            .route("/v1/libraries/{id}/changes", post(changes::pull))
            .layer(middleware::from_fn_with_state(self.clone(), access))
            .merge(export::download_routes())
            .route("/v1/libraries/{id}/live", get(live::upgrade))
            .layer(middleware::from_fn_with_state(
                self.auth.clone(),
                auth::policy::protect,
            ))
            .with_state(self.clone())
    }

    // A reader holds this lock only while using a snapshot or materializing response bytes.
    fn gc_lock(&self, user: &str) -> Arc<RwLock<()>> {
        self.snapshots.get(user)
    }

    pub async fn maintain(&self) {
        tokio::join!(export::run(self), lifecycle::run(self));
    }
}

#[derive(Default)]
struct UserLocks<T>(Mutex<HashMap<String, Weak<T>>>);

impl<T: Default> UserLocks<T> {
    fn get(&self, user: &str) -> Arc<T> {
        let mut locks = self.0.lock().unwrap();
        if let Some(lock) = locks.get(user).and_then(Weak::upgrade) {
            return lock;
        }
        locks.retain(|_, lock| lock.strong_count() > 0);
        let lock = Arc::new(T::default());
        locks.insert(user.to_owned(), Arc::downgrade(&lock));
        lock
    }
}

pub async fn recover(db: &Database, store: &ObjectStore, config: &Config) -> std::io::Result<()> {
    objects::recover(db, store, config)
        .await
        .map_err(std::io::Error::other)
}

async fn access(State(s): State<SyncService>, mut req: Request, next: Next) -> Result<Response> {
    let p = if req.uri().path().starts_with("/api/") {
        s.auth.web_session(req.headers()).await?
    } else {
        s.auth
            .authenticate(auth::bearer(req.headers())?, "device")
            .await?
    };
    let mut stop = s.stop.clone();
    let receive = async {
        let permit = s.buffers.acquire().await.map_err(|_| Error::Unavailable)?;
        if matches!(
            *req.method(),
            Method::POST | Method::PUT | Method::PATCH | Method::DELETE
        ) {
            let path = req.uri().path();
            let limit = if req.method() == Method::PUT {
                model::MAX_BLOB
            } else if path.ends_with("/upload") || path.ends_with("/commit") {
                model::MAX_BATCH
            } else {
                128 * 1024
            };
            let body = receive_body(std::mem::take(req.body_mut()), limit).await?;
            req.extensions_mut().insert(Payload(body));
        }
        Ok::<_, Error>(permit)
    };
    let _permit = tokio::select! {
        _ = stop.changed() => return Err(Error::Unavailable),
        result = timeout(Duration::from_secs(300), receive) => result.map_err(|_| Error::Unavailable)??,
    };
    // Never hold a snapshot lock while waiting for a client to upload its request.
    let _guard = if req.uri().path() == "/v1/me/space/pending/clear" {
        // The collector takes the exclusive side of this lock while marking.
        None
    } else {
        Some(s.gc_lock(&p.user_id).read_owned().await)
    };
    s.auth.expires(&p).await?;
    req.extensions_mut().insert(p);
    Ok(next.run(req).await)
}

async fn receive_body(mut body: Body, limit: usize) -> Result<Bytes> {
    let mut bytes = Vec::new();
    while let Some(frame) = timeout(Duration::from_secs(30), body.frame())
        .await
        .map_err(|_| Error::Invalid)?
    {
        let Ok(data) = frame.map_err(|_| Error::Invalid)?.into_data() else {
            continue;
        };
        if data.len() > limit - bytes.len() {
            return Err(Error::TooLarge);
        }
        bytes.extend_from_slice(&data);
    }
    Ok(bytes.into())
}

struct Device(Principal);

impl FromRequestParts<SyncService> for Device {
    type Rejection = Error;

    async fn from_request_parts(parts: &mut Parts, _: &SyncService) -> Result<Self> {
        parts
            .extensions
            .remove::<Principal>()
            .map(Device)
            .ok_or(auth::Error::Unauthorized.into())
    }
}

#[derive(Clone)]
struct Payload(Bytes);

impl FromRequestParts<SyncService> for Payload {
    type Rejection = Error;

    async fn from_request_parts(parts: &mut Parts, _: &SyncService) -> Result<Self> {
        parts.extensions.remove::<Self>().ok_or(Error::Invalid)
    }
}

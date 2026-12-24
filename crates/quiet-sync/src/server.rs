use std::{
    fs::{self, File, TryLockError},
    io,
    net::SocketAddr,
    path::Path,
    time::Duration,
};

use axum::{
    Router,
    extract::State,
    http::{StatusCode, header},
    routing::get,
};
use quiet_sync::{
    auth::{self, AuthService},
    config::{Config, LOCK_FILE},
    db::Database,
    storage::{ObjectKey, ObjectStore},
    sync::{self, SyncService},
};
use toasty::migration::MigrationReport;
use tokio::{net::TcpListener, sync::watch, time::timeout};
use tracing::info;

pub(crate) fn lock_instance(dir: &Path) -> io::Result<File> {
    fs::create_dir_all(dir)
        .map_err(|e| io::Error::other(format!("cannot create server.data_dir: {e}")))?;
    let lock = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(LOCK_FILE))
        .map_err(|e| io::Error::other(format!("cannot open instance lock: {e}")))?;
    lock.try_lock().map_err(|e| match e {
        TryLockError::WouldBlock => io::Error::new(
            io::ErrorKind::WouldBlock,
            "another instance holds the data directory lock",
        ),
        TryLockError::Error(e) => io::Error::other(format!("cannot lock data directory: {e}")),
    })?;
    Ok(lock)
}

async fn bind(addr: SocketAddr, field: &str) -> io::Result<TcpListener> {
    TcpListener::bind(addr)
        .await
        .map_err(|e| io::Error::other(format!("cannot bind {field} at {addr}: {e}")))
}

#[derive(Clone)]
struct Backends {
    db: Database,
    store: ObjectStore,
}

async fn ready(State(backends): State<Backends>) -> (StatusCode, &'static str) {
    let probe = async { tokio::join!(backends.db.available(), backends.store.available()) };
    match timeout(Duration::from_secs(3), probe).await {
        Ok((true, true)) => (StatusCode::OK, "ready\n"),
        _ => (StatusCode::SERVICE_UNAVAILABLE, "not ready\n"),
    }
}

fn health_routes(backends: Backends) -> Router {
    Router::new()
        .route("/health", get(|| async { "ok\n" }))
        .route("/ready", get(ready))
        .with_state(backends)
}

fn metrics_routes() -> Router {
    Router::new().route(
        "/metrics",
        get(|| async {
            (
                [(
                    header::CONTENT_TYPE,
                    "text/plain; version=0.0.4; charset=utf-8",
                )],
                concat!(
                    "# HELP quiet_sync_build_info Version of the running server.\n",
                    "# TYPE quiet_sync_build_info gauge\n",
                    "quiet_sync_build_info{version=\"",
                    env!("CARGO_PKG_VERSION"),
                    "\"} 1\n"
                ),
            )
        }),
    )
}

#[cfg(unix)]
async fn shutdown_signal() -> io::Result<()> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    tokio::select! {
        _ = terminate.recv() => Ok(()),
        _ = interrupt.recv() => Ok(()),
    }
}

#[cfg(not(unix))]
async fn shutdown_signal() -> io::Result<()> {
    tokio::signal::ctrl_c().await
}

async fn listen(
    listener: TcpListener,
    app: Router,
    mut stop: watch::Receiver<()>,
) -> io::Result<()> {
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        let _ = stop.changed().await;
    })
    .await
}

pub(crate) async fn open_database(config: &Config) -> io::Result<(Database, MigrationReport)> {
    let db = Database::open(&config.database)
        .await
        .map_err(io::Error::other)?;
    let report = db.migrate().await.map_err(io::Error::other)?;
    Ok((db, report))
}

#[tokio::main(flavor = "current_thread")]
pub async fn migrate(config: &Config) -> io::Result<()> {
    let _lock = lock_instance(&config.server.data_dir)?;
    let (_db, report) = open_database(config).await?;
    println!(
        "Migrations applied: {}, skipped: {}.",
        report.applied(),
        report.skipped()
    );
    Ok(())
}

pub(crate) async fn verify_store(db: &Database, store: &ObjectStore) -> io::Result<()> {
    store.check().await.map_err(io::Error::other)?;
    // A successful probe alone cannot distinguish an empty mount from the expected store.
    if let Some(row) = db.startup_sample().await.map_err(io::Error::other)? {
        let key = ObjectKey::from_stored(&row.user_id, &row.sha, &row.storage_key)
            .map_err(io::Error::other)?;
        store
            .verify_size(&key, row.size_bytes as u64)
            .await
            .map_err(io::Error::other)?;
    }
    Ok(())
}

async fn initialize(config: &Config) -> io::Result<Backends> {
    let (db, report) = open_database(config).await?;
    info!(
        applied = report.applied(),
        skipped = report.skipped(),
        "Database migrations complete"
    );
    let store = ObjectStore::open(&config.storage)
        .await
        .map_err(io::Error::other)?;
    verify_store(&db, &store).await?;
    sync::recover(&db, &store, config).await?;
    Ok(Backends { db, store })
}

#[tokio::main]
pub async fn run(config: Config) -> io::Result<()> {
    let _lock = lock_instance(&config.server.data_dir)?;
    let backends = initialize(&config).await?;
    let main = bind(config.server.listen, "server.listen").await?;
    let metrics = match config.observability.metrics_listen {
        Some(addr) => Some(bind(addr, "observability.metrics_listen").await?),
        None => None,
    };
    let (shutdown, stop) = watch::channel(());
    let admin = crate::admin::Channel::bind(&config.server.data_dir)?;
    let auth = AuthService::new(backends.db.clone(), config.into());
    let sync = SyncService::new(auth.clone(), backends.store.clone(), stop.clone());
    let app = health_routes(backends)
        .merge(crate::web::routes())
        .merge(auth::routes(auth.clone()))
        .merge(sync.routes());
    let commands = admin.serve(auth, sync.clone(), stop.clone());
    let recovery = async move {
        sync.maintain().await;
        Ok::<_, io::Error>(())
    };
    info!(address = %main.local_addr()?, "Serving quiet-sync");
    let http = listen(main, app, stop.clone());
    let telemetry = async {
        if let Some(listener) = metrics {
            info!(address = %listener.local_addr()?, "Serving metrics");
            listen(listener, metrics_routes(), stop).await?;
        }
        Ok::<_, io::Error>(())
    };
    let signal = async move {
        shutdown_signal().await?;
        info!("Shutting down");
        shutdown.send_replace(());
        // Upgraded sockets run outside Axum's HTTP drain. Wait for their stop receivers to drop.
        let _ = timeout(Duration::from_secs(3), shutdown.closed()).await;
        Ok::<_, io::Error>(())
    };
    tokio::try_join!(signal, http, telemetry, commands, recovery)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use axum::{body::Body, http::Request};
    use quiet_sync::db::models::{Object, User};
    use toasty::create;
    use tower::ServiceExt;

    use super::*;

    #[test]
    fn instance_lock_survives_directory_reuse_and_releases_on_drop() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("instance");
        let lock = lock_instance(&dir).unwrap();
        assert!(lock_instance(&dir).is_err());
        drop(lock);
        assert!(dir.join(LOCK_FILE).exists());
        lock_instance(&dir).unwrap();
    }

    #[tokio::test]
    async fn default_backends_survive_restart() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("config.toml");
        fs::write(&file, "server.public_url = 'http://localhost'").unwrap();
        exercise_restart(Config::load(file).unwrap()).await;
    }

    #[tokio::test]
    #[ignore = "requires QUIET_SYNC_TEST_CONFIG with an empty, disposable database and store"]
    async fn configured_backends_survive_restart() {
        let file = std::env::var_os("QUIET_SYNC_TEST_CONFIG").unwrap();
        exercise_restart(Config::load(file).unwrap()).await;
    }

    async fn exercise_restart(config: Config) {
        const SHA: &str = "f2ba8f84ab5c1bce84a7b441cb1959cfc7093b7f";
        let _lock = lock_instance(&config.server.data_dir).unwrap();
        let Backends { db, store } = initialize(&config).await.unwrap();
        let key = ObjectKey::new("owner", SHA).unwrap();
        db.write(None, async |tx| {
            create!(User {
                user_id: "owner",
                reserved_bytes: 3
            })
            .exec(tx)
            .await?;
            create!(Object {
                user_id: "owner",
                sha: SHA,
                kind: "blob",
                state: "writing",
                size_bytes: 3,
                storage_key: key.as_str(),
                protect_until: 100,
                changed_at: 1,
            })
            .exec(tx)
            .await?;
            Ok(())
        })
        .await
        .unwrap();
        store.write(&key, b"abc".to_vec()).await.unwrap();
        drop((db, store));
        let backends = initialize(&config).await.unwrap();
        let row = backends.db.startup_sample().await.unwrap().unwrap();
        assert_eq!(row.state, "ready");
        assert_eq!(row.sha, SHA);
        let owner = backends
            .db
            .read(async |conn| User::filter_by_user_id("owner").first().exec(conn).await)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (owner.reserved_bytes, owner.used_bytes, owner.pending_bytes),
            (0, 3, 3)
        );
        assert_eq!(backends.store.read(&key).await.unwrap(), b"abc");
        backends.store.delete(&key).await.unwrap();
        drop(backends);
        assert!(initialize(&config).await.is_err());
    }

    #[tokio::test]
    async fn liveness_readiness_and_metrics_are_separate() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("config.toml");
        fs::write(&file, "server.public_url = 'http://localhost'").unwrap();
        let config = Config::load(file).unwrap();
        let router = health_routes(initialize(&config).await.unwrap());
        for (router, path, status) in [
            (router.clone(), "/health", StatusCode::OK),
            (router.clone(), "/ready", StatusCode::OK),
            (router.clone(), "/metrics", StatusCode::NOT_FOUND),
            (metrics_routes(), "/metrics", StatusCode::OK),
            (metrics_routes(), "/health", StatusCode::NOT_FOUND),
            (metrics_routes(), "/ready", StatusCode::NOT_FOUND),
        ] {
            let request = Request::get(path).body(Body::empty()).unwrap();
            let response = router.oneshot(request).await.unwrap();
            assert_eq!(response.status(), status, "{path}");
        }
        fs::rename(
            config.server.data_dir.join("store"),
            temp.path().join("offline"),
        )
        .unwrap();
        for (path, status) in [
            ("/ready", StatusCode::SERVICE_UNAVAILABLE),
            ("/health", StatusCode::OK),
        ] {
            let request = Request::get(path).body(Body::empty()).unwrap();
            assert_eq!(
                router.clone().oneshot(request).await.unwrap().status(),
                status
            );
        }
    }
}

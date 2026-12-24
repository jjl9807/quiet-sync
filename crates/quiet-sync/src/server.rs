use std::{
    fs::{self, File, TryLockError},
    io,
    net::SocketAddr,
    path::Path,
};

use axum::{
    Router,
    http::{StatusCode, header},
    routing::get,
};
use quiet_sync::config::{Config, LOCK_FILE};
use tokio::{net::TcpListener, sync::watch};
use tracing::info;

fn lock_instance(dir: &Path) -> io::Result<File> {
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
        TryLockError::WouldBlock => {
            io::Error::other("another instance holds the data directory lock")
        }
        TryLockError::Error(e) => io::Error::other(format!("cannot lock data directory: {e}")),
    })?;
    Ok(lock)
}

async fn bind(addr: SocketAddr, field: &str) -> io::Result<TcpListener> {
    TcpListener::bind(addr)
        .await
        .map_err(|e| io::Error::other(format!("cannot bind {field} at {addr}: {e}")))
}

fn health_routes() -> Router {
    // Readiness stays closed until database migrations, storage checks and recovery are wired in.
    Router::new()
        .route("/health", get(|| async { "ok\n" }))
        .route(
            "/ready",
            get(|| async { (StatusCode::SERVICE_UNAVAILABLE, "not ready\n") }),
        )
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
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            let _ = stop.changed().await;
        })
        .await
}

#[tokio::main]
pub async fn run(config: Config) -> io::Result<()> {
    let _lock = lock_instance(&config.server.data_dir)?;
    let main = bind(config.server.listen, "server.listen").await?;
    let metrics = match config.observability.metrics_listen {
        Some(addr) => Some(bind(addr, "observability.metrics_listen").await?),
        None => None,
    };
    let (shutdown, stop) = watch::channel(());
    info!(address = %main.local_addr()?, "Serving health checks only. Sync is not ready");
    let http = listen(main, health_routes(), stop.clone());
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
        drop(shutdown);
        Ok::<_, io::Error>(())
    };
    tokio::try_join!(signal, http, telemetry)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use axum::{body::Body, http::Request};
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
    async fn liveness_readiness_and_metrics_are_separate() {
        for (router, path, status) in [
            (health_routes(), "/health", StatusCode::OK),
            (health_routes(), "/ready", StatusCode::SERVICE_UNAVAILABLE),
            (health_routes(), "/metrics", StatusCode::NOT_FOUND),
            (metrics_routes(), "/metrics", StatusCode::OK),
            (metrics_routes(), "/health", StatusCode::NOT_FOUND),
            (metrics_routes(), "/ready", StatusCode::NOT_FOUND),
        ] {
            let request = Request::get(path).body(Body::empty()).unwrap();
            let response = router.oneshot(request).await.unwrap();
            assert_eq!(response.status(), status, "{path}");
        }
    }
}

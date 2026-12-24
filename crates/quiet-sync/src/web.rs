//! Embedded user center. Only explicit entry points serve the application shell.

use axum::{
    Router,
    http::{StatusCode, Uri, header},
    response::{IntoResponse, Response},
    routing::get,
};
use rust_embed::RustEmbed;

#[derive(RustEmbed)]
#[folder = "$OUT_DIR/dist/"]
struct Assets;

pub fn routes() -> Router {
    Router::new()
        .route("/", get(index))
        .route("/auth/complete", get(index))
        .route("/auth/failed", get(index))
        .route("/pair", get(index))
        .route("/favicon.svg", get(asset))
        .route("/assets/{*path}", get(asset))
}

async fn index() -> Response {
    let mut response = file("index.html", "no-store");
    let headers = response.headers_mut();
    headers.insert(header::REFERRER_POLICY, "same-origin".parse().unwrap());
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        "default-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'; form-action 'self'; img-src 'self' https: data:; style-src 'self' 'unsafe-inline'"
            .parse().unwrap(),
    );
    response
}

async fn asset(uri: Uri) -> Response {
    let path = uri.path().trim_start_matches('/');
    let cache = if path.starts_with("assets/") {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    };
    file(path, cache)
}

fn file(path: &str, cache: &str) -> Response {
    let Some(asset) = Assets::get(path) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    (
        [
            (header::CONTENT_TYPE, asset.metadata.mimetype()),
            (header::CACHE_CONTROL, cache),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        asset.data,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::{Body, to_bytes},
        http::Request,
    };
    use tower::ServiceExt;

    async fn get(path: &str) -> Response {
        routes()
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn all_entry_points_reference_embedded_immutable_assets() {
        let index = Assets::get("index.html").unwrap();
        for path in [
            "/",
            "/?download=1",
            "/auth/complete",
            "/auth/failed",
            "/pair",
        ] {
            let response = get(path).await;
            assert_eq!(response.status(), 200);
            assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
            assert_eq!(response.headers()[header::REFERRER_POLICY], "same-origin");
            assert_eq!(response.headers()[header::CONTENT_TYPE], "text/html");
            assert!(
                response
                    .headers()
                    .contains_key(header::CONTENT_SECURITY_POLICY)
            );
            assert_eq!(
                to_bytes(response.into_body(), 1 << 20)
                    .await
                    .unwrap()
                    .as_ref(),
                index.data.as_ref()
            );
        }
        let html = std::str::from_utf8(&index.data).unwrap();
        let scripts = html
            .split('"')
            .filter(|s| s.starts_with("/assets/"))
            .collect::<Vec<_>>();
        assert!(scripts.iter().any(|path| path.ends_with(".js")));
        for path in scripts {
            let response = get(path).await;
            assert_eq!(response.status(), 200, "{path}");
            assert_eq!(
                response.headers()[header::CACHE_CONTROL],
                "public, max-age=31536000, immutable"
            );
            let mime = response.headers()[header::CONTENT_TYPE].to_str().unwrap();
            if path.ends_with(".js") {
                assert!(mime.ends_with("/javascript"));
            } else if path.ends_with(".css") {
                assert_eq!(mime, "text/css");
            }
        }
        let favicon = get("/favicon.svg").await;
        assert_eq!(favicon.status(), 200);
        assert_eq!(favicon.headers()[header::CONTENT_TYPE], "image/svg+xml");
        assert_eq!(favicon.headers()[header::CACHE_CONTROL], "no-cache");
    }

    #[tokio::test]
    async fn missing_files_and_unknown_api_paths_never_serve_html() {
        for path in [
            "/assets/missing.js",
            "/assets/../index.html",
            "/api/missing",
            "/v1/missing",
            "/config.toml",
            "/auth/callback/missing",
        ] {
            assert_eq!(get(path).await.status(), 404, "{path}");
        }
    }
}

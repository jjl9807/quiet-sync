use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    sync::Mutex,
    time::{Duration, Instant},
};

use axum::{
    extract::{ConnectInfo, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header::*},
    middleware::Next,
    response::{IntoResponse, Response},
};

use super::{AuthService, Error, Principal, Result, digest};

const METHODS: &str = "GET, POST, PUT, PATCH, DELETE";
const HEADERS: &str =
    "Authorization, Content-Type, Quiet-Protocol, Quiet-App, Quiet-Object, Quiet-Device";
const CAPACITY: usize = 8192;

#[derive(Default)]
pub(super) struct Policy {
    counters: Mutex<HashMap<String, (Instant, u32)>>,
    approvals: Mutex<HashMap<String, (Instant, String)>>,
}

impl Policy {
    pub(super) fn limit(&self, kind: &str, key: &str, max: u32) -> Result<()> {
        let mut counters = self.counters.lock().map_err(|_| Error::Internal)?;
        let key = digest(kind, key);
        let now = Instant::now();
        if counters.len() >= CAPACITY && !counters.contains_key(&key) {
            counters.retain(|_, (until, _)| *until > now);
            if counters.len() >= CAPACITY {
                return Err(Error::RateLimited);
            }
        }
        let entry = counters.entry(key).or_insert((now, 0));
        if entry.0 <= now {
            *entry = (now + Duration::from_secs(60), 0);
        }
        if entry.1 >= max {
            return Err(Error::RateLimited);
        }
        entry.1 += 1;
        Ok(())
    }

    // A fresh proof is good for a single named operation in the original web session.
    pub(super) fn approve(&self, p: &Principal, operation: String) -> Result<()> {
        let mut approvals = self.approvals.lock().map_err(|_| Error::Internal)?;
        let now = Instant::now();
        approvals.retain(|_, (expires, _)| *expires > now);
        if approvals.len() >= CAPACITY {
            return Err(Error::Unavailable);
        }
        approvals.insert(
            p.session_id.clone(),
            (now + Duration::from_secs(300), operation),
        );
        Ok(())
    }

    pub(super) fn consume(&self, p: &Principal, operation: &str) -> Result<()> {
        let mut approvals = self.approvals.lock().map_err(|_| Error::Internal)?;
        if let Some((expires, action)) = approvals.get(&p.session_id)
            && *expires > Instant::now()
            && action == operation
        {
            approvals.remove(&p.session_id);
            return Ok(());
        }
        Err(Error::Forbidden)
    }
}

fn source(request: &Request, trusted: &[ipnet::IpNet]) -> IpAddr {
    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|info| info.0.ip().to_canonical())
        .unwrap_or(IpAddr::from([127, 0, 0, 1]));
    let is_trusted = |ip: &IpAddr| trusted.iter().any(|net| net.contains(ip));
    if is_trusted(&peer) {
        let lines: Vec<_> = request
            .headers()
            .get_all("x-forwarded-for")
            .iter()
            .collect();
        for line in lines.into_iter().rev() {
            let Ok(value) = line.to_str() else {
                return peer;
            };
            for address in value.rsplit(',') {
                let Ok(ip) = address.trim().parse::<IpAddr>() else {
                    return peer;
                };
                let ip = ip.to_canonical();
                if !is_trusted(&ip) {
                    return ip;
                }
            }
        }
    }
    peer
}

fn one<'a>(headers: &'a HeaderMap, key: &str) -> Result<Option<&'a str>> {
    let mut values = headers.get_all(key).iter();
    let value = values
        .next()
        .map(|v| v.to_str().map_err(|_| Error::Forbidden))
        .transpose()?;
    if values.next().is_some() {
        return Err(Error::Forbidden);
    }
    Ok(value)
}

fn preflight(headers: &HeaderMap) -> Result<()> {
    let method = one(headers, "access-control-request-method")?.ok_or(Error::Forbidden)?;
    if !METHODS.split(", ").any(|m| m == method) {
        return Err(Error::Forbidden);
    }
    if let Some(requested) = one(headers, "access-control-request-headers")? {
        for key in requested.split(',') {
            if !HEADERS
                .split(", ")
                .any(|h| h.eq_ignore_ascii_case(key.trim()))
            {
                return Err(Error::Forbidden);
            }
        }
    }
    Ok(())
}

fn validate(service: &AuthService, request: &Request, quiet: bool) -> Result<()> {
    let path = request.uri().path();
    if quiet {
        let protocol = one(request.headers(), "quiet-protocol")?;
        // Browser upgrades supply the version in the query. The live handler checks it before accepting the socket.
        let live = path
            .strip_prefix("/v1/libraries/")
            .and_then(|path| path.strip_suffix("/live"))
            .is_some_and(|id| !id.is_empty() && !id.contains('/'));
        let download = request.method() == Method::GET
            && path
                .strip_prefix("/v1/exports/")
                .and_then(|tail| tail.split_once('/'))
                .is_some_and(|(id, token)| {
                    !id.is_empty() && !token.is_empty() && !token.contains('/')
                });
        if protocol != Some("4")
            && !(protocol.is_none() && (path == "/v1/status" || live || download))
        {
            return Err(Error::Upgrade);
        }
    } else if !matches!(*request.method(), Method::GET | Method::HEAD)
        && (one(request.headers(), "origin")?.is_none()
            // The download form verifies a one-time session-bound CSRF value instead.
            || (path != "/exports/download" && one(request.headers(), "x-quiet-sync")? != Some("1")))
    {
        return Err(Error::Forbidden);
    }
    if matches!(
        path,
        "/v1/auth/pair"
            | "/api/auth/register"
            | "/api/auth/login"
            | "/api/auth/reauth"
            | "/api/account/password"
    ) || path.starts_with("/api/auth/start/")
    {
        let ip = source(request, &service.config.server.trusted_proxies);
        service.policy.limit("source", &ip.to_string(), 60)?;
    }
    Ok(())
}

pub(crate) async fn protect(
    State(service): State<AuthService>,
    request: Request,
    next: Next,
) -> Response {
    let quiet = request.uri().path().starts_with("/v1/");
    let cors_allowed = quiet && !request.uri().path().starts_with("/v1/exports/");
    let server = &service.config.server;
    let origin = one(request.headers(), "origin");
    let allowed = match origin {
        Ok(None) => true,
        Ok(Some(value)) => {
            value == server.public_url.origin().ascii_serialization()
                || cors_allowed
                    && server
                        .allowed_origins
                        .iter()
                        .any(|url| value == url.origin().ascii_serialization())
        }
        Err(_) => false,
    };
    let cors = request.headers().get(ORIGIN).cloned();
    let options = quiet && request.method() == Method::OPTIONS;
    let mut response = if !allowed {
        Error::Forbidden.into_response()
    } else if options {
        if cors.is_some() && preflight(request.headers()).is_ok() {
            StatusCode::NO_CONTENT.into_response()
        } else {
            Error::Forbidden.into_response()
        }
    } else if let Err(error) = validate(&service, &request, quiet) {
        error.into_response()
    } else {
        next.run(request).await
    };
    let headers = response.headers_mut();
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers
        .entry(REFERRER_POLICY)
        .or_insert(HeaderValue::from_static("no-referrer"));
    headers.append(VARY, HeaderValue::from_static("Origin"));
    if cors_allowed
        && allowed
        && let Some(origin) = cors
    {
        headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, origin);
        headers.insert(
            ACCESS_CONTROL_EXPOSE_HEADERS,
            HeaderValue::from_static("Quiet-Object, Retry-After"),
        );
        if options {
            headers.insert(
                ACCESS_CONTROL_ALLOW_METHODS,
                HeaderValue::from_static(METHODS),
            );
            headers.insert(
                ACCESS_CONTROL_ALLOW_HEADERS,
                HeaderValue::from_static(HEADERS),
            );
        }
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{auth::routes, config::Config, db::Database};
    use axum::body::Body;
    use tower::ServiceExt;

    #[test]
    fn client_address_respects_the_trusted_proxy_boundary() {
        let mut req = Request::new(Body::empty());
        req.extensions_mut()
            .insert(ConnectInfo("10.1.1.1:443".parse::<SocketAddr>().unwrap()));
        let proxies = ["10.0.0.0/8".parse().unwrap()];
        let key = "x-forwarded-for";
        req.headers_mut()
            .append(key, "192.0.2.9, 192.0.2.1".parse().unwrap());
        req.headers_mut().append(key, "10.2.2.2".parse().unwrap());
        assert_eq!(source(&req, &[]), IpAddr::from([10, 1, 1, 1]));
        assert_eq!(source(&req, &proxies), IpAddr::from([192, 0, 2, 1]));
        req.headers_mut().append(key, "malformed".parse().unwrap());
        assert_eq!(source(&req, &proxies), IpAddr::from([10, 1, 1, 1]));
    }

    #[tokio::test]
    async fn quiet_cors_does_not_authorize_browser_writes() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(&path, "server.public_url = 'https://sync.example.org'").unwrap();
        let config = Config::load(path).unwrap();
        let db = Database::open(&config.database).await.unwrap();
        db.migrate().await.unwrap();
        let app = routes(AuthService::new(db, config.into()));
        let send = async |request: axum::http::request::Builder| {
            app.clone()
                .oneshot(request.body(Body::empty()).unwrap())
                .await
                .unwrap()
        };
        let official = "https://app.quiet.md";
        let options = || {
            Request::options("/v1/auth/pair")
                .header(ORIGIN, official)
                .header(ACCESS_CONTROL_REQUEST_METHOD, "POST")
        };
        let ok = send(options().header(
            ACCESS_CONTROL_REQUEST_HEADERS,
            "quiet-protocol, content-type",
        ))
        .await;
        assert_eq!(ok.status(), StatusCode::NO_CONTENT);
        assert_eq!(ok.headers()[ACCESS_CONTROL_ALLOW_ORIGIN], official);
        assert!(!ok.headers().contains_key(ACCESS_CONTROL_ALLOW_CREDENTIALS));
        let denied = send(options().header(ACCESS_CONTROL_REQUEST_HEADERS, "X-Quiet-Sync")).await;
        assert_eq!(denied.status(), StatusCode::FORBIDDEN);
        for origin in [
            "null",
            "https://app.quiet.md:8080",
            "https://untrusted.example.org",
        ] {
            let response = send(Request::get("/v1/status").header(ORIGIN, origin)).await;
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
            assert!(!response.headers().contains_key(ACCESS_CONTROL_ALLOW_ORIGIN));
        }
        let old = send(
            Request::get("/v1/me")
                .header(ORIGIN, official)
                .header("quiet-protocol", "3"),
        )
        .await;
        assert_eq!(old.status(), StatusCode::UPGRADE_REQUIRED);
        assert_eq!(old.headers()[ACCESS_CONTROL_ALLOW_ORIGIN], official);
        assert_eq!(old.headers()[VARY], "Origin");
        for req in [
            Request::post("/api/auth/login")
                .header(ORIGIN, official)
                .header("x-quiet-sync", "1"),
            Request::post("/api/auth/login").header(ORIGIN, "https://sync.example.org"),
            Request::post("/api/auth/login").header("x-quiet-sync", "1"),
        ] {
            let response = send(req).await;
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
            assert_eq!(response.headers()[CACHE_CONTROL], "no-store");
        }
        assert_eq!(
            send(Request::get("/v1/me")).await.status(),
            StatusCode::UPGRADE_REQUIRED
        );
        assert_eq!(
            send(Request::get("/v1/status")).await.status(),
            StatusCode::OK
        );
        for index in 0..61 {
            let response = send(
                Request::post("/v1/auth/pair")
                    .header("quiet-protocol", "4")
                    .header("x-forwarded-for", format!("192.0.2.{index}")),
            )
            .await;
            if index == 60 {
                assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
                assert_eq!(response.headers()[RETRY_AFTER], "60");
            } else {
                assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            }
        }
    }
}

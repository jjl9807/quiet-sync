use std::{fs, net::SocketAddr, sync::Arc};

use axum::{
    Router,
    body::{Body, to_bytes},
    extract::ConnectInfo,
    http::{Request, header},
};
use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};
use toasty::sql;
use tower::ServiceExt;

use crate::{
    auth::{self, AuthService, Principal, issue_web, now},
    config::Config,
    db::{Database, models::Session},
};

struct Fixture {
    _dir: TempDir,
    service: AuthService,
    router: Router,
    owner: Principal,
    cookie: String,
}

impl Fixture {
    async fn new() -> Self {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            r#"
            [server]
            public_url = "https://sync.example.org"
            [auth.password]
            enabled = false
            [[auth.providers]]
            type = "oidc"
            name = "Team"
            issuer = "https://id.example.org"
            client_id = "client"
            client_secret = "test"
            [data]
            default_quota = "10GB"
            [limits]
            max_file_size = "500MB"
            max_files_per_library = 50
        "#,
        )
        .unwrap();
        let config = Arc::new(Config::load(path).unwrap());
        let db = Database::open(&config.database).await.unwrap();
        db.migrate().await.unwrap();
        let cookie = db
            .write_checked(None, async |tx| {
                sql::statement(
                    "INSERT INTO users (user_id, name, used_bytes, current_bytes, pending_bytes)
                            VALUES ('a', 'Alice', 50, 15, 5), ('b', 'Bob', 0, 0, 0)",
                )
                .exec(tx)
                .await?;
                issue_web(tx, &config, "a").await
            })
            .await
            .unwrap();
        let service = AuthService::new(db, config);
        let owner = service.authenticate(&cookie, "web").await.unwrap();
        let router = auth::routes(service.clone());
        Self {
            _dir: dir,
            service,
            router,
            owner,
            cookie,
        }
    }

    async fn request(&self, method: &str, path: &str, bearer: &str, body: Value) -> (u16, Value) {
        let address = SocketAddr::from(([127, 0, 0, 1], 50000));
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .extension(ConnectInfo(address));
        if path != "/v1/status" {
            request = request
                .header("quiet-protocol", "4")
                .header("quiet-app", "0.2.16/web");
        }
        if !bearer.is_empty() {
            request = request.header(header::AUTHORIZATION, format!("Bearer {bearer}"));
        }
        let request = if body.is_null() {
            request.body(Body::empty())
        } else {
            request
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
        }
        .unwrap();
        let response = self.router.clone().oneshot(request).await.unwrap();
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        let status = response.status().as_u16();
        let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    async fn call(&self, method: &str, path: &str, bearer: &str, status: u16) -> Value {
        let (actual, response) = self.request(method, path, bearer, Value::Null).await;
        assert_eq!(actual, status, "{method} {path}");
        response
    }

    async fn pair(&self, secret: &str, device: &str) -> (u16, Value) {
        self.request(
            "POST",
            "/v1/auth/pair",
            "",
            json!({
                "secret": secret, "device_id": device, "device_name": device,
                "platform": "web", "user_id": "b",
            }),
        )
        .await
    }

    async fn connect(&self, secret: &str, device: &str) -> String {
        let (status, body) = self.pair(secret, device).await;
        assert_eq!(status, 200);
        assert_eq!(body["user"]["id"], "a");
        let raw = body["token"].as_str().unwrap();
        assert!(raw.starts_with("qs_"));
        raw.to_owned()
    }

    async fn update(&self, stmt: &str) {
        self.service
            .db
            .write(Some("a"), async |tx| sql::statement(stmt).exec(tx).await)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn selfhost_discovery_and_me_in_external_only_mode() {
    let f = Fixture::new().await;
    let status = f.call("GET", "/v1/status", "", 200).await;
    assert_eq!(
        status,
        json!({"ok":true, "mode":"selfhost", "protocol":4, "min_protocol":4, "e2ee":"off"})
    );
    let pair = f.service.rotate_key(&f.owner).await.unwrap();
    let key = pair["key"].as_str().unwrap();
    assert!(key.starts_with("qk_"));
    assert_eq!(pair["link"], format!("https://sync.example.org/pair#{key}"));
    let device = f.connect(key, "phone").await;
    f.call("GET", "/v1/me", &f.cookie, 401).await;
    f.call("DELETE", "/v1/me", &device, 403).await;
    let me = f.call("GET", "/v1/me", &device, 200).await;
    assert_eq!(
        me["user"],
        json!({"id":"a","name":"Alice","email":"","picture":null,"plan":"self"})
    );
    assert_eq!(
        me["usage"],
        json!({"current":15,"history":35,"pending":5,"quota":10_000_000_000_i64})
    );
    assert_eq!(
        me["limits"],
        json!({"max_file_bytes":500_000_000,"max_files_per_library":50,"upload_bytes_per_hour":9_007_199_254_740_991_i64})
    );
    f.update("UPDATE users SET quota_mode = 'limited', quota_bytes = 0 WHERE user_id = 'a'")
        .await;
    assert_eq!(
        f.call("GET", "/v1/me", &device, 200).await["usage"]["quota"],
        0
    );
    f.update("UPDATE users SET quota_mode = 'unlimited', quota_bytes = NULL WHERE user_id = 'a'")
        .await;
    assert_eq!(
        f.call("GET", "/v1/me", &device, 200).await["usage"]["quota"],
        9_007_199_254_740_991_i64
    );
}

#[tokio::test]
async fn one_time_pairing_is_atomic_and_rotation_keeps_active_sessions() {
    let f = Fixture::new().await;
    let key = f.service.rotate_key(&f.owner).await.unwrap();
    let key = key["key"].as_str().unwrap();
    let device = f.connect(key, "phone").await;
    let issued = now();
    let pair = f.call("POST", "/v1/pair", &device, 200).await;
    let code = pair["code"].as_str().unwrap();
    assert!(code.starts_with("qp_"));
    assert_eq!(
        pair["link"],
        format!("https://sync.example.org/pair#{code}")
    );
    assert!((issued + 600_000..=now() + 600_000).contains(&pair["expires"].as_i64().unwrap()));
    f.update(
        "CREATE TRIGGER fail_session BEFORE INSERT ON sessions WHEN NEW.device_id = 'abort'
              BEGIN SELECT RAISE(ABORT, 'session insertion failed'); END",
    )
    .await;
    assert_eq!(f.pair(code, "abort").await.0, 500);
    let (left, right) = tokio::join!(f.pair(code, "tablet"), f.pair(code, "laptop"));
    assert!(matches!((left.0, right.0), (200, 401) | (401, 200)));
    assert_eq!(f.pair(code, "late").await.0, 401);
    let expired = f.service.pair_code(&f.owner).await.unwrap();
    f.update("UPDATE pair_codes SET expires_at = 1 WHERE used_at IS NULL")
        .await;
    assert_eq!(
        f.pair(expired["code"].as_str().unwrap(), "late").await.0,
        401
    );
    let pending = f.service.pair_code(&f.owner).await.unwrap();
    let rotated = f.call("POST", "/v1/selfhost/key", &device, 200).await;
    assert_eq!(f.pair(key, "old").await.0, 401);
    assert_eq!(
        f.pair(pending["code"].as_str().unwrap(), "old").await.0,
        401
    );
    f.call("GET", "/v1/me", &device, 200).await;
    f.connect(rotated["key"].as_str().unwrap(), "new").await;
}

#[tokio::test]
async fn revocation_is_scoped_to_owner_device_and_session() {
    let f = Fixture::new().await;
    let pair = f.service.rotate_key(&f.owner).await.unwrap();
    let key = pair["key"].as_str().unwrap();
    let t = f.connect(key, "tablet").await;
    let t2 = f.connect(key, "tablet").await;
    let phone = f.connect(key, "phone").await;
    let other = f
        .service
        .db
        .write_checked(Some("b"), async |tx| {
            issue_web(tx, &f.service.config, "b").await
        })
        .await
        .unwrap();
    let other = f.service.authenticate(&other, "web").await.unwrap();
    let other_key = f.service.rotate_key(&other).await.unwrap();
    let (_, paired) = f.pair(other_key["key"].as_str().unwrap(), "tablet").await;
    let bob = paired["token"].as_str().unwrap();
    let devices = f.service.devices(&f.owner).await.unwrap();
    assert_eq!(devices["devices"].as_array().unwrap().len(), 2);
    assert!(
        devices["devices"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["device_id"] == "tablet" && d["sessions"] == 2)
    );
    let list = f.call("GET", "/v1/sessions", &t, 200).await;
    let sessions = list["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 3);
    let current = sessions.iter().find(|s| s["current"] == true).unwrap();
    assert_eq!(current["kind"], "web");
    assert_eq!(current["app_version"], "0.2.16/web");
    let path = format!("/v1/sessions/{}", current["id"].as_str().unwrap());
    f.call("DELETE", &path, bob, 404).await;
    let revoked = f.call("DELETE", &path, &phone, 200).await;
    assert_eq!(revoked, json!({"revoked":1,"current":false}));
    f.call("GET", "/v1/me", &t, 401).await;
    f.call("DELETE", "/v1/sessions?devices=tablet", &phone, 400)
        .await;
    f.call("DELETE", "/v1/sessions?device=", &phone, 400).await;
    let revoked = f
        .call("DELETE", "/v1/sessions?device=tablet", &phone, 200)
        .await;
    assert_eq!(revoked["revoked"], 1);
    f.call("GET", "/v1/me", &t2, 401).await;
    let revoked = f.call("DELETE", "/v1/sessions", &phone, 200).await;
    assert_eq!(revoked, json!({"revoked":1,"current":true}));
    f.call("GET", "/v1/me", &phone, 401).await;
    f.service.authenticate(&f.cookie, "web").await.unwrap();
    f.call("GET", "/v1/me", bob, 200).await;
    f.call("POST", "/v1/auth/logout", bob, 200).await;
    f.call("GET", "/v1/me", bob, 401).await;
}

#[tokio::test]
async fn devices_refresh_only_before_expiration() {
    let f = Fixture::new().await;
    let pair = f.service.pair_code(&f.owner).await.unwrap();
    let raw = f.connect(pair["code"].as_str().unwrap(), "laptop").await;
    f.update("UPDATE sessions SET last_seen_at = 1 WHERE scope = 'device'")
        .await;
    let before = now();
    f.call("GET", "/v1/me", &raw, 200).await;
    let session = f
        .service
        .db
        .read(async |conn| {
            Session::filter(Session::fields().scope().eq("device"))
                .get(conn)
                .await
        })
        .await
        .unwrap();
    assert!(session.last_seen_at >= before);
    assert_eq!(
        session.expires_at - session.last_seen_at,
        90 * 86_400_000_i64
    );
    assert_eq!(session.token_digest, auth::digest("device", &raw));
    f.update("UPDATE sessions SET expires_at = 1 WHERE scope = 'device'")
        .await;
    f.call("GET", "/v1/me", &raw, 401).await;
}

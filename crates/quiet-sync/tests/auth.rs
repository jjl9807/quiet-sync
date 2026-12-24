use std::{fs, sync::Arc};

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{HeaderMap, Request, header::*, request::Builder},
};
use qrcode::{QrCode, render::svg};
use quiet_sync::{
    auth::{self, AuthService},
    config::Config,
    db::Database,
};
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

#[tokio::test]
async fn sqlite() {
    exercise("").await;
}

#[tokio::test]
#[ignore = "requires a disposable database at QUIET_SYNC_TEST_POSTGRES"]
async fn postgres() {
    exercise(
        r#"
        [database]
        backend = "postgresql"
        url = "${QUIET_SYNC_TEST_POSTGRES}"
        "#,
    )
    .await;
}

struct Client {
    app: Router,
    cookie: Option<String>,
}

struct Reply {
    headers: HeaderMap,
    body: Value,
}

impl Reply {
    fn session(&self, cleared: bool) -> &str {
        assert_eq!(self.body, json!({}));
        assert_eq!(self.headers.get_all(SET_COOKIE).iter().count(), 1);
        let header = self.headers[SET_COOKIE].to_str().unwrap();
        let mut parts = header.split("; ");
        let cookie = parts.next().unwrap();
        let value = cookie.strip_prefix("__Host-quiet_session=").unwrap();
        let flags: Vec<_> = parts.collect();
        for flag in ["Path=/", "HttpOnly", "Secure", "SameSite=Lax"] {
            assert!(flags.contains(&flag));
        }
        assert!(
            !flags
                .iter()
                .any(|s| s.to_ascii_lowercase().starts_with("domain="))
        );
        if cleared {
            assert!(value.is_empty() && flags.contains(&"Max-Age=0"));
        } else {
            assert!(value.starts_with("qw_") && flags.contains(&"Max-Age=7200"));
        }
        cookie
    }
}

impl Client {
    async fn send(&self, req: Builder, input: Value, status: u16) -> Reply {
        let path = req.uri_ref().unwrap().path().to_owned();
        let (actual, reply) = self.request(req, input).await;
        assert_eq!(actual, status, "{path}");
        reply
    }

    async fn request(&self, mut req: Builder, input: Value) -> (u16, Reply) {
        let path = req.uri_ref().unwrap().path().to_owned();
        if let Some(cookie) = &self.cookie {
            req = req.header(COOKIE, cookie);
        }
        if path.starts_with("/v1/") {
            req = req.header("quiet-protocol", "4");
        } else {
            req = req
                .header(ORIGIN, "https://sync.example.org")
                .header("x-quiet-sync", "1");
        }
        let body = if input.is_null() {
            Body::empty()
        } else {
            req = req.header(CONTENT_TYPE, "application/json");
            Body::from(input.to_string())
        };
        let response = self
            .app
            .clone()
            .oneshot(req.body(body).unwrap())
            .await
            .unwrap();
        let status = response.status().as_u16();
        let (parts, body) = response.into_parts();
        let headers = parts.headers;
        assert_eq!(headers[CACHE_CONTROL], "no-store");
        assert_eq!(headers[REFERRER_POLICY], "no-referrer");
        let body: Value = serde_json::from_slice(&to_bytes(body, 1 << 20).await.unwrap()).unwrap();
        if status >= 400 {
            assert!(body["error"]["code"].is_string());
            assert!(!headers.contains_key(SET_COOKIE));
        }
        (status, Reply { headers, body })
    }

    async fn sign_in(&self, path: &str, input: Value) -> Self {
        let reply = self.send(Request::post(path), input, 200).await;
        Self {
            app: self.app.clone(),
            cookie: Some(reply.session(false).to_owned()),
        }
    }

    async fn get(&self, path: &str, status: u16) -> Value {
        self.send(Request::get(path), Value::Null, status)
            .await
            .body
    }

    async fn post(&self, path: &str, input: Value, status: u16) -> Value {
        self.send(Request::post(path), input, status).await.body
    }
}

fn check_qr(reply: &Value, field: &str, prefix: &str) {
    let secret = reply[field].as_str().unwrap();
    assert!(secret.starts_with(prefix));
    assert_eq!(
        reply["link"],
        format!("https://sync.example.org/pair#{secret}")
    );
    let deep_link = format!(
        "quietmd://open?view=sync&connect=https%3A%2F%2Fsync.example.org%2Fpair%23{secret}"
    );
    let svg = QrCode::new(deep_link)
        .unwrap()
        .render::<svg::Color>()
        .build();
    assert!(reply["qr_svg"] == svg);
}

async fn exercise(database: &str) {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("config.toml");
    let settings = r#"
        server.public_url = "https://sync.example.org"
        auth.web_session_hours = 2
        auth.password.allow_registration = true
    "#;
    fs::write(&file, format!("{settings}{database}")).unwrap();
    let config = Config::load(file).unwrap();
    let db = Database::open(&config.database).await.unwrap();
    db.migrate().await.unwrap();
    let guest = Client {
        app: auth::routes(AuthService::new(db, Arc::new(config))),
        cookie: None,
    };
    assert_eq!(
        guest.get("/api/auth/methods", 200).await,
        json!({"password": true, "registration": true, "providers": []})
    );

    let username = Uuid::new_v4().simple().to_string();
    let credentials = json!({"username": username, "password": "initial password"});
    let mut registration = credentials.clone();
    registration["email"] = "user@example.org".into();
    let first = guest.sign_in("/api/auth/register", registration).await;
    let second = guest.sign_in("/api/auth/login", credentials.clone()).await;
    let account = first.get("/api/account", 200).await;
    assert_eq!(account["name"], username);
    assert_eq!(account["email"], "user@example.org");
    assert!(account["id"].is_string() && account["key_rotated_at"].is_null());
    let patch = || Request::patch("/api/account");
    first.send(patch(), json!({"username":"other"}), 400).await;
    first
        .send(patch(), json!({"picture":"http://example.org/pic"}), 400)
        .await;
    let profile = json!({"name": "New name", "email": "", "picture": "https://example.org/pic"});
    first.send(patch(), profile.clone(), 200).await;
    let edited = second.get("/api/account", 200).await;
    assert_eq!(edited["id"], account["id"]);
    assert_eq!(edited["username"], username);
    assert_eq!(edited["name"], profile["name"]);
    assert_eq!(edited["picture"], profile["picture"]);
    assert_eq!(edited["email"], Value::Null);

    // A proof is bound to one session and one operation, even for two browsers of the same user.
    let proof = |op: &str| json!({"password": credentials["password"], "operation": op});
    first.post("/api/pair", Value::Null, 403).await;
    let wrong = json!({"password": "wrong password", "operation": "pair"});
    first.post("/api/auth/reauth", wrong, 401).await;
    first.post("/api/pair", Value::Null, 403).await;
    assert_eq!(
        first.post("/api/auth/reauth", proof("pair"), 200).await,
        json!({})
    );
    second.post("/api/pair", Value::Null, 403).await;
    first.post("/api/pair/key", Value::Null, 403).await;
    let code = first.post("/api/pair", Value::Null, 200).await;
    check_qr(&code, "code", "qp_");
    first.post("/api/pair", Value::Null, 403).await;
    let exchange = json!({"secret":code["code"], "device_id":"reader", "device_name":"Reader", "platform":"web"});
    let redeem = || guest.request(Request::post("/v1/auth/pair"), exchange.clone());
    let paired = match tokio::join!(redeem(), redeem()) {
        ((200, reply), (401, _)) | ((401, _), (200, reply)) => reply,
        ((left, _), (right, _)) => panic!("unexpected pairing results {left}, {right}"),
    };
    assert!(!paired.headers.contains_key(SET_COOKIE));
    assert_eq!(paired.body["user"]["id"], account["id"]);
    assert_eq!(paired.body["user"]["name"], edited["name"]);
    guest.post("/v1/auth/pair", exchange, 401).await;
    let token = paired.body["token"].as_str().unwrap();
    assert!(token.starts_with("qs_"));
    first
        .post("/api/auth/reauth", proof("rotate_key"), 200)
        .await;
    let key = first.post("/api/pair/key", Value::Null, 200).await;
    check_qr(&key, "key", "qk_");
    first.post("/api/pair/key", Value::Null, 403).await;
    let rotated = first.get("/api/account", 200).await;
    assert!(rotated["key_rotated_at"].is_i64());
    assert!(!rotated.to_string().contains(key["key"].as_str().unwrap()));

    // A Quiet client with platform "web" still uses a device token.
    let cookie = first.cookie.as_deref().unwrap();
    let web = cookie.split_once('=').unwrap().1;
    let bearer = |path: &str, value: &str| {
        Request::get(path).header(AUTHORIZATION, format!("Bearer {value}"))
    };
    let device = || bearer("/v1/me", token);
    let me = guest.send(device(), Value::Null, 200).await;
    assert_eq!(me.body["user"], paired.body["user"]);
    first.get("/v1/me", 401).await;
    guest.send(bearer("/v1/me", web), Value::Null, 401).await;
    guest
        .send(bearer("/api/account", token), Value::Null, 401)
        .await;
    let account_with = |value| Request::get("/api/account").header(COOKIE, value);
    guest
        .send(
            account_with(format!("__Host-quiet_session={token}")),
            Value::Null,
            401,
        )
        .await;
    guest
        .send(
            account_with(format!("{cookie}; {cookie}")),
            Value::Null,
            401,
        )
        .await;

    let change = json!({"old_password":credentials["password"], "new_password":"updated password"});
    first
        .send(Request::post("/api/account/password"), change, 200)
        .await
        .session(true);
    first.get("/api/account", 401).await;
    second.get("/api/account", 401).await;
    guest.post("/api/auth/login", credentials, 401).await;
    let updated = json!({"username": username, "password":"updated password"});
    let third = guest.sign_in("/api/auth/login", updated).await;
    let devices = third.get("/api/devices", 200).await;
    assert_eq!(devices["devices"][0]["device_id"], "reader");
    assert_eq!(devices["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(devices["sessions"][0]["current"], false);
    third
        .send(Request::post("/api/auth/logout"), Value::Null, 200)
        .await
        .session(true);
    third.get("/api/account", 401).await;
    guest.send(device(), Value::Null, 200).await;
}

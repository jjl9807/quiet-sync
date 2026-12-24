use std::{collections::HashSet, sync::Arc};

use axum::{
    body::{Body, to_bytes},
    http::{Method, Request},
};
use sha2::{Digest, Sha256};
use tokio::sync::watch;
use tower::ServiceExt;

use super::{
    retention::{DAY, cutoff, retain},
    *,
};
use crate::{
    auth::{AuthService, now},
    config::Config,
    db::{Database, models::User},
    storage::ObjectStore,
};

#[test]
fn only_explicit_whole_history_and_before_filters_are_understood() {
    assert_eq!(cutoff(b"").unwrap(), None);
    assert_eq!(cutoff(b"{}").unwrap(), None);
    assert_eq!(cutoff(br#"{"before":12}"#).unwrap(), Some(12));
    for invalid in [
        "null",
        "[]",
        " ",
        r#"{"before":null}"#,
        r#"{"before":1,"paths":[]}"#,
        r#"{"paths":["x"]}"#,
        r#"{"internal":true}"#,
        r#"{"deleted":true}"#,
        r#"{"befoer":20}"#,
    ] {
        assert!(matches!(cutoff(invalid.as_bytes()), Err(Error::Invalid)));
    }
}

#[test]
fn retention_boundaries_use_utc_monday_and_inclusive_age_limits() {
    let tiered = History::Tiered {
        full_days: 7,
        hourly_until_days: 30,
        daily_until_days: 180,
        weekly_until_days: 365,
    };
    let time = 400 * DAY;
    let mut seen = HashSet::new();
    let mut keep = |at| retain(&tiered, time, at, &mut seen);
    assert!(keep(time - 7 * DAY) && keep(time - 7 * DAY));
    assert!(keep(time - 7 * DAY - 1) && !keep(time - 7 * DAY - 2));
    assert!(keep(time - 30 * DAY) && keep(time - 30 * DAY - 1));
    assert!(keep(time - 180 * DAY) && !keep(time - 180 * DAY));
    let monday = 102 * DAY;
    assert!(keep(monday + 7 * DAY - 1) && !keep(monday) && keep(monday - 1));
    assert!(keep(time - 365 * DAY) && !keep(time - 365 * DAY - 1));
    assert!(retain(&History::Forever, time, 0, &mut seen));
}

struct Client {
    s: SyncService,
    app: Router,
    device: String,
    browser: String,
    _stop: watch::Sender<()>,
    _dir: tempfile::TempDir,
}

impl Client {
    async fn new() -> Result<Self> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "server.public_url = 'http://localhost'\ndata.history.mode = 'tiered'\nlimits.max_upload_per_hour = '1MiB'",
        )
        .unwrap();
        let config = Config::load(path).unwrap();
        let db = Database::open(&config.database).await?;
        db.migrate().await?;
        let device = format!("qs_{}", "a".repeat(43));
        let browser = format!("qw_{}", "b".repeat(43));
        db.write(None, async |tx| {
            let digest = |scope: &str, secret: &str| format!("{:x}", Sha256::digest(format!("{scope}\0{secret}")));
            sql::statement("INSERT INTO users (user_id) VALUES ('owner')").exec(tx).await?;
            sql::statement(
                "INSERT INTO sessions (session_id, user_id, scope, token_digest, device_id, kind, device_name, created_at, last_seen_at, expires_at)
                 VALUES ('device', 'owner', 'device', $1, 'd', 'app', 'Phone', $2, $2, $3),
                        ('browser', 'owner', 'web', $4, NULL, NULL, NULL, $2, $2, $3)",
            ).bind(digest("device", &device)).bind(now()).bind(now()+DAY).bind(digest("web", &browser)).exec(tx).await?;
            Ok(())
        }).await?;
        let store = ObjectStore::open(&config.storage).await?;
        let (stop, signal) = watch::channel(());
        let s = SyncService::new(AuthService::new(db, Arc::new(config)), store, signal);
        Ok(Self {
            app: s.routes(),
            s,
            device,
            browser,
            _stop: stop,
            _dir: dir,
        })
    }

    async fn request(&self, method: Method, path: &str, body: impl Into<Body>) -> (u16, Value) {
        let req = Request::builder().method(method).uri(path);
        let req = if path.starts_with("/api/") {
            req.header("origin", "http://localhost")
                .header("x-quiet-sync", "1")
                .header("cookie", format!("quiet_session={}", self.browser))
        } else {
            req.header("quiet-protocol", "4")
                .header("authorization", format!("Bearer {}", self.device))
        };
        let reply = self
            .app
            .clone()
            .oneshot(req.body(body.into()).unwrap())
            .await
            .unwrap();
        let status = reply.status().as_u16();
        let bytes = to_bytes(reply.into_body(), 1 << 20).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    async fn get(&self, path: &str) -> Value {
        let (status, value) = self.request(Method::GET, path, "").await;
        assert_eq!(status, 200, "{path} {value}");
        value
    }

    async fn post(&self, path: &str, body: Value, expected: u16) -> Value {
        let (status, value) = self.request(Method::POST, path, body.to_string()).await;
        assert_eq!(status, expected, "{path} {value}");
        value
    }

    async fn create(&self) -> String {
        let lib = self
            .post("/v1/libraries", json!({"name":"Notes", "format":6}), 201)
            .await;
        format!("/v1/libraries/{}", lib["id"].as_str().unwrap())
    }

    async fn push(&self, path: &str, parent: Option<&str>, names: &[&str]) -> String {
        use model::{Frame, Kind, hash};
        let mut frames = Vec::new();
        let mut frame = |kind, bytes: Vec<u8>| {
            let sha = hash(kind, &bytes);
            Frame {
                sha: sha.clone(),
                kind,
                body: bytes.into(),
            }
            .append_to(&mut frames);
            sha
        };
        let sha = frame(Kind::Blob, vec![1]);
        let entries: Vec<_> = names
            .iter()
            .map(|name| json!({"name":name,"kind":"file","sha":sha,"size":1}))
            .collect();
        let tree = frame(Kind::Tree, serde_json::to_vec(&entries).unwrap());
        let commit = frame(
            Kind::Commit,
            serde_json::to_vec(&json!({
                "v":1,"tree":tree,"parent":parent,"device":"d","device_name":"Phone",
                "time":9,"message":"edit","enc":"none","format":6,"app":"test"
            }))
            .unwrap(),
        );
        let mut body = format!("{}\n", json!({"expect": parent, "commit": commit})).into_bytes();
        body.extend(frames);
        let (status, reply) = self
            .request(Method::POST, &format!("{path}/commit"), body)
            .await;
        assert_eq!(status, 200, "{reply}");
        commit
    }
}

#[tokio::test]
async fn survivors_rebuild_history_and_restore_without_rewriting_commits() -> Result<()> {
    let c = Client::new().await?;
    let l = c.create().await;
    let first = c.push(&l, None, &["x"]).await;
    let second = c.push(&l, Some(&first), &["x", "y"]).await;
    let third = c.push(&l, Some(&second), &["y"]).await;
    let fourth = c.push(&l, Some(&third), &["z"]).await;
    let log = format!("{l}/log");
    let file = format!("{l}/history");
    let restore = format!("{l}/restore");
    let clear = format!("{l}/history/clear");
    let t = 500 * DAY;
    c.s.db
        .write(Some("owner"), async |tx| {
            sql::statement(
                "UPDATE library_commits SET committed_at = CASE WHEN seq <= 2 THEN $1 ELSE $2 END",
            )
            .bind(t - 8 * DAY)
            .bind(t)
            .exec(tx)
            .await
        })
        .await?;
    maintain(&c.s, "owner", t).await?;
    let commits = c.get(&format!("{log}?before=4&limit=2")).await;
    assert_eq!(commits["commits"][0]["seq"], 3);
    assert_eq!(commits["commits"][1]["parent"], first);
    let x = c.post(&file, json!({"path":"x"}), 200).await;
    assert_eq!(x["versions"][0]["commit"], third);
    assert!(x["versions"][0]["sha"].is_null());
    assert_eq!(x["versions"][1]["commit"], second);
    c.post(&restore, json!({"commit":first}), 404).await;
    let traffic = async || {
        c.s.db
            .read(async |conn| User::all().get(conn).await)
            .await
            .unwrap()
            .upload_bytes
    };
    let uploaded = traffic().await;
    let restored = c.post(&restore, json!({"commit":second}), 200).await;
    assert!(uploaded > 0);
    assert_eq!(traffic().await, uploaded);
    assert_eq!(restored["seq"], 5);
    assert_eq!(c.get(&log).await["commits"][0]["parent"], fourth);
    assert_eq!(
        c.post(&restore, json!({"commit":second}), 200).await,
        restored
    );
    c.post(&clear, json!({"paths":["x"]}), 400).await;
    assert_eq!(c.get(&log).await["commits"].as_array().unwrap().len(), 4);
    c.post(&clear, json!({"before":t}), 200).await;
    c.post(&restore, json!({"commit":second}), 404).await;
    assert_eq!(
        c.post(&file, json!({"path":"y"}), 200).await["versions"][2]["commit"],
        third
    );
    let restored = c.post(&restore, json!({"commit":third}), 200).await;
    assert_eq!(restored["seq"], 6);
    assert_eq!(c.request(Method::POST, &clear, "").await.0, 200);
    assert_eq!(c.get(&log).await["commits"].as_array().unwrap().len(), 1);
    let y = c.post(&file, json!({"path":"y"}), 200).await;
    assert_eq!(y["versions"][0]["commit"], restored["commit"]);
    assert_eq!(
        c.post(&file, json!({"path":"x"}), 200).await["versions"],
        json!([])
    );
    maintain(&c.s, "owner", i64::MAX).await?;
    assert_eq!(c.get(&format!("{l}/head")).await, restored);
    Ok(())
}

#[tokio::test]
async fn thinning_rebuilds_multiple_gaps_and_protects_a_later_head() -> Result<()> {
    let c = Client::new().await?;
    let path = c.create().await;
    let one = c.push(&path, None, &["x"]).await;
    let two = c.push(&path, Some(&one), &["x", "y"]).await;
    let three = c.push(&path, Some(&two), &["y", "z"]).await;
    let four = c.push(&path, Some(&three), &["z"]).await;
    let t = 500 * DAY;
    c.s.db
        .write(Some("owner"), async |tx| {
            sql::statement(
                "UPDATE library_commits SET committed_at = CASE WHEN seq <= 2 THEN $1 ELSE $2 END",
            )
            .bind(t - 10 * DAY)
            .bind(t - 8 * DAY)
            .exec(tx)
            .await
        })
        .await?;
    maintain(&c.s, "owner", t).await?;
    let rows = c.get(&format!("{path}/log")).await;
    assert_eq!(rows["commits"].as_array().unwrap().len(), 2);
    assert_eq!(rows["commits"][0]["commit"], four);
    assert_eq!(rows["commits"][1]["commit"], two);
    let x = c
        .post(&format!("{path}/history"), json!({"path":"x"}), 200)
        .await;
    assert_eq!(x["versions"][0]["commit"], four);
    assert!(x["versions"][0]["sha"].is_null());
    assert_eq!(x["versions"][1]["commit"], two);
    let stale =
        c.s.db
            .read(async |conn| Library::all().get(conn).await)
            .await?;
    c.push(&path, Some(&four), &["z", "zz"]).await;
    assert!(matches!(
        retention::prune(&c.s, &stale, Policy::Automatic(i64::MAX)).await,
        Err(Error::Conflict)
    ));
    let other = c.create().await;
    c.push(&other, None, &["unrelated"]).await;
    c.post(&format!("{other}/restore"), json!({"commit":two}), 404)
        .await;
    Ok(())
}

#[tokio::test]
async fn the_user_center_distinguishes_unlimited_quota_from_an_integer_limit() -> Result<()> {
    let c = Client::new().await?;
    assert_eq!(
        c.get("/api/space").await["usage"].get("quota"),
        Some(&Value::Null)
    );
    let marker = (1_i64 << 53) - 1;
    assert_eq!(c.get("/v1/me/space").await["usage"]["quota"], marker);
    for limit in [0, marker] {
        c.s.auth.quota("owner", Some(&format!("{limit}B"))).await?;
        assert_eq!(c.get("/api/space").await["usage"]["quota"], limit);
    }
    Ok(())
}

#[tokio::test]
async fn trash_accounting_expiry_and_competing_restoration() -> Result<()> {
    let c = Client::new().await?;
    let l = c.create().await;
    let web = l.replace("/v1/", "/api/");
    let head = c.push(&l, None, &["x"]).await;
    let current = async || {
        c.s.db
            .read(async |conn| User::all().get(conn).await)
            .await
            .unwrap()
            .current_bytes
    };
    let bytes = current().await;
    assert!(bytes > 0);
    let overview = c.get("/api/space/overview").await;
    assert_eq!(overview["usage"]["current"], bytes);
    assert_eq!(
        overview["active"],
        c.get("/api/libraries").await["libraries"]
    );
    assert_eq!(overview["trash"], json!([]));
    assert_eq!(c.request(Method::DELETE, &web, "").await.0, 200);
    assert_eq!(current().await, 0);
    assert_eq!(c.request(Method::GET, &l, "").await.0, 404);
    let deleted = c.get("/api/libraries?deleted=1").await;
    assert_eq!(deleted["libraries"][0]["head"], head);
    let overview = c.get("/api/space/overview").await;
    assert_eq!(overview["usage"]["current"], 0);
    assert_eq!(overview["active"], json!([]));
    assert_eq!(overview["trash"], deleted["libraries"]);
    let restored = c.post(&format!("{web}/undelete"), json!({}), 200).await;
    assert_eq!(restored["head"], head);
    assert_eq!(current().await, bytes);
    assert_eq!(c.request(Method::DELETE, &l, "").await.0, 200);
    c.s.db
        .write(Some("owner"), async |tx| {
            sql::statement("UPDATE libraries SET deleted_at = 10, purge_at = 11")
                .exec(tx)
                .await
        })
        .await?;
    c.post(&format!("{l}/undelete"), json!({}), 410).await;
    assert_eq!(c.get("/api/space/overview").await["trash"], json!([]));
    maintain(&c.s, "owner", 11).await?;
    assert!(
        c.s.db
            .read(async |conn| Library::all().exec(conn).await)
            .await?
            .is_empty()
    );
    let l = c.create().await;
    assert_eq!(c.request(Method::DELETE, &l, "").await.0, 200);
    let recover = format!("{l}/undelete");
    let purge = format!("{l}/purge");
    let (a, b) = tokio::join!(
        c.request(Method::POST, &recover, ""),
        c.request(Method::POST, &purge, "")
    );
    assert!(matches!((a.0, b.0), (200, 404 | 409) | (404 | 409, 200)));
    Ok(())
}

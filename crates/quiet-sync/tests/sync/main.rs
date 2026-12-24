//! Drive Protocol 4 over real HTTP and WebSocket connections on all backend combinations.

mod client;
mod data;

use std::fs;

use futures_util::SinkExt;
use quiet_sync::config::Config;
use reqwest::Method;
use serde_json::{Value, json};
use sha1::{Digest, Sha1};
use toasty::sql;
use tokio_tungstenite::tungstenite::Message;

use client::*;

#[tokio::test]
async fn sqlite_local() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("config.toml");
    fs::write(&file, "server.public_url = 'http://localhost'").unwrap();
    exercise(Config::load(file).unwrap()).await;
}

#[tokio::test]
#[ignore = "requires disposable backends at QUIET_SYNC_TEST_CONFIG"]
async fn configured() {
    exercise(Config::load(std::env::var_os("QUIET_SYNC_TEST_CONFIG").unwrap()).unwrap()).await;
}

struct Object {
    sha: String,
    frame: Vec<u8>,
    size: usize,
}

fn object(kind: &str, bytes: &[u8]) -> Object {
    let hash = Sha1::new_with_prefix(format!("{kind} {}\0", bytes.len()))
        .chain_update(bytes)
        .finalize();
    let sha = format!("{hash:x}");
    let mut frame = format!("{sha} {kind} {}\n", bytes.len()).into_bytes();
    frame.extend(bytes);
    Object {
        sha,
        frame,
        size: bytes.len(),
    }
}

fn pdf_tree(blob: &Object) -> Object {
    object(
        "tree",
        &serde_json::to_vec(&json!([{
            "name":"demo.pdf", "kind":"file", "sha":blob.sha, "size":blob.size
        }]))
        .unwrap(),
    )
}

fn commit(tree: &Object, parent: Option<&str>, name: &str) -> Object {
    object(
        "commit",
        &serde_json::to_vec(&json!({
            "v":1, "tree":tree.sha, "parent":parent, "device":name, "device_name":name,
            "time":10, "message":"sync", "enc":"none", "format":6, "app":"0.2.16",
        }))
        .unwrap(),
    )
}

fn push(commit: &Object, expect: Option<&str>, objects: &[&Object]) -> Vec<u8> {
    let mut bytes = format!("{}\n", json!({"expect":expect,"commit":commit.sha})).into_bytes();
    for obj in objects {
        bytes.extend(&obj.frame);
    }
    bytes
}

fn decode(bytes: &[u8]) -> (Value, &[u8]) {
    let end = bytes.iter().position(|&b| b == b'\n').unwrap();
    (
        serde_json::from_slice(&bytes[..end]).unwrap(),
        &bytes[end + 1..],
    )
}

async fn exercise(mut config: Config) {
    config.limits.max_upload_per_hour = Some(1 << 30);
    config.data.allow_account_deletion = true;
    let server = Server::start(config).await;
    let key = server.account("writer").await;
    let a = server.pair(&key, "A").await;
    let b = server.pair(&key, "B").await;
    let other = server.pair(&server.account("other").await, "A").await;
    let future = a
        .post("libraries", json!({"name":"New","format":7}), 426)
        .await;
    assert_eq!(future["error"]["code"], "upgrade_required");
    let created = a
        .post("libraries", json!({"name":"Notes","format":6}), 201)
        .await;
    let path = format!("libraries/{}", created["id"].as_str().unwrap());
    assert!(created["head"].is_null());
    let rename = |d: &Device| {
        d.request(Method::PATCH, &path)
            .json(&json!({"name":"  日记  "}))
    };
    json_reply(rename(&other), 404).await;
    let renamed = json_reply(rename(&a), 200).await;
    assert_eq!(renamed["name"], "日记");
    assert_eq!(b.get(&path).await, renamed);
    assert_eq!(a.get("libraries").await["libraries"], json!([renamed]));
    assert_eq!(a.get("libraries?deleted=1").await["libraries"], json!([]));
    assert_eq!(
        a.get(&format!("{path}/head")).await,
        json!({"commit":null,"seq":0})
    );
    assert_eq!(other.get("libraries").await, json!({"libraries":[]}));
    json_reply(other.request(Method::GET, &path), 404).await;
    refused(other.handshake(&path, false), 404).await;
    let mut bad = a.handshake(&path, true);
    bad.headers_mut().insert("origin", "null".parse().unwrap());
    refused(bad, 403).await;
    let mut old = a.handshake(&path, false);
    old.headers_mut()
        .insert("quiet-protocol", "3".parse().unwrap());
    refused(old, 426).await;

    let mut missing = a.handshake(&path, true);
    missing.headers_mut().remove("origin");
    refused(missing, 403).await;
    let mut source = a.open(&path, false).await;
    assert_eq!(
        text(&mut source).await,
        json!({"type":"head","commit":null,"seq":0})
    );
    assert_eq!(text(&mut source).await, json!({"type":"peers","devices":0}));
    let mut native = b.open(&path, false).await;
    assert_eq!(text(&mut native).await["seq"], 0);
    assert_eq!(text(&mut native).await["devices"], 1);
    assert_eq!(text(&mut source).await["devices"], 1);
    let mut browser = b.open(&path, true).await;
    assert_eq!(text(&mut browser).await["seq"], 0);
    browser
        .send(Message::Text(r#"{"type":"ping"}"#.into()))
        .await
        .unwrap();
    assert_eq!(text(&mut browser).await, json!({"type":"pong"}));

    let raw = b"binary\n\0\xff";
    let blob = object("blob", raw);
    let tree = pdf_tree(&blob);
    let first = commit(&tree, None, "A");
    let combined = format!("{path}/commit");
    let head = format!("{path}/head");
    let initial = json!({"expect":null,"commit":first.sha});
    let retry = push(&first, None, &[&first, &tree]);
    let failed = json_reply(a.request(Method::POST, &combined).body(retry.clone()), 409).await;
    assert_eq!(failed["error"]["code"], "missing_objects");
    assert_eq!(failed["error"]["missing"], json!([blob.sha]));
    assert_eq!(a.get(&head).await, json!({"commit":null,"seq":0}));
    assert_eq!(a.get(&format!("{path}/log")).await["commits"], json!([]));
    let history = format!("{path}/history");
    let file = json!({"path":"demo.pdf"});
    assert_eq!(
        a.post(&history, file.clone(), 200).await["versions"],
        json!([])
    );
    let staged = a.get("me").await["usage"].clone();
    assert_eq!(staged["current"], 0);
    assert_eq!(staged["pending"], first.size + tree.size);
    assert_eq!(staged["history"], staged["pending"]);
    let blob_path = format!("objects/{}", blob.sha);
    let put = || {
        a.request(Method::PUT, &blob_path)
            .header("Quiet-Object", "blob")
    };
    json_reply(put().body("wrong"), 400).await;
    json_reply(put().body(raw.as_slice()), 200).await;
    let usage = a.get("me").await["usage"].clone();
    assert_eq!(usage["current"], 0);
    assert_eq!(usage["pending"], first.size + tree.size + blob.size);
    json_reply(put().body(raw.as_slice()), 200).await;
    assert_eq!(a.get("me").await["usage"], usage);
    let got = response(b.request(Method::GET, &blob_path), 200).await;
    assert_eq!(got.headers()["quiet-object"], "blob");
    assert_eq!(&got.bytes().await.unwrap()[..], raw);
    json_reply(other.request(Method::GET, &blob_path), 404).await;
    assert_eq!(
        other
            .post("objects/missing", json!({"shas":[blob.sha]}), 200)
            .await["missing"],
        json!([blob.sha])
    );
    let published = a.post(&head, initial, 200).await;
    assert_eq!(published, json!({"seq":1,"commit":first.sha}));
    let Message::Binary(data) = recv(&mut native).await else {
        panic!("expected incremental push")
    };
    let (header, frames) = decode(&data);
    let change = json!({"path":"demo.pdf","before":null,"sha":blob.sha,"size":raw.len()});
    assert_eq!(
        header,
        json!({"head":published,"from":null,"to":first.sha,"changes":[change]})
    );
    assert_eq!(
        frames,
        [&first.frame[..], &tree.frame, &blob.frame].concat()
    );
    assert_eq!(
        text(&mut browser).await,
        json!({"type":"head","seq":1,"commit":first.sha})
    );
    // A second socket for B must not change the device count. A must not receive its own head.
    source.send(Message::Ping(vec![1].into())).await.unwrap();
    assert_eq!(recv(&mut source).await, Message::Pong(vec![1].into()));
    // Disconnect both devices so neither can learn the next HEAD from a notification.
    drop((browser, native, source));

    let current = a.get("me").await["usage"].clone();
    assert_eq!(current["pending"], 0);
    assert_eq!(current["current"], usage["pending"]);
    let replay = json_reply(a.request(Method::POST, &combined).body(retry), 409).await;
    assert_eq!(replay["error"]["head"], published);
    assert_eq!(a.get("me").await["usage"], current);
    let empty = object("tree", b"[]");
    let bad = commit(&empty, None, "A");
    let invalid = json_reply(
        a.request(Method::POST, &combined)
            .body(push(&bad, Some(&first.sha), &[&empty, &bad])),
        400,
    )
    .await;
    assert_eq!(invalid["error"]["code"], "bad_object");

    let revision = |name: &str| {
        let blob = object("blob", name.as_bytes());
        let tree = pdf_tree(&blob);
        [commit(&tree, Some(&first.sha), name), tree, blob]
    };
    let left = revision("A");
    let right = revision("B");
    let all: Vec<u8> = left
        .iter()
        .chain(&right)
        .flat_map(|o| &o.frame)
        .copied()
        .collect();
    json_reply(
        a.request(Method::POST, "objects/upload")
            .header("quiet-object", "blob")
            .body(all),
        200,
    )
    .await;
    let advance = |d: &Device, c: &Object| {
        d.request(Method::POST, &combined)
            .body(push(c, Some(&first.sha), &[]))
            .send()
    };
    let (left_result, right_result) = tokio::join!(advance(&a, &left[0]), advance(&b, &right[0]));
    let (won, lost, winner, loser, offline) = match (left_result.unwrap(), right_result.unwrap()) {
        (x, y) if x.status() == 200 => (x, y, &left, &right, &b),
        (x, y) => (y, x, &right, &left, &a),
    };
    assert_eq!(won.status(), 200);
    assert_eq!(lost.status(), 409);
    let new = won.json::<Value>().await.unwrap();
    let conflict = lost.json::<Value>().await.unwrap();
    let [tip, root, content] = winner;
    assert_eq!(new, json!({"seq":2,"commit":tip.sha}));
    assert_eq!(conflict["error"]["code"], "head_moved");
    assert_eq!(conflict["error"]["head"], new);
    assert_eq!(offline.get(&head).await, new);
    assert_eq!(offline.get(&path).await["files"], 1);
    let versions = offline.post(&history, file, 200).await;
    assert_eq!(versions["versions"][0]["commit"], tip.sha);
    assert_eq!(versions["versions"][0]["sha"], content.sha);
    assert_eq!(versions["versions"][1]["sha"], blob.sha);
    let billed = offline.get("me").await["usage"].clone();
    let pending = bad.size + empty.size + loser.iter().map(|o| o.size).sum::<usize>();
    assert_eq!(billed["current"], tip.size + root.size + content.size);
    assert_eq!(billed["pending"], pending);
    assert_eq!(
        billed["history"],
        first.size + tree.size + blob.size + pending
    );
    let retained = server.db.read(async |conn| {
        sql::query("SELECT (SELECT COUNT(*) FROM library_commits WHERE user_id = 'writer'),
                           (SELECT COUNT(*) FROM file_versions WHERE user_id = 'writer'),
                           (SELECT COUNT(*) FROM objects WHERE user_id = 'writer' AND active_heads > 0)")
            .exec(conn).await
    }).await.unwrap();
    assert_eq!(retained[0], (2_i64, 2_i64, 3_i64));
    data::collect_shared(&server, offline, &first, tip, &billed).await;
    let old_blob = response(offline.request(Method::GET, &blob_path), 200).await;
    assert_eq!(&old_blob.bytes().await.unwrap()[..], raw);
    let changes = format!("{path}/changes");
    let pull = async |body: Value| {
        let req = offline.request(Method::POST, &changes).json(&body);
        response(req, 200).await.bytes().await.unwrap()
    };
    let reply = pull(json!({"from":null,"to":first.sha,"budget":0})).await;
    let (header, frames) = decode(&reply);
    assert_eq!(
        header,
        json!({"head":new,"to":first.sha,"changes":[change]})
    );
    assert_eq!(frames, [&first.frame[..], &tree.frame].concat());
    let reply = pull(json!({"from":first.sha})).await;
    let (header, frames) = decode(&reply);
    let edit = json!({"path":"demo.pdf","before":blob.sha,"sha":content.sha,"size":content.size});
    assert_eq!(header, json!({"head":new,"to":tip.sha,"changes":[edit]}));
    assert_eq!(
        frames,
        [&tip.frame[..], &root.frame, &content.frame].concat()
    );
    let reply = pull(json!({"from":first.sha,"to":null})).await;
    let deletion = json!({"path":"demo.pdf","before":blob.sha,"sha":null,"size":0});
    assert_eq!(
        decode(&reply).0,
        json!({"head":new,"to":null,"changes":[deletion]})
    );
    for (input, expected) in [
        (json!({"from":new["commit"]}), json!([])),
        (json!({"from":"0".repeat(40)}), Value::Null),
    ] {
        let reply = pull(input).await;
        assert_eq!(decode(&reply).0["changes"], expected);
    }

    let separate = other
        .post("libraries", json!({"name":"Notes","format":6}), 201)
        .await;
    let other_path = format!("libraries/{}", separate["id"].as_str().unwrap());
    let mut independent = other.open(&other_path, true).await;
    assert_eq!(text(&mut independent).await["seq"], 0);
    check_sessions(&server, &path, &key, &a, &b, &tip.sha).await;
    data::exercise(&server).await;
    independent
        .send(Message::Text(r#"{"type":"ping"}"#.into()))
        .await
        .unwrap();
    assert_eq!(text(&mut independent).await, json!({"type":"pong"}));
    drop(server);
    let Message::Close(Some(close)) = recv(&mut independent).await else {
        panic!("expected shutdown")
    };
    assert_eq!(u16::from(close.code), 1001);
}

async fn check_sessions(server: &Server, path: &str, key: &str, a: &Device, b: &Device, tip: &str) {
    let latest = json!({"type":"head","seq":2,"commit":tip});
    let mut reconnected = b.open(path, true).await;
    assert_eq!(text(&mut reconnected).await, latest);
    json_reply(b.request(Method::POST, "auth/logout"), 200).await;
    unauthorized(&mut reconnected).await;
    refused(b.handshake(path, false), 401).await;
    let expiring = server.pair(key, "short-lived").await;
    server.db.write(Some("writer"),async |tx| {
        sql::statement("UPDATE sessions SET expires_at = last_seen_at + 1500 WHERE device_id = 'short-lived'").exec(tx).await
    }).await.unwrap();
    let mut socket = expiring.open(path, true).await;
    assert_eq!(text(&mut socket).await, latest);
    unauthorized(&mut socket).await;
    let mut connected = a.open(path, true).await;
    assert_eq!(text(&mut connected).await, latest);
    server.auth.set_enabled("writer", false).await.unwrap();
    unauthorized(&mut connected).await;
}

#[tokio::test]
async fn full_size_frame_fits_and_only_content_counts_toward_limits() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("config.toml");
    fs::write(&file, "server.public_url = 'http://localhost'\ndata.default_quota = '32MiB'\nlimits.max_upload_per_hour = '32MiB'").unwrap();
    let server = Server::start(Config::load(file).unwrap()).await;
    let device = server.pair(&server.account("owner").await, "desktop").await;
    let full = object("blob", &vec![0; 32 << 20]);
    assert_eq!(full.frame.len(), 33_554_487);
    json_reply(
        device
            .request(Method::POST, "objects/upload")
            .body(full.frame),
        200,
    )
    .await;
    assert_eq!(device.get("me").await["usage"]["pending"], 32 << 20);
    let batch = response(
        device
            .request(Method::POST, "objects/batch")
            .json(&json!({"shas":[full.sha]})),
        200,
    )
    .await;
    let wire = batch.bytes().await.unwrap();
    let prefix = format!("{} blob 33554432\n", full.sha);
    assert_eq!(wire.len(), 33_554_487);
    assert!(wire.starts_with(prefix.as_bytes()));
    assert!(wire[prefix.len()..].iter().all(|&b| b == 0));

    let extra = object("blob", b"x");
    let upload = || {
        device
            .request(Method::POST, "objects/upload")
            .body(extra.frame.clone())
    };
    assert_eq!(
        json_reply(upload(), 413).await["error"]["code"],
        "quota_exceeded"
    );
    server
        .db
        .write(Some("owner"), async |tx| {
            sql::statement("UPDATE users SET quota_mode = 'unlimited' WHERE user_id = 'owner'")
                .exec(tx)
                .await
        })
        .await
        .unwrap();
    let limited = response(upload(), 429).await;
    let retry: u64 = limited.headers()["retry-after"]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!((1..=3600).contains(&retry));
    let body = limited.json::<Value>().await.unwrap();
    assert_eq!(body["error"]["code"], "rate_limited");
    assert_eq!(body["error"]["retry_after"], retry);
}

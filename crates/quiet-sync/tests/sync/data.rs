//! Follow a shared blob from publication to the last physical deletion.

use super::*;
use std::time::Duration;
use tokio::time::{sleep, timeout};

async fn expire_protection(s: &Server, owner: &str) {
    s.db.write(Some(owner), async |tx| {
        sql::statement("UPDATE objects SET protect_until = 0 WHERE user_id = $1")
            .bind(owner)
            .exec(tx)
            .await
    })
    .await
    .unwrap();
}

pub(super) async fn collect_shared(
    s: &Server,
    device: &Device,
    first: &Object,
    tip: &Object,
    billed: &Value,
) {
    let id = "writer";
    let mirror = device
        .post("libraries", json!({"name":"Mirror","format":6}), 201)
        .await;
    let path = format!("libraries/{}", mirror["id"].as_str().unwrap());
    let head = format!("{path}/head");
    device
        .post(&head, json!({"expect":null,"commit":first.sha}), 200)
        .await;
    device
        .post(&head, json!({"expect":first.sha,"commit":tip.sha}), 200)
        .await;
    assert_eq!(device.get("me").await["usage"], *billed);
    json_reply(device.request(Method::DELETE, &path), 200).await;
    let purged = device.post(&format!("{path}/purge"), json!({}), 200).await;
    assert_eq!(purged["usage"], *billed);

    // The invalid commit and tree plus the losing commit, tree and blob are the only collectible objects.
    expire_protection(s, id).await;
    let fresh = object("blob", b"next upload");
    let upload = device
        .request(Method::POST, "objects/upload")
        .body(fresh.frame);
    let (left, right, _) = tokio::join!(
        s.sync.collect(Some(id), false),
        s.sync.collect(Some(id), false),
        json_reply(upload, 200)
    );
    let mut reports = [left.unwrap(), right.unwrap()];
    reports.sort_by_key(|r| r["objects"].as_u64().unwrap());
    assert_eq!(reports[0]["objects"], 0);
    assert_eq!(reports[0]["bytes"], 0);
    assert_eq!(reports[1]["objects"], 5);
    assert_eq!(reports[1]["bytes"], billed["pending"]);
    assert_eq!(s.sync.collect(Some(id), true).await.unwrap()["objects"], 0);
    let after = device.get("me").await["usage"].clone();
    assert_eq!(after["current"], billed["current"]);
    assert_eq!(after["pending"], fresh.size);
    assert_eq!(
        after["history"],
        billed["history"].as_u64().unwrap() - billed["pending"].as_u64().unwrap()
            + fresh.size as u64
    );
    let read = device.request(Method::GET, &format!("objects/{}", fresh.sha));
    assert_eq!(
        &response(read, 200).await.bytes().await.unwrap()[..],
        b"next upload"
    );
}

pub(super) async fn exercise(s: &Server) {
    let id = "lifecycle";
    let device = s.pair(&s.account(id).await, "Laptop").await;
    json_reply(
        device
            .request(Method::DELETE, "me")
            .json(&json!({"confirm":true})),
        403,
    )
    .await;
    let quota = |value| s.auth.quota(id, Some(value));
    let pending = object("blob", b"unused");
    let upload = || {
        device
            .request(Method::POST, "objects/upload")
            .body(pending.frame.clone())
    };
    quota("0B").await.unwrap();
    assert_eq!(
        json_reply(upload(), 413).await["error"]["code"],
        "quota_exceeded"
    );
    quota("unlimited").await.unwrap();
    quota("inherit").await.unwrap();
    quota("1GiB").await.unwrap();
    json_reply(upload(), 200).await;
    let protected = device.post("me/space/pending/clear", json!({}), 200).await;
    assert_eq!(protected["usage"]["pending"], 6);
    assert_eq!(protected["usage"]["quota"], 1 << 30);
    expire_protection(s, id).await;
    for _ in 0..2 {
        assert_eq!(
            s.sync.collect(Some(id), true).await.unwrap(),
            json!({"objects":1,"bytes":6,"dry_run":true})
        );
    }
    assert_eq!(
        device.post("me/space/pending/clear", json!({}), 200).await["usage"]["pending"],
        0
    );
    let created = device
        .post("libraries", json!({"name":"Test","format":6}), 201)
        .await;
    let path = format!("libraries/{}", created["id"].as_str().unwrap());
    let blob = object("blob", b"same");
    let tree = object(
        "tree",
        &serde_json::to_vec(&json!([
            {"name":"a.md","kind":"file","sha":blob.sha,"size":4},
            {"name":"b.md","kind":"file","sha":blob.sha,"size":4}
        ]))
        .unwrap(),
    );
    let first = commit(&tree, None, "Laptop");
    let publish = || device.request(Method::POST, &format!("{path}/commit"));
    json_reply(
        publish().body(push(&first, None, &[&blob, &tree, &first])),
        200,
    )
    .await;
    let space = device.get("me/space").await;
    assert_eq!(space["usage"], device.get("me").await["usage"]);
    let library = &space["libraries"][0];
    assert_eq!(library["current"], json!({"files":2,"bytes":8}));
    assert_eq!(
        library["duplicates"],
        json!({"groups":1,"files":2,"bytes":4})
    );
    let copies = device
        .get(&format!(
            "{path}/space/files?view=duplicates&offset=1&limit=1"
        ))
        .await;
    assert_eq!(copies["total"], 2);
    assert_eq!(copies["items"][0]["path"], "b.md");
    assert_eq!(copies["items"][0]["group"], blob.sha);
    let empty = object("tree", b"[]");
    let second = commit(&empty, Some(&first.sha), "Laptop");
    let advance = || publish().body(push(&second, Some(&first.sha), &[&empty, &second]));
    let limited = quota("0B").await.unwrap();
    assert_eq!(
        json_reply(advance(), 413).await["error"]["code"],
        "quota_exceeded"
    );
    assert_eq!(s.auth.quota(id, None).await.unwrap(), limited);
    assert_eq!(
        device.get(&format!("{path}/head")).await,
        json!({"seq":1,"commit":first.sha})
    );
    let read = device.request(Method::GET, &format!("objects/{}", blob.sha));
    assert_eq!(
        &response(read, 200).await.bytes().await.unwrap()[..],
        b"same"
    );
    quota("1GiB").await.unwrap();
    json_reply(advance(), 200).await;
    assert_eq!(
        device.get(&format!("{path}/log?before=2")).await["commits"][0]["commit"],
        first.sha
    );
    let versions = device
        .post(&format!("{path}/history"), json!({"path":"a.md"}), 200)
        .await;
    assert!(versions["versions"][0]["sha"].is_null());
    assert_eq!(versions["versions"][1]["sha"], blob.sha);
    let old = device
        .get(&format!("{path}/space/files?view=history"))
        .await;
    assert_eq!(old["items"][0]["deleted"], true);
    assert_eq!(
        device.get("me/space").await["libraries"][0]["history"]["bytes"],
        4
    );
    let restored = device
        .post(&format!("{path}/restore"), json!({"commit":first.sha}), 200)
        .await;
    assert_eq!(restored["seq"], 3);
    let clear = format!("{path}/history/clear");
    device.post(&clear, json!({"paths":["a.md"]}), 400).await;
    let job = device.post("me/export", json!({"history":true}), 202).await;
    let status = format!("me/export/{}", job["id"].as_str().unwrap());
    device.post(&clear, json!({}), 200).await;
    assert_eq!(
        device.get(&format!("{path}/log")).await["commits"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let mut live = device.open(&path, true).await;
    assert_eq!(text(&mut live).await["seq"], 3);
    let remove = || device.request(Method::DELETE, &path);
    json_reply(remove(), 200).await;
    let trash = device.get("me/space").await;
    assert_eq!(trash["deleted"][0]["id"], created["id"]);
    assert_eq!(trash["usage"]["current"], 0);
    json_reply(device.request(Method::GET, &path), 404).await;
    device
        .post(&format!("{path}/undelete"), json!({}), 200)
        .await;
    assert_eq!(text(&mut live).await["seq"], 3);
    assert!(
        device.get("me/space").await["usage"]["current"]
            .as_i64()
            .unwrap()
            > 0
    );
    json_reply(remove(), 200).await;
    device.post(&format!("{path}/purge"), json!({}), 200).await;
    let Message::Close(Some(frame)) = recv(&mut live).await else {
        panic!("expected close")
    };
    assert_eq!(u16::from(frame.code), 4410);
    timeout(Duration::from_secs(20), async {
        loop {
            let result = device.get(&status).await;
            if result["status"] != "running" {
                assert_eq!(result["status"], "ready");
                assert!(result["files"].as_i64().unwrap() >= 2);
                assert!(result["url"].is_string());
                break;
            }
            sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .unwrap();

    let before = s.auth.quota(id, None).await.unwrap();
    assert_eq!(s.sync.delete_user(id).await.unwrap()["state"], "deleting");
    json_reply(device.request(Method::GET, "me"), 401).await;
    assert!(s.auth.set_enabled(id, true).await.is_err());
    expire_protection(s, id).await;
    let freed = s.sync.collect(Some(id), false).await.unwrap();
    assert_eq!(freed["bytes"], before["used_bytes"]);
    assert!(s.auth.quota(id, None).await.is_err());
    self_service(s, true).await;
}

#[tokio::test]
async fn self_service_can_be_disabled_independently_of_operator_deletion() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    fs::write(
        &path,
        "server.public_url = 'http://localhost'\ndata.allow_account_deletion = false",
    )
    .unwrap();
    self_service(&Server::start(Config::load(path).unwrap()).await, false).await;
}

async fn self_service(s: &Server, allowed: bool) {
    let password = "local testing account";
    let id = s
        .auth
        .create_account(Some("Removable"), Some(password), None)
        .await
        .unwrap();
    let login = response(
        s.web(Method::POST, "auth/login")
            .json(&json!({"username":"Removable","password":password})),
        200,
    )
    .await;
    let cookie = login.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap();
    let remove = || {
        s.web(Method::DELETE, "account")
            .header("cookie", cookie)
            .json(&json!({"confirm":true}))
    };
    let profile = || s.web(Method::GET, "account").header("cookie", cookie);
    assert_eq!(
        json_reply(profile(), 200).await["allow_account_deletion"],
        allowed
    );
    json_reply(remove(), 403).await;
    json_reply(
        s.web(Method::POST, "auth/reauth")
            .header("cookie", cookie)
            .json(&json!({"operation":"delete_account","password":password})),
        200,
    )
    .await;
    for input in [json!({"confirm":false}), json!([true])] {
        json_reply(
            s.web(Method::DELETE, "account")
                .header("cookie", cookie)
                .json(&input),
            400,
        )
        .await;
    }
    if !allowed {
        json_reply(remove(), 403).await;
        json_reply(profile(), 200).await;
        assert_eq!(s.sync.delete_user(&id).await.unwrap()["state"], "deleted");
        return;
    }
    json_reply(remove(), 202).await;
    json_reply(profile(), 401).await;
    timeout(Duration::from_secs(5), async {
        while s.auth.quota(&id, None).await.is_ok() {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
}

use std::io::{Cursor, Read};

use axum::{
    body::{Body, to_bytes},
    http::{Request as Http, header},
    response::Response,
};
use tokio::sync::watch;
use tower::ServiceExt;

use super::*;
use crate::{
    auth::{AuthService, Principal},
    config::Config,
    db::{
        Database,
        models::{LibraryCommit, Session, User},
    },
    storage::{ObjectStore, StorageError},
    sync::{
        model::{self, Frame, Kind},
        objects,
    },
};

async fn setup(limit: &str) -> (tempfile::TempDir, watch::Sender<()>, SyncService) {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("config.toml");
    std::fs::write(
        &file,
        format!("server.public_url='http://localhost'\ndata.max_export_size='{limit}'"),
    )
    .unwrap();
    let config = Config::load(file).unwrap();
    let db = Database::open(&config.database).await.unwrap();
    db.migrate().await.unwrap();
    let store = ObjectStore::open(&config.storage).await.unwrap();
    let (stop, rx) = watch::channel(());
    let s = SyncService::new(AuthService::new(db, Arc::new(config)), store, rx);
    (dir, stop, s)
}

async fn account(s: &SyncService, id: &str) -> (String, Principal) {
    let raw = token("qw_");
    s.db.write(None, async |tx| {
        create!(User { user_id: id }).exec(tx).await?;
        create!(Session {
            session_id: id,
            user_id: id,
            scope: "web",
            token_digest: digest("web", &raw),
            created_at: now(),
            last_seen_at: now(),
            expires_at: now() + 3600000,
        })
        .exec(tx)
        .await?;
        Ok(())
    })
    .await
    .unwrap();
    (
        format!("quiet_session={raw}"),
        s.auth.authenticate(&raw, "web").await.unwrap(),
    )
}

async fn seed(s: &SyncService, p: &Principal) -> Result<()> {
    let frame = |kind, body: String| Frame {
        kind,
        sha: model::hash(kind, body.as_bytes()),
        body: body.into(),
    };
    let mut parent = None;
    for seq in 1..=2_i64 {
        let blob = frame(Kind::Blob, format!("revision {seq}"));
        let tree = frame(
            Kind::Tree,
            json!([{"kind":"file","name":"notes.md","size":blob.body.len(),"sha":blob.sha}])
                .to_string(),
        );
        let commit = frame(
            Kind::Commit,
            json!({
                "v":1,"tree":tree.sha,"parent":parent,"time":0,"device":"d","device_name":"d",
                "enc":"none","format":6,"message":"","app":"0.2.16"
            })
            .to_string(),
        );
        let sha = commit.sha.clone();
        objects::upload(s, p, vec![blob, tree, commit]).await?;
        s.db.write(Some("alice"),async |tx| {
            if seq==1 {
                sql::statement("INSERT INTO libraries (user_id,library_id,name) VALUES ('alice','a','Notes'),('alice','b','notes'),('alice','c','../Test')").exec(tx).await?;
            }
            sql::statement("UPDATE libraries SET head_sha=$1,head_seq=$2 WHERE library_id='a'").bind(&sha).bind(seq).exec(tx).await?;
            create!(LibraryCommit {
                user_id:"alice",library_id:"a",seq:seq,commit_sha:&sha,parent_sha:parent.clone(),
                authored_at:0,committed_at:0,device_name:"",message:"",
            }).exec(tx).await?;
            Ok(())
        }).await?;
        parent = Some(sha);
    }
    Ok(())
}

async fn request(s: &SyncService, path: &str, cookie: &str, csrf: Option<&str>) -> Response {
    let req = if let Some(csrf) = csrf {
        Http::post(path)
            .header(header::ORIGIN, "http://localhost")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(header::COOKIE, cookie)
            .body(Body::from(format!("csrf={csrf}")))
    } else {
        Http::get(path)
            .header(header::COOKIE, cookie)
            .body(Body::empty())
    };
    s.routes().oneshot(req.unwrap()).await.unwrap()
}

async fn job(s: &SyncService, id: &str) -> Export {
    s.db.read(async |conn| Export::filter_by_export_id(id).get(conn).await)
        .await
        .unwrap()
}

async fn launch(s: &SyncService, p: &Principal) -> Result<String> {
    let (_, Json(value)) = start(
        State(s.clone()),
        Device(p.clone()),
        Payload(r#"{"history":true}"#.into()),
    )
    .await?;
    assert_eq!(value["bytes"], 0);
    Ok(value["id"].as_str().unwrap().to_owned())
}

#[tokio::test]
async fn interrupted_export_keeps_its_roots_and_download_is_confirmed_once() -> Result<()> {
    let (_dir, _stop, s) = setup("10MiB").await;
    let (session, p) = account(&s, "alice").await;
    let (other, _) = account(&s, "bob").await;
    seed(&s, &p).await?;
    let id = launch(&s, &p).await?;
    assert_eq!(launch(&s, &p).await?, id);
    let previous = ObjectKey::archive("alice", &id)?;
    s.store.write(&previous, b"partial".to_vec()).await?;
    s.db.write(Some("alice"), async |tx| {
        sql::statement("UPDATE exports SET archive_key=$1 WHERE export_id=$2")
            .bind(previous.as_str())
            .bind(&id)
            .exec(tx)
            .await?;
        sql::statement("DELETE FROM library_commits WHERE user_id='alice'")
            .exec(tx)
            .await?;
        sql::statement(
            "UPDATE libraries SET name='renamed', deleted_at=1, purge_at=2 WHERE user_id='alice'",
        )
        .exec(tx)
        .await?;
        Ok(())
    })
    .await?;
    worker::scan(&s).await?;
    let row = job(&s, &id).await;
    assert!(ready(&row), "{}", row.state);
    assert_eq!(row.files, Some(3));
    assert_eq!(s.store.read(&previous).await, Err(StorageError::NotFound));
    let key = archive_key(&row)?;
    let link = async || {
        let Json(v) = detail(State(s.clone()), Device(p.clone()), Path(id.clone()))
            .await
            .unwrap();
        v["url"]
            .as_str()
            .unwrap()
            .strip_prefix("http://localhost")
            .unwrap()
            .to_owned()
    };
    let stale = link().await;
    let fresh = link().await;
    assert_eq!(request(&s, &stale, "", None).await.status(), 404);
    let open = request(&s, &fresh, "", None).await;
    assert_eq!(open.status(), 303);
    assert_eq!(open.headers()[header::REFERRER_POLICY], "no-referrer");
    let url = "/exports/download";
    assert_eq!(open.headers()[header::LOCATION], url);
    let ticket = open.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap();
    let login = request(&s, url, ticket, None).await;
    assert_eq!(login.status(), 303);
    assert_eq!(login.headers()[header::LOCATION], "/?download=1");
    assert_eq!(
        request(&s, url, &format!("{other}; {ticket}"), None)
            .await
            .status(),
        404
    );
    let cookies = format!("{session}; {ticket}; quiet_language=zh");
    let page = request(&s, url, &cookies, None).await;
    assert_eq!(page.headers()[header::REFERRER_POLICY], "same-origin");
    assert_eq!(page.headers()[header::CACHE_CONTROL], "no-store");
    let html = String::from_utf8(to_bytes(page.into_body(), 4096).await.unwrap().to_vec()).unwrap();
    assert!(html.contains("下载 ZIP"));
    assert!(!html.contains(&fresh));
    let csrf = html
        .split_once("value=\"")
        .unwrap()
        .1
        .split('"')
        .next()
        .unwrap();
    let wrong_origin = Http::post(url)
        .header(header::ORIGIN, "null")
        .header(header::COOKIE, &cookies)
        .body(Body::from(format!("csrf={csrf}")))
        .unwrap();
    assert_eq!(
        s.routes().oneshot(wrong_origin).await.unwrap().status(),
        403
    );
    assert_eq!(
        request(&s, url, &cookies, Some("wrong")).await.status(),
        403
    );
    let (mut a, mut b) = tokio::join!(
        request(&s, url, &cookies, Some(csrf)),
        request(&s, url, &cookies, Some(csrf))
    );
    if b.status() == 200 {
        std::mem::swap(&mut a, &mut b)
    }
    assert_eq!((a.status().as_u16(), b.status().as_u16()), (200, 404));

    // Expiration blocks new requests immediately, but physical cleanup waits for the current response.
    s.db.write(Some("alice"), async |tx| {
        sql::statement("UPDATE exports SET ready_at=1, expires_at=2 WHERE export_id=$1")
            .bind(&id)
            .exec(tx)
            .await
    })
    .await?;
    worker::scan(&s).await?;
    assert_eq!(job(&s, &id).await.state, "expired");
    assert!(job(&s, &id).await.archive_key.is_some());
    let bytes = to_bytes(a.into_body(), 1 << 20).await.unwrap();
    let mut zip = zip::ZipArchive::new(Cursor::new(bytes)).unwrap();
    assert!(zip.by_name("notes (2)/").is_ok());
    let mut text = String::new();
    zip.by_name("Notes/notes.md")
        .unwrap()
        .read_to_string(&mut text)
        .unwrap();
    assert_eq!(text, "revision 2");
    assert_eq!(
        zip.file_names()
            .map(|n| n.unwrap())
            .filter(|name| name.starts_with("Notes (history)/"))
            .count(),
        2
    );
    assert!(
        zip.file_names()
            .map(|n| n.unwrap())
            .all(|name| !name.contains("../"))
    );
    worker::scan(&s).await?;
    assert!(job(&s, &id).await.archive_key.is_none());
    assert_eq!(s.store.read(&key).await, Err(StorageError::NotFound));
    Ok(())
}

#[tokio::test]
async fn oversized_archives_fail_without_a_download() -> Result<()> {
    let (_dir, _stop, s) = setup("1B").await;
    let (_, p) = account(&s, "alice").await;
    let id = launch(&s, &p).await?;
    worker::scan(&s).await?;
    let row = job(&s, &id).await;
    assert_eq!(row.state, "failed");
    assert!(row.archive_key.is_none() && row.download_digest.is_none());
    Ok(())
}

use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
    response::Response,
};
use tower::ServiceExt;

use super::*;
use crate::{
    auth::{self, AuthService},
    config::Provisioning,
    db::Database,
};

async fn service(config: Config, flows: Flows) -> AuthService {
    let db = Database::open(&config.database).await.unwrap();
    db.migrate().await.unwrap();
    let mut service = AuthService::new(db, Arc::new(config));
    service.flows = Arc::new(flows);
    service
}

async fn request(app: &Router, path: &str, cookies: &str, body: Option<Value>) -> Response {
    let mut builder = Request::builder().uri(path);
    if !cookies.is_empty() {
        builder = builder.header(header::COOKIE, cookies);
    }
    let request = match body {
        Some(json) => builder
            .method("POST")
            .header(header::ORIGIN, "https://sync.example")
            .header("x-quiet-sync", "1")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json.to_string())),
        None => builder.body(Body::empty()),
    };
    let response = app.clone().oneshot(request.unwrap()).await.unwrap();
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    assert_eq!(response.headers()[header::REFERRER_POLICY], "no-referrer");
    response
}

async fn json_body(response: Response) -> Value {
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 65_536).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

fn cookie(response: &Response, prefix: &str) -> String {
    let cookie = response
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .map(|value| value.to_str().unwrap())
        .find(|s| s.starts_with(prefix))
        .unwrap();
    assert!(
        cookie.contains("HttpOnly") && cookie.contains("Secure") && cookie.contains("SameSite=Lax")
    );
    cookie.split(';').next().unwrap().to_owned()
}

async fn begin(
    app: &Router,
    grant: &Mutex<Grant>,
    session: &str,
    action: Value,
) -> (String, String) {
    let response = request(app, "/api/auth/start/oauth", session, Some(action)).await;
    let browser = cookie(&response, "__Host-quiet_flow=");
    let body = json_body(response).await;
    let url = Url::parse(body["url"].as_str().unwrap()).unwrap();
    let params: Params = url.query_pairs().into_owned().collect();
    let callback = Url::parse(&params["redirect_uri"]).unwrap();
    assert_eq!(
        callback.as_str(),
        "https://sync.example/auth/callback/oauth"
    );
    let path = format!(
        "{}?code=test-code&state={}",
        callback.path(),
        params["state"]
    );
    grant.lock().unwrap().params = params;
    (path, browser)
}

#[tokio::test]
async fn callback_issues_one_session_and_reauth_approves_one_pairing() {
    let mut idp = Idp::start(CoreJsonWebKeySet::new(vec![])).await;
    idp.config.auth.password.enabled = false;
    idp.config.auth.providers[1].provisioning = Provisioning::BindOnly;
    let service = service(idp.config, idp.flows).await;
    let app = auth::routes(service.clone());
    idp.grant.lock().unwrap().userinfo = json!({"accounts":[{"id":"007"}]});
    let (callback, browser) = begin(&app, &idp.grant, "", json!({"action":"login"})).await;
    let denied = request(&app, &callback, &browser, None).await;
    assert_eq!(denied.headers()[header::LOCATION], "/auth/failed");
    assert!(!denied.headers().contains_key(header::SET_COOKIE));
    assert_eq!(service.list_accounts().await.unwrap(), json!([]));

    let owner = service.create_account(None, None, None).await.unwrap();
    let identity = Identity {
        provider: "oauth".into(),
        subject: "007".into(),
    };
    service.prebind(&owner, &identity).await.unwrap();
    let (callback, browser) = begin(&app, &idp.grant, "", json!({"action":"login"})).await;
    let login = request(&app, &callback, &browser, None).await;
    assert_eq!(login.status(), StatusCode::SEE_OTHER);
    assert_eq!(login.headers()[header::LOCATION], "/auth/complete");
    let session = cookie(&login, "__Host-quiet_session=");

    let replay = request(&app, &callback, &browser, None).await;
    assert_eq!(replay.status(), StatusCode::SEE_OTHER);
    assert_eq!(replay.headers()[header::LOCATION], "/auth/failed");
    let account = json_body(request(&app, "/api/account", &session, None).await).await;
    assert_eq!(account["id"], owner);
    assert_eq!(
        account["identities"],
        json!([{"provider":"oauth","subject":"007"}])
    );

    let (callback, browser) = begin(
        &app,
        &idp.grant,
        &session,
        json!({"action":"reauth","operation":"pair"}),
    )
    .await;
    let cookies = format!("{session}; {browser}");
    let proof = request(&app, &callback, &cookies, None).await;
    assert_eq!(proof.status(), StatusCode::SEE_OTHER);
    assert_eq!(proof.headers()[header::LOCATION], "/auth/complete");
    let pair = request(&app, "/api/pair", &session, Some(json!({}))).await;
    assert_eq!(pair.status(), StatusCode::OK);
    let reuse = request(&app, "/api/pair", &session, Some(json!({}))).await;
    assert_eq!(reuse.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn shared_email_does_not_link_local_or_external_accounts() {
    let idp = Idp::start(CoreJsonWebKeySet::new(vec![])).await;
    let service = service(idp.config, idp.flows).await;
    let shared = "shared@example.org";
    let local = service
        .create_account(Some("local"), Some("password"), Some(shared))
        .await
        .unwrap();
    let app = auth::routes(service.clone());
    let login = async |subject: &str, email: &str| {
        idp.grant.lock().unwrap().userinfo =
            json!({"accounts":[{"id":subject,"email":email}],"email":email});
        let (path, browser) = begin(&app, &idp.grant, "", json!({"action":"login"})).await;
        let response = request(&app, &path, &browser, None).await;
        assert_eq!(response.headers()[header::LOCATION], "/auth/complete");
        let session = cookie(&response, "__Host-quiet_session=");
        let account = json_body(request(&app, "/api/account", &session, None).await).await;
        assert_eq!(
            account["identities"],
            json!([{"provider":"oauth","subject":subject}])
        );
        account["id"].as_str().unwrap().to_owned()
    };
    let alice = login("alice", shared).await;
    let bob = login("bob", shared).await;
    assert_ne!(alice, local);
    assert_ne!(bob, local);
    assert_ne!(alice, bob);
    assert_eq!(login("alice", "new@example.org").await, alice);
    assert_eq!(login("bob", shared).await, bob);
    let accounts = service.list_accounts().await.unwrap();
    assert_eq!(accounts.as_array().unwrap().len(), 3);
}

#[tokio::test]
async fn binding_requires_the_original_live_browser_session_on_return() {
    let idp = Idp::start(CoreJsonWebKeySet::new(vec![])).await;
    let app = auth::routes(service(idp.config, idp.flows).await);
    let login = async |subject: &str| {
        idp.grant.lock().unwrap().userinfo = json!({"accounts":[{"id":subject}]});
        let (path, browser) = begin(&app, &idp.grant, "", json!({"action":"login"})).await;
        cookie(
            &request(&app, &path, &browser, None).await,
            "__Host-quiet_session=",
        )
    };
    let alice = login("alice").await;
    let bob = login("bob").await;
    for logout in [false, true] {
        idp.grant.lock().unwrap().userinfo = json!({"accounts":[{"id":"alice"}]});
        let (proof, browser) = begin(
            &app,
            &idp.grant,
            &alice,
            json!({"action":"reauth","operation":"bind"}),
        )
        .await;
        let verified = request(&app, &proof, &format!("{alice}; {browser}"), None).await;
        assert_eq!(verified.headers()[header::LOCATION], "/auth/complete");

        let (path, browser) = begin(&app, &idp.grant, &alice, json!({"action":"bind"})).await;
        idp.grant.lock().unwrap().userinfo = json!({"accounts":[{"id":"unbound"}]});
        let session = if logout {
            let out = request(&app, "/api/auth/logout", &alice, Some(json!({}))).await;
            assert_eq!(out.status(), StatusCode::OK);
            &alice
        } else {
            &bob
        };
        let denied = request(&app, &path, &format!("{session}; {browser}"), None).await;
        assert_eq!(denied.headers()[header::LOCATION], "/auth/failed");
        let late = request(&app, &path, &format!("{alice}; {browser}"), None).await;
        assert_eq!(late.headers()[header::LOCATION], "/auth/failed");
    }
    for subject in ["alice", "bob"] {
        let session = login(subject).await;
        let account = json_body(request(&app, "/api/account", &session, None).await).await;
        assert_eq!(
            account["identities"],
            json!([{"provider":"oauth","subject":subject}])
        );
    }
}

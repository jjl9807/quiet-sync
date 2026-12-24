use std::{fs, sync::Arc};

use tempfile::TempDir;

use super::*;
use crate::{
    auth::{Identity, digest},
    config::Config,
    db::{Database, models::LocalAccount},
};

const SETTINGS: &str = r#"
    server.public_url = "http://localhost"
    auth.password.allow_registration = true
    [[auth.providers]]
    type = "oidc"
    name = "Work"
    issuer = "https://accounts.example.org"
    client_id = "quiet"
    client_secret = "unused"
    [[auth.providers]]
    type = "oauth2"
    name = "Team"
    authorization_url = "https://team.example.org/login"
    token_url = "https://team.example.org/token"
    userinfo_url = "https://team.example.org/me"
    user_id_pointer = "/id"
    provisioning = "bind_only"
    client_id = "quiet"
    client_secret = "unused"
"#;

async fn service(dir: &TempDir, database: &str) -> AuthService {
    let file = dir.path().join("config.toml");
    fs::write(&file, format!("{SETTINGS}\n{database}")).unwrap();
    let config = Config::load(file).unwrap();
    let db = Database::open(&config.database).await.unwrap();
    db.migrate().await.unwrap();
    AuthService::new(db, Arc::new(config))
}

fn identity(provider: &str) -> Identity {
    Identity {
        provider: provider.into(),
        subject: "subject".into(),
    }
}

#[tokio::test]
async fn local_credentials_use_independent_salts_and_recheck_before_issuing_a_session() {
    let dir = tempfile::tempdir().unwrap();
    let mut auth = service(&dir, "").await;
    assert_eq!(
        auth.register(" Alice", "pass", None).await,
        Err(Error::Invalid)
    );
    assert_eq!(
        auth.create_account(Some("Alice "), Some("pass"), None)
            .await,
        Err(Error::Invalid)
    );
    let email = Some("same@example.org");
    let token = auth.register("Alice", "pass", email).await.unwrap();
    let alice = auth.authenticate(&token, "web").await.unwrap();
    let other = auth
        .create_account(Some("alice"), Some("pass"), email)
        .await
        .unwrap();
    assert_ne!(alice.user_id, other);
    assert_eq!(
        auth.register("Alice", "pass", None).await,
        Err(Error::Conflict)
    );
    let users = auth.list_accounts().await.unwrap();
    assert_eq!(users.as_array().unwrap().len(), 2);
    assert!(!users.to_string().contains("pass"));
    let accounts = auth
        .db
        .read(async |conn| LocalAccount::all().exec(conn).await)
        .await
        .unwrap();
    assert!(
        accounts
            .iter()
            .all(|a| a.password_hash.starts_with("$argon2id$"))
    );
    assert_ne!(accounts[0].password_hash, accounts[1].password_hash);

    assert_eq!(auth.login("alice", "wrong").await, Err(Error::Unauthorized));
    assert_eq!(
        auth.login("unknown", "pass").await,
        Err(Error::Unauthorized)
    );
    auth.verify_password(&alice, "pass").await.unwrap();
    assert_eq!(
        auth.change_password(&alice, "wrong", "new").await,
        Err(Error::Unauthorized)
    );
    auth.change_password(&alice, "pass", "new").await.unwrap();
    assert_eq!(
        auth.authenticate(&token, "web").await,
        Err(Error::Unauthorized)
    );
    let stale = accounts
        .iter()
        .find(|a| a.user_id == alice.user_id)
        .unwrap();
    let result = auth
        .db
        .write_checked(Some(&alice.user_id), async |tx| {
            password::require_unchanged(tx, stale).await
        })
        .await;
    assert_eq!(result, Err(Error::Unauthorized));

    let token = auth.login("Alice", "new").await.unwrap();
    let current = auth.authenticate(&token, "web").await.unwrap();
    let work = identity("Work");
    auth.bind(&current, &work).await.unwrap();
    let config = Arc::get_mut(&mut auth.config).unwrap();
    config.auth.password.enabled = false;
    assert_eq!(auth.unbind(&current, &work).await, Err(Error::Conflict));
    assert_eq!(
        auth.verify_password(&current, "new").await,
        Err(Error::Forbidden)
    );
    auth.reset_password(&alice.user_id, "reset").await.unwrap();
    assert_eq!(
        auth.authenticate(&token, "web").await,
        Err(Error::Unauthorized)
    );
    assert_eq!(
        auth.register("guest", "pass", None).await,
        Err(Error::Forbidden)
    );
    assert_eq!(auth.login("Alice", "reset").await, Err(Error::Forbidden));
}

#[tokio::test]
async fn external_login_and_unbinding_serialize_by_identity_and_owner() {
    let dir = tempfile::tempdir().unwrap();
    exercise_external(service(&dir, "").await).await;
}

#[tokio::test]
#[ignore = "requires a disposable PostgreSQL database at QUIET_SYNC_TEST_POSTGRES"]
async fn postgres_accounts() {
    let dir = tempfile::tempdir().unwrap();
    let db = r#"
        [database]
        backend = "postgresql"
        url = "${QUIET_SYNC_TEST_POSTGRES}"
    "#;
    exercise_external(service(&dir, db).await).await;
}

async fn exercise_external(auth: AuthService) {
    let baseline = auth
        .list_accounts()
        .await
        .unwrap()
        .as_array()
        .unwrap()
        .len();
    let subject = Uuid::new_v4().to_string();
    let work = Identity {
        provider: "Work".into(),
        subject: subject.clone(),
    };
    let team = Identity {
        provider: "Team".into(),
        subject,
    };
    assert_eq!(auth.external_login(&team).await, Err(Error::Forbidden));
    let (a, b) = tokio::try_join!(auth.external_login(&work), auth.external_login(&work)).unwrap();
    let first = auth.authenticate(&a, "web").await.unwrap();
    let second = auth.authenticate(&b, "web").await.unwrap();
    assert_eq!(first.user_id, second.user_id);
    assert_ne!(first.session_id, second.session_id);
    assert_eq!(
        auth.list_accounts()
            .await
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        baseline + 1
    );
    assert_eq!(
        auth.verify_identity(&first, &team).await,
        Err(Error::Unauthorized)
    );
    assert_eq!(
        auth.identities(&first).await.unwrap(),
        std::slice::from_ref(&work)
    );
    auth.bind(&first, &team).await.unwrap();
    auth.bind(&first, &team).await.unwrap();
    auth.verify_identity(&first, &team).await.unwrap();

    let (a, b) = tokio::join!(auth.unbind(&first, &team), auth.unbind(&second, &work));
    assert!(matches!(
        (a, b),
        (Ok(()), Err(Error::Conflict)) | (Err(Error::Conflict), Ok(()))
    ));
    let retained = auth.identities(&first).await.unwrap();
    assert_eq!(retained.len(), 1);
    let token = auth.external_login(&retained[0]).await.unwrap();
    assert_eq!(
        auth.authenticate(&token, "web").await.unwrap().user_id,
        first.user_id
    );
}

#[tokio::test]
async fn prebinding_and_suspension_are_scoped_to_one_owner() {
    let dir = tempfile::tempdir().unwrap();
    let auth = service(&dir, "").await;
    let id = auth.create_account(None, None, None).await.unwrap();
    let other = auth.create_account(None, None, None).await.unwrap();
    let team = identity("Team");
    let empty = Identity {
        provider: "Work".into(),
        subject: "   ".into(),
    };
    assert_eq!(auth.prebind(&id, &empty).await, Err(Error::Invalid));
    auth.prebind(&id, &team).await.unwrap();
    auth.prebind(&id, &team).await.unwrap();
    assert_eq!(auth.prebind(&other, &team).await, Err(Error::Conflict));
    let token = auth.external_login(&team).await.unwrap();
    let p = auth.authenticate(&token, "web").await.unwrap();
    assert_eq!(p.user_id, id);
    let device = crate::auth::token("qs_");
    auth.db.write(Some(&id), async |tx| {
        sql::statement(
            "INSERT INTO sessions (session_id, user_id, scope, token_digest, device_id, kind, created_at, last_seen_at, expires_at)
             VALUES ('device', $1, 'device', $2, 'test', 'web', $3, $3, $4)",
        ).bind(id.as_str()).bind(digest("device", &device)).bind(now()).bind(now() + 60_000).exec(tx).await?;
        for stmt in [
            "INSERT INTO pair_keys VALUES ($1, 'key', 1)",
            "INSERT INTO pair_codes VALUES ('code', $1, 2, NULL), ('used', $1, 2, 1)",
            "INSERT INTO exports (user_id, export_id, state, history, created_at, archive_key, bytes, files, ready_at, expires_at, download_digest)
             VALUES ($1, 'exp', 'ready', FALSE, 0, 'archive', 10, 1, 1, 5, 'digest')",
        ] {
            sql::statement(stmt).bind(id.as_str()).exec(tx).await?;
        }
        Ok(())
    }).await.unwrap();
    let device_user = auth.authenticate(&device, "device").await.unwrap();
    assert_eq!(auth.bind(&device_user, &team).await, Err(Error::Forbidden));
    auth.set_enabled(&id, false).await.unwrap();
    assert_eq!(auth.external_login(&team).await, Err(Error::Unauthorized));
    auth.set_enabled(&id, true).await.unwrap();
    assert_eq!(
        auth.verify_identity(&p, &team).await,
        Err(Error::Unauthorized)
    );
    assert_eq!(
        auth.authenticate(&device, "device").await,
        Err(Error::Unauthorized)
    );
    auth.external_login(&team).await.unwrap();
    let rows = auth.db.read(async |conn| sql::query(
        "SELECT (SELECT COUNT(*) FROM pair_keys), (SELECT COUNT(*) FROM pair_codes WHERE used_at IS NULL),
                (SELECT COUNT(*) FROM pair_codes WHERE used_at IS NOT NULL), (SELECT COUNT(download_digest) FROM exports)",
    ).exec(conn).await).await.unwrap();
    assert_eq!(rows, [(0_i64, 0_i64, 1_i64, 0_i64)]);
}

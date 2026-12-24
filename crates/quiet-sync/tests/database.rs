use std::{error::Error, fs};

use quiet_sync::{
    config::{self, Config, DatabaseBackend},
    db::{Database, DatabaseError, models::*},
};
use tempfile::tempdir;
use toasty::{Executor, create, sql};
use tokio::sync::oneshot;

const FIRST: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const SECOND: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const TREE: &str = "cccccccccccccccccccccccccccccccccccccccc";
const BLOB: &str = "dddddddddddddddddddddddddddddddddddddddd";

#[tokio::test]
async fn sqlite() -> Result<(), Box<dyn Error>> {
    let dir = tempdir()?;
    let path = dir.path().join("database.sqlite3");
    exercise(&config::Database {
        backend: DatabaseBackend::Sqlite { path },
        pool_size: 4,
    })
    .await
}

#[tokio::test]
#[ignore = "requires an empty, disposable database at QUIET_SYNC_TEST_POSTGRES"]
async fn postgres() -> Result<(), Box<dyn Error>> {
    let dir = tempdir()?;
    let file = dir.path().join("config.toml");
    fs::write(
        &file,
        r#"
        [server]
        public_url = "http://localhost"
        [database]
        backend = "postgresql"
        url = "${QUIET_SYNC_TEST_POSTGRES}"
        "#,
    )?;
    exercise(&Config::load(file)?.database).await
}

async fn exercise(config: &config::Database) -> Result<(), Box<dyn Error>> {
    let db = Database::open(config).await?;
    // An existing table near the end of the migration must leave neither earlier DDL nor a ledger entry.
    db.write(None, async |tx| {
        sql::statement("CREATE TABLE exports (marker TEXT)")
            .exec(tx)
            .await?;
        sql::statement("INSERT INTO exports VALUES ('original')")
            .exec(tx)
            .await
    })
    .await?;
    assert!(matches!(db.migrate().await, Err(DatabaseError::Migration)));
    db.write(None, async |tx| {
        let rows = sql::query("SELECT marker FROM exports WHERE marker = 'original'")
            .exec(tx)
            .await?;
        assert_eq!(rows.len(), 1);
        assert!(
            sql::query("SELECT id FROM __toasty_migrations")
                .exec(tx)
                .await?
                .is_empty()
        );
        sql::statement("DROP TABLE exports").exec(tx).await
    })
    .await?;
    let initial = db.migrate().await?;
    assert!(initial.applied() > 0);
    assert_eq!(initial.skipped(), 0);
    db.write(None, async |tx| seed(tx).await).await?;
    assert!(matches!(
        db.startup_sample().await,
        Err(DatabaseError::RecoveryRequired)
    ));
    cancelled_write(&db).await?;
    let missing = db.write(Some("missing"), async |_| Ok(())).await;
    assert!(matches!(missing, Err(DatabaseError::MissingUser)));

    for invalid in [
        "UPDATE users SET quota_mode = 'limited' WHERE user_id = 'alice'",
        "UPDATE users SET current_bytes = 1 WHERE user_id = 'alice'",
        "UPDATE sessions SET scope = 'device'",
        "UPDATE object_edges SET user_id = 'bob'",
        "UPDATE library_paths SET user_id = 'bob'",
        "UPDATE libraries SET head_seq = 1",
        "INSERT INTO external_identities (kind, namespace, subject, user_id)
            SELECT kind, namespace, subject, 'bob' FROM external_identities",
        "INSERT INTO exports (user_id, export_id, state, history, created_at)
            VALUES ('alice', 'other', 'running', FALSE, 2)",
    ] {
        let result = db
            .write(Some("alice"), async |tx| {
                sql::statement(invalid).exec(tx).await
            })
            .await;
        assert!(
            matches!(result, Err(DatabaseError::Query(err)) if err.is_driver_operation_failed()),
            "expected a database constraint error for {invalid}"
        );
    }

    // Fail after the log, file index and usage changes have all succeeded.
    let aborted = db
        .write(Some("alice"), async |tx| {
            assert!(publish(tx, FIRST).await?);
            Err::<(), _>(toasty::Error::from_args(format_args!("abort publication")))
        })
        .await;
    assert!(
        matches!(aborted, Err(DatabaseError::Query(err)) if err.to_string() == "abort publication")
    );
    db.read(async |conn| check_snapshot(conn, None).await)
        .await?;

    let commit = async |sha: &str| {
        db.write(Some("alice"), async |tx| publish(tx, sha).await)
            .await
    };
    let (first, second) = tokio::try_join!(commit(FIRST), commit(SECOND))?;
    assert_ne!(first, second);
    let winner = if first { FIRST } else { SECOND };
    assert!(!commit(winner).await?);

    let repeated = db.migrate().await?;
    assert_eq!(repeated.applied(), 0);
    assert_eq!(repeated.skipped(), initial.applied());
    db.read(async |conn| {
        check_snapshot(conn, Some(winner)).await?;
        assert_eq!(LocalAccount::all().get(conn).await?.login_key, "alice");
        assert_eq!(ExternalIdentity::all().get(conn).await?.subject, "external");
        assert_eq!(Session::all().get(conn).await?.scope, "web");
        assert_eq!(PairKey::all().get(conn).await?.rotated_at, 1);
        assert_eq!(PairCode::all().get(conn).await?.used_at, None);
        assert_eq!(ObjectEdge::all().exec(conn).await?.len(), 3);
        assert_eq!(LibraryPath::all().get(conn).await?.path, "note.md");
        assert!(Export::all().get(conn).await?.history);
        assert_eq!(ExportRoot::all().get(conn).await?.commit_sha, None);
        Ok(())
    })
    .await?;

    db.write(None, async |tx| {
        sql::statement("UPDATE __toasty_migrations SET name = 'unknown.sql' WHERE id = 1")
            .exec(tx)
            .await
    })
    .await?;
    assert!(matches!(db.migrate().await, Err(DatabaseError::History)));
    db.write(None, async |tx| {
        sql::statement("UPDATE __toasty_migrations SET name = '0001_initial.sql' WHERE id = 1")
            .exec(tx)
            .await?;
        sql::statement("ALTER TABLE objects RENAME COLUMN storage_key TO misplaced")
            .exec(tx)
            .await
    })
    .await?;
    assert!(matches!(db.migrate().await, Err(DatabaseError::Schema)));
    Ok(())
}

async fn cancelled_write(db: &Database) -> Result<(), Box<dyn Error>> {
    let writer = db.clone();
    let (entered, started) = oneshot::channel();
    let task = tokio::spawn(async move {
        writer
            .write(Some("alice"), async |tx| {
                sql::statement("UPDATE users SET name = 'cancelled' WHERE user_id = 'alice'")
                    .exec(tx)
                    .await?;
                entered.send(()).unwrap();
                std::future::pending::<toasty::Result<()>>().await
            })
            .await
    });
    started.await?;
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    db.write(Some("alice"), async |tx| {
        assert!(
            sql::query("SELECT user_id FROM users WHERE name = 'cancelled'")
                .exec(tx)
                .await?
                .is_empty()
        );
        Ok(())
    })
    .await?;
    Ok(())
}

async fn seed(tx: &mut dyn Executor) -> toasty::Result<()> {
    for stmt in [
        "INSERT INTO users (user_id, used_bytes, pending_bytes) VALUES ('alice', 4, 4), ('bob', 1, 1)",
        "INSERT INTO local_accounts (user_id, username, login_key, password_hash)
            VALUES ('alice', 'Alice', 'alice', 'unused-test-hash')",
        "INSERT INTO external_identities (kind, namespace, subject, user_id)
            VALUES ('oidc', 'https://id.example.org', 'external', 'alice')",
        "INSERT INTO libraries (user_id, library_id, name) VALUES ('alice', 'lib', 'Notes')",
        "INSERT INTO library_paths (user_id, library_id, path_id, path, path_key)
            VALUES ('alice', 'lib', 'p', 'note.md', 'note-key')",
        "INSERT INTO exports (user_id, export_id, state, history, created_at)
            VALUES ('alice', 'job', 'running', TRUE, 1)",
        "INSERT INTO export_roots (user_id, export_id, library_id, library_name, seq)
            VALUES ('alice', 'job', 'lib', 'Notes', 0)",
    ] {
        sql::statement(stmt).exec(tx).await?;
    }
    create!(Session {
        session_id: "session",
        user_id: "alice",
        scope: "web",
        token_digest: "1".repeat(64),
        created_at: 1,
        last_seen_at: 1,
        expires_at: 100,
    })
    .exec(tx)
    .await?;
    create!(PairKey {
        user_id: "alice",
        key_digest: "2".repeat(64),
        rotated_at: 1
    })
    .exec(tx)
    .await?;
    create!(PairCode {
        user_id: "alice",
        code_digest: "3".repeat(64),
        expires_at: 100
    })
    .exec(tx)
    .await?;

    // Both candidate commits reference the same tree. The blob also exists independently for Bob.
    for (owner, sha, kind) in [
        ("alice", FIRST, "commit"),
        ("alice", SECOND, "commit"),
        ("alice", TREE, "tree"),
        ("alice", BLOB, "blob"),
        ("bob", BLOB, "blob"),
    ] {
        create!(Object {
            user_id: owner,
            sha: sha,
            kind: kind,
            size_bytes: 1,
            state: "ready",
            storage_key: format!("{owner}/{sha}"),
            protect_until: 100,
            changed_at: 1,
        })
        .exec(tx)
        .await?;
    }
    for (source, target, kind) in [
        (FIRST, TREE, "tree"),
        (SECOND, TREE, "tree"),
        (TREE, BLOB, "blob"),
    ] {
        create!(ObjectEdge {
            user_id: "alice",
            source_sha: source,
            ordinal: 0,
            target_sha: target,
            target_kind: kind,
        })
        .exec(tx)
        .await?;
    }
    Ok(())
}

async fn publish(tx: &mut dyn Executor, sha: &str) -> toasty::Result<bool> {
    let rows = sql::query(
        "UPDATE libraries SET head_sha = $1, head_seq = 1, bytes = 1, files = 1
         WHERE user_id = 'alice' AND library_id = 'lib' AND deleted_at IS NULL
           AND head_seq = 0 AND head_sha IS NULL RETURNING head_seq",
    )
    .bind(sha)
    .exec(tx)
    .await?;
    if rows.is_empty() {
        return Ok(false);
    }
    create!(LibraryCommit {
        user_id: "alice",
        library_id: "lib",
        seq: 1,
        commit_sha: sha,
        authored_at: 2,
        committed_at: 2,
        device_name: "Phone",
        message: "Add note",
    })
    .exec(tx)
    .await?;
    create!(FileVersion {
        user_id: "alice",
        library_id: "lib",
        path_id: "p",
        seq: 1,
        file_sha: BLOB,
        size_bytes: 1,
    })
    .exec(tx)
    .await?;
    sql::statement(
        "UPDATE objects SET first_committed_at = 2, active_heads = 1
         WHERE user_id = 'alice' AND (kind <> 'commit' OR sha = $1)",
    )
    .bind(sha)
    .exec(tx)
    .await?;
    sql::statement("UPDATE users SET current_bytes = 3, pending_bytes = 1 WHERE user_id = 'alice'")
        .exec(tx)
        .await?;
    Ok(true)
}

async fn check_snapshot(conn: &mut dyn Executor, expected: Option<&str>) -> toasty::Result<()> {
    let library = Library::all().get(conn).await?;
    assert_eq!(library.head_sha.as_deref(), expected);
    assert_eq!(library.head_seq, i64::from(expected.is_some()));
    let commits = LibraryCommit::all().exec(conn).await?;
    let versions = FileVersion::all().exec(conn).await?;
    assert_eq!(commits.len(), usize::from(expected.is_some()));
    assert_eq!(versions.len(), commits.len());
    if let Some(sha) = expected {
        assert_eq!(commits[0].commit_sha, sha);
        assert_eq!(commits[0].seq, library.head_seq);
        assert_eq!(versions[0].seq, library.head_seq);
        assert_eq!(versions[0].file_sha.as_deref(), Some(BLOB));
    }
    for user in User::all().exec(conn).await? {
        let current = if user.user_id == "alice" && expected.is_some() {
            3
        } else {
            0
        };
        assert_eq!(user.current_bytes, current);
        assert_eq!(user.pending_bytes, user.used_bytes - current);
    }
    for object in Object::all().exec(conn).await? {
        let active = expected.is_some_and(|sha| {
            object.user_id == "alice" && (object.kind != "commit" || object.sha == sha)
        });
        assert_eq!(object.active_heads, i64::from(active));
        assert_eq!(object.first_committed_at.is_some(), active);
    }
    Ok(())
}

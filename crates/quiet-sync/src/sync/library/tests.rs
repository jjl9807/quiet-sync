use super::{
    Error, Move,
    graph::{File, Snapshot},
    index::Delta,
};
use crate::{
    config::{self, DatabaseBackend, Limits},
    db::{
        Database,
        models::{FileVersion, LibraryPath, Object, User},
    },
};
use toasty::{create, sql};

const FIRST: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const SECOND: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const SHARED: &str = "cccccccccccccccccccccccccccccccccccccccc";
const EMPTY: &str = "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391";

#[test]
fn a_root_commit_requires_explicit_null() {
    let parse = |json: &str| Move::parse(json.as_bytes());
    assert!(parse(&format!(r#"{{"commit":"{FIRST}"}}"#)).is_err());
    assert!(parse(&format!(r#"{{"commit":"{FIRST}","expect":null}}"#)).is_ok());
    assert!(parse(&format!(r#"{{"commit":"{FIRST}","expect":"bad"}}"#)).is_err());
}

#[tokio::test]
async fn shared_objects_and_batched_path_history() -> super::Result<()> {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(&config::Database {
        backend: DatabaseBackend::Sqlite {
            path: dir.path().join("db"),
        },
        pool_size: 2,
    })
    .await?;
    db.migrate().await?;
    db.write(None, async |tx| {
        sql::statement("INSERT INTO users (user_id, used_bytes, pending_bytes) VALUES ('u', 7, 7)")
            .exec(tx).await?;
        for (sha, kind, size) in [
            (FIRST, "commit", 1_i64),
            (SECOND, "commit", 1),
            (SHARED, "blob", 5),
            (EMPTY, "blob", 0),
        ] {
            create!(Object {
                user_id: "u", sha: sha, kind: kind, size_bytes: size, state: "ready",
                storage_key: sha, changed_at: 1, protect_until: 100,
            }).exec(tx).await?;
        }
        for id in ["one", "two"] {
            sql::statement("INSERT INTO libraries (user_id, library_id, name) VALUES ('u', $1, $1)")
                .bind(id).exec(tx).await?;
            sql::statement(
                "INSERT INTO library_commits (user_id, library_id, seq, commit_sha, parent_sha, authored_at, committed_at, device_name, message)
                 VALUES ('u', $1, 1, $2, NULL, 2, 2, '', ''), ('u', $1, 2, $3, $2, 2, 2, '', '')",
            ).bind(id).bind(FIRST).bind(SECOND).exec(tx).await?;
        }
        Ok(())
    }).await?;

    let empty = Snapshot::default();
    let mut first = Snapshot {
        files: (0..129)
            .map(|i| {
                (
                    format!("notes/{i}"),
                    File {
                        sha: SHARED.into(),
                        size: 5,
                        chunks: None,
                    },
                )
            })
            .collect(),
        objects: [FIRST.into(), SHARED.into()].into(),
        ..Snapshot::default()
    };
    let next = Snapshot {
        files: [(
            ".quiet-folder".into(),
            File {
                sha: EMPTY.into(),
                size: 0,
                chunks: None,
            },
        )]
        .into(),
        objects: [SECOND.into(), EMPTY.into()].into(),
        ..Snapshot::default()
    };
    let mut limits = Limits {
        max_file_size: 4,
        max_files_per_library: None,
        max_upload_per_hour: None,
    };
    assert!(matches!(
        Delta::between(&empty, &first, &limits),
        Err(Error::TooLarge)
    ));
    limits.max_file_size = 5;
    limits.max_files_per_library = Some(128);
    assert!(matches!(
        Delta::between(&empty, &first, &limits),
        Err(Error::TooLarge)
    ));
    limits.max_files_per_library = Some(129);
    // A failed object update occurs after the path inserts. Retrying the same sequence must succeed.
    let missing = "d".repeat(40);
    first.objects.insert(missing.clone());
    let incomplete = Delta::between(&empty, &first, &limits)?;
    let failure = db
        .write_checked(Some("u"), async |tx| {
            incomplete.apply(tx, "u", "one", 1, 2).await
        })
        .await;
    assert!(matches!(failure, Err(Error::Unavailable)));
    first.objects.remove(&missing);
    let add = Delta::between(&empty, &first, &limits)?;
    let remove = Delta::between(&first, &next, &limits)?;
    assert_eq!((add.files, add.bytes), (129, 645));
    assert_eq!((remove.files, remove.bytes), (1, 0));
    // Publishing in both libraries in the same millisecond must clear pending bytes only once.
    for (id, seq, delta, expected) in [
        ("one", 1, &add, (6, 1)),
        ("two", 1, &add, (6, 1)),
        ("one", 2, &remove, (7, 0)),
        ("two", 2, &remove, (1, 0)),
    ] {
        db.write_checked(Some("u"), async |tx| delta.apply(tx, "u", id, seq, 2).await)
            .await?;
        let owner = db.read(async |conn| User::all().get(conn).await).await?;
        assert_eq!((owner.current_bytes, owner.pending_bytes), expected);
    }
    db.read(async |conn| {
        assert_eq!(LibraryPath::all().exec(conn).await?.len(), 260);
        let records = FileVersion::all().exec(conn).await?;
        assert_eq!(records.len(), 518);
        let mut markers = 0;
        for record in records {
            if record.seq == 1 {
                assert_eq!(record.file_sha.as_deref(), Some(SHARED));
            } else {
                assert_eq!(record.size_bytes, 0);
                if let Some(sha) = record.file_sha {
                    assert_eq!(sha, EMPTY);
                    markers += 1;
                }
            }
        }
        assert_eq!(markers, 2);
        Ok(())
    })
    .await?;
    Ok(())
}

use std::{fs, path::Path, process::Command};

use quiet_sync::config::LOCK_FILE;
use tempfile::tempdir;

fn cli(dir: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_quiet-sync"));
    command.current_dir(dir);
    command
}

#[test]
fn help_and_version_work_without_a_config_file() {
    let dir = tempdir().unwrap();
    for flag in ["--help", "--version"] {
        let output = cli(dir.path()).arg(flag).output().unwrap();
        assert!(output.status.success());
        assert!(
            String::from_utf8(output.stdout)
                .unwrap()
                .contains("quiet-sync")
        );
    }
    let missing = cli(dir.path()).arg("check-config").output().unwrap();
    assert!(!missing.status.success());
    assert!(
        String::from_utf8(missing.stderr)
            .unwrap()
            .contains("config.toml")
    );
}

#[test]
fn check_config_accepts_the_example_and_does_not_create_data() {
    let dir = tempdir().unwrap();
    fs::write(
        dir.path().join("config.toml"),
        include_str!("../../../config.example.toml"),
    )
    .unwrap();
    let checked = cli(dir.path()).arg("check-config").output().unwrap();
    assert!(checked.status.success(), "{checked:?}");
    assert!(!dir.path().join("data").exists());
}

#[test]
fn invalid_configuration_fails_before_startup_and_never_echoes_values() {
    let dir = tempdir().unwrap();
    for (input, field) in [
        (
            "server.public_url = 'https://host/private-secret'",
            "server.public_url",
        ),
        (
            "server.public_url = 'https://private-secret@host'",
            "server.public_url",
        ),
        (
            "server.public_url = 'http://example.org'",
            "server.public_url",
        ),
        (
            "server.public_url = 'https://host/a/..'",
            "server.public_url",
        ),
        (
            "server.public_url = 'https://host'\nserver.public_url = 'private-secret'",
            "config.toml:2:",
        ),
        (
            "server.public_url = 'https://host'\nobservability.log_format = '${FORMAT}'",
            "observability.log_format",
        ),
    ] {
        fs::write(dir.path().join("config.toml"), input).unwrap();
        let result = cli(dir.path())
            .env("FORMAT", "private-secret")
            .arg("serve")
            .output()
            .unwrap();
        let errors = String::from_utf8(result.stderr).unwrap();
        assert!(!result.status.success() && result.stdout.is_empty());
        assert!(
            errors.contains(field) && !errors.contains("private-secret"),
            "{errors}"
        );
        assert!(!dir.path().join("data").exists());
    }
}

#[test]
fn missing_credentials_and_ignored_registration_are_reported_safely() {
    let dir = tempdir().unwrap();
    let file = dir.path().join("custom.toml");
    fs::write(
        &file,
        r#"
        [server]
        public_url = "http://[::1]:8080"
        [auth.password]
        enabled = false
        allow_registration = true
        [[auth.providers]]
        type = "oidc"
        name = "Work"
        issuer = "https://id.example.org"
        client_id = "quiet"
        client_secret = "${CLIENT_SECRET}"
        [observability]
        log_format = "json"
        log_level = "error"
    "#,
    )
    .unwrap();
    let mut command = cli(dir.path());
    command
        .args(["check-config", "--config", "custom.toml"])
        .env_remove("CLIENT_SECRET");
    let missing = command.output().unwrap();
    assert!(!missing.status.success());
    let error = String::from_utf8(missing.stderr).unwrap();
    assert!(error.contains("auth.providers[0].client_secret") && error.contains("CLIENT_SECRET"));
    let checked = command
        .env("CLIENT_SECRET", "private-secret\"\n${OTHER}")
        .env_remove("OTHER")
        .output()
        .unwrap();
    assert!(checked.status.success(), "{checked:?}");
    let event: serde_json::Value = serde_json::from_slice(&checked.stderr).unwrap();
    assert_eq!(event["level"], "WARN");
    assert!(event.to_string().contains("allow_registration"));
    assert!(!event.to_string().contains("private-secret"));
}

#[test]
fn configuration_checks_work_while_the_instance_lock_is_held() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("config.toml");
    fs::write(&path, "server.public_url = 'http://localhost:8080'").unwrap();
    let data = dir.path().join("data");
    fs::create_dir(&data).unwrap();
    let lock = fs::File::create(data.join(LOCK_FILE)).unwrap();
    lock.try_lock().unwrap();
    assert!(
        cli(dir.path())
            .arg("check-config")
            .output()
            .unwrap()
            .status
            .success()
    );
    for args in [vec![], vec!["migrate"]] {
        let duplicate = cli(dir.path()).args(args).output().unwrap();
        assert!(!duplicate.status.success());
        assert!(
            String::from_utf8(duplicate.stderr)
                .unwrap()
                .contains("another instance")
        );
        assert!(!data.join("quiet-sync.sqlite3").exists());
    }
}

#[test]
fn offline_migrations_are_repeatable_and_leave_the_object_store_untouched() {
    let dir = tempdir().unwrap();
    fs::write(
        dir.path().join("config.toml"),
        "server.public_url = 'http://localhost'\ndatabase.path = 'db/nested.sqlite3'",
    )
    .unwrap();
    for expected in ["applied: 2, skipped: 0", "applied: 0, skipped: 2"] {
        let result = cli(dir.path()).arg("migrate").output().unwrap();
        assert!(result.status.success(), "{result:?}");
        assert!(String::from_utf8(result.stdout).unwrap().contains(expected));
        assert!(dir.path().join("data/db/nested.sqlite3").is_file());
        assert!(!dir.path().join("data/store").exists());
    }
}

#[tokio::test]
async fn failed_upgrade_rolls_back_before_storage() -> Result<(), Box<dyn std::error::Error>> {
    use toasty::{
        Db,
        migration::{MigrationFile, MigrationSet},
        sql,
    };
    use toasty_driver_sqlite::Sqlite;

    const INITIAL: MigrationSet = MigrationSet::new(&[MigrationFile::new(
        1,
        "0001_initial.sql",
        include_str!("../migrations/0001_initial.sql"),
    )]);
    let dir = tempdir()?;
    // No S3 service can listen on port zero. Only a successful upgrade should reach it.
    fs::write(
        dir.path().join("config.toml"),
        r#"
        server.public_url = "http://localhost"
        [storage]
        backend = "s3"
        endpoint = "http://127.0.0.1:0"
        region = "us-east-1"
        bucket = "quiet-sync"
        access_key_id = "private-key"
        secret_access_key = "private-secret"
        path_style = true
        "#,
    )?;
    let data = dir.path().join("data");
    fs::create_dir(&data)?;
    let mut db = Db::builder()
        .build(Sqlite::open(data.join("quiet-sync.sqlite3")))
        .await?;
    INITIAL.apply(&db).await?;
    // The second ALTER in 0002 must fail after the first has added upload_hour.
    sql::statement("ALTER TABLE users ADD COLUMN upload_bytes BIGINT")
        .exec(&mut db)
        .await?;
    sql::statement(
        "INSERT INTO users (user_id, used_bytes, upload_bytes) VALUES ('alice', 123, 91)",
    )
    .exec(&mut db)
    .await?;
    let fails = |command: &str, reason: &str| {
        let output = cli(dir.path())
            .env("NO_PROXY", "*")
            .arg(command)
            .output()
            .unwrap();
        let error = String::from_utf8(output.stderr).unwrap();
        assert!(!output.status.success() && output.stdout.is_empty());
        assert!(!error.contains("Serving quiet-sync") && !error.contains("private-"));
        assert!(error.contains(reason), "{error}");
    };
    for command in ["serve", "migrate"] {
        fails(command, "failed to apply embedded database migrations");
        let rows = sql::query(
            "SELECT used_bytes, upload_bytes,
            (SELECT COUNT(*) FROM pragma_table_info('users') WHERE name='upload_hour'),
            (SELECT COUNT(*) FROM __toasty_migrations) FROM users WHERE user_id='alice'",
        )
        .exec(&mut db)
        .await?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0], (123_i64, 91_i64, 0_i64, 1_i64));
    }

    sql::statement("ALTER TABLE users RENAME COLUMN upload_bytes TO legacy_bytes")
        .exec(&mut db)
        .await?;
    fails("serve", "object storage operation failed");
    let rows = sql::query(
        "SELECT used_bytes, legacy_bytes, upload_hour, upload_bytes FROM users WHERE user_id='alice'",
    ).exec(&mut db).await?;
    assert_eq!(rows[0], (123_i64, 91_i64, 0_i64, 0_i64));
    let retry = cli(dir.path()).arg("migrate").output()?;
    assert!(retry.status.success());
    assert!(String::from_utf8(retry.stdout)?.contains("applied: 0, skipped: 2"));
    Ok(())
}

#[test]
fn an_unreadable_database_stops_startup_before_storage_or_listeners() {
    let dir = tempdir().unwrap();
    fs::write(
        dir.path().join("config.toml"),
        "server.public_url = 'http://localhost'",
    )
    .unwrap();
    fs::create_dir(dir.path().join("data")).unwrap();
    let db = dir.path().join("data/quiet-sync.sqlite3");
    let contents = "private-secret".repeat(100);
    fs::write(&db, &contents).unwrap();
    for command in ["serve", "migrate"] {
        let result = cli(dir.path()).arg(command).output().unwrap();
        assert!(!result.status.success());
        let error = String::from_utf8(result.stderr).unwrap();
        assert!(
            error.contains("database") && !error.contains("private-secret"),
            "{error}"
        );
        assert_eq!(fs::read_to_string(&db).unwrap(), contents);
        assert!(!dir.path().join("data/store").exists());
    }
}

#[test]
fn offline_account_commands_handle_passwords_and_external_only_users() {
    use std::{io::Write, process::Stdio};
    let dir = tempdir().unwrap();
    fs::write(
        dir.path().join("config.toml"),
        r#"
        server.public_url = "http://localhost"
        [[auth.providers]]
        id = "team"
        name = "Team"
        type = "oidc"
        issuer = "https://accounts.example.org"
        client_id = "quiet-sync"
        client_secret = "test-secret"
        provisioning = "bind_only"
        "#,
    )
    .unwrap();
    let run = |args: &[&str], password: Option<&str>| {
        let mut command = cli(dir.path());
        let mut child = command
            .arg("account")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        if let Some(password) = password {
            writeln!(child.stdin.take().unwrap(), "{password}").unwrap();
        }
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
        for text in [output.stdout.as_slice(), output.stderr.as_slice()] {
            let content = String::from_utf8_lossy(text);
            assert!(
                !content.contains("private-")
                    && !content.contains("test-secret")
                    && !content.contains("$argon2")
            );
        }
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()
    };
    let alice = run(&["create", "Alice"], Some("private-original"));
    let local_id = alice["user_id"].as_str().unwrap();
    run(&["reset-password", local_id], Some("private-new"));
    let external = run(&["create", "--external-only"], None);
    let external_id = external["user_id"].as_str().unwrap();
    run(&["bind", external_id, "team", "stable-subject"], None);
    run(&["disable", local_id], None);
    let rows = run(&["list"], None);
    let users = rows.as_array().unwrap();
    assert_eq!(users.len(), 2);
    assert!(
        users
            .iter()
            .any(|row| row["user_id"] == local_id && row["state"] == "disabled")
    );
    assert!(
        users
            .iter()
            .any(|row| row["user_id"] == external_id && row["username"].is_null())
    );
    run(&["enable", local_id], None);
    assert!(!dir.path().join("data/store").exists());
}

#[test]
fn quota_overrides_and_confirmed_deletion_work_offline() {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("config.toml"),
        "server.public_url = 'http://localhost'\ndata.default_quota = '10MiB'\ndata.allow_account_deletion = false").unwrap();
    let run = |args: &[&str]| {
        let output = cli(dir.path()).args(args).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()
    };
    let created = run(&["account", "create", "--external-only"]);
    let id = created["user_id"].as_str().unwrap();
    assert_eq!(run(&["account", "quota", id])["quota_bytes"], 10 << 20);
    for (value, mode, limit) in [
        ("0B", "limited", Some(0)),
        ("2GB", "limited", Some(2_000_000_000)),
        ("unlimited", "unlimited", None),
        ("inherit", "inherit", Some(10 << 20)),
    ] {
        let quota = run(&["account", "quota", id, value]);
        assert_eq!(quota["mode"], mode);
        assert_eq!(quota["quota_bytes"], serde_json::json!(limit));
    }
    for args in [
        vec!["account", "quota", id, "-1B"],
        vec!["account", "delete", id],
    ] {
        let output = cli(dir.path()).args(args).output().unwrap();
        assert!(!output.status.success());
        assert!(!String::from_utf8_lossy(&output.stderr).contains("panicked"));
    }
    assert_eq!(run(&["account", "list"])[0]["state"], "active");
    assert_eq!(run(&["gc", "--dry-run"])["dry_run"], true);
    assert!(!dir.path().join("data/store").exists());
    assert_eq!(run(&["gc", "--user", id])["objects"], 0);
    assert_eq!(
        run(&["account", "delete", id, "--confirm"])["state"],
        "deleted"
    );
    assert_eq!(run(&["account", "list"]), serde_json::json!([]));
}

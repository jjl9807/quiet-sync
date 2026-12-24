use std::fs;

use quiet_sync::config::{Config, ConfigError, DatabaseBackend, Storage};
use tempfile::tempdir;

const SERVER: &str = "[server]\npublic_url = 'https://sync.example.org'\n";
const SSO: &str = "[auth.password]\nenabled = false\n";
const POSTGRES: &str = r#"
[database]
backend = "postgresql"
url = "postgresql://sync:private-password@db.example.org/quiet"
"#;
const S3: &str = r#"
[storage]
backend = "s3"
endpoint = "https://s3.example.org"
region = "us-east-1"
bucket = "notes"
access_key_id = "private-id"
secret_access_key = "private-key"
"#;
const OIDC: &str = r#"
[[auth.providers]]
type = "oidc"
name = "Work"
issuer = "https://id.example.org"
client_id = "quiet"
client_secret = "private-oidc"
"#;
const OAUTH: &str = r#"
[[auth.providers]]
type = "oauth2"
id = "team"
name = "Team Login"
client_id = "quiet"
client_secret = "private-oauth"
authorization_url = "https://team.example.org/login"
token_url = "https://team.example.org/token"
userinfo_url = "https://team.example.org/me"
user_id_pointer = "/id"
provisioning = "bind_only"
"#;

fn load(extra: &str) -> Result<Config, ConfigError> {
    let dir = tempdir().unwrap();
    let path = dir.path().join("config.toml");
    fs::write(&path, format!("{SERVER}{extra}")).unwrap();
    let result = Config::load(path);
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    result
}

#[test]
fn backends_and_login_modes_can_be_combined_independently() {
    for db in ["", POSTGRES] {
        for store in ["", S3] {
            for (auth, password, providers) in [
                (String::new(), true, 0),
                (format!("{OIDC}{OAUTH}"), true, 2),
                (format!("{SSO}{OIDC}"), false, 1),
                (format!("{SSO}{OAUTH}"), false, 1),
            ] {
                let cfg = load(&format!("{db}{store}{auth}")).unwrap();
                assert!(!format!("{cfg:?}").contains("private-"));
                let postgres = matches!(cfg.database.backend, DatabaseBackend::Postgres { .. });
                assert_eq!(postgres, !db.is_empty());
                assert_eq!(matches!(cfg.storage, Storage::S3(_)), !store.is_empty());
                assert_eq!(cfg.auth.password.enabled, password);
                assert_eq!(cfg.auth.providers.len(), providers);
            }
        }
    }
}

#[test]
fn paths_are_relative_to_the_selected_config_and_instance_directory() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("deployment.toml");
    let root = dir.path().canonicalize().unwrap().join("instance");
    let settings =
        "data_dir = 'instance'\n[database]\npath = 'meta/db'\n[storage]\nroot = 'objects'";
    fs::write(&path, format!("{SERVER}{settings}")).unwrap();
    let cfg = Config::load(path).unwrap();
    assert_eq!(cfg.server.data_dir, root);
    assert!(
        matches!(cfg.database.backend, DatabaseBackend::Sqlite { path } if path == root.join("meta/db"))
    );
    assert!(matches!(cfg.storage, Storage::Fs { root: store } if store == root.join("objects")));
    assert!(!root.exists());
}

#[test]
fn disabled_providers_skip_credentials_and_endpoints_but_keep_their_identity() {
    let off = r#"
[[auth.providers]]
enabled = false
type = "oidc"
name = "Spare"
client_id = "${unused id}"
client_secret = "${unused secret}"
issuer = "${unused url}"
"#;
    assert!(load(off).unwrap().auth.providers.is_empty());
    for (input, path) in [
        (off.replace("Spare", " "), "auth.providers[0].name"),
        (format!("{off}id = 'bad id'"), "auth.providers[0].id"),
        (format!("{off}{off}"), "auth.providers[1].id"),
    ] {
        assert!(matches!(load(&input), Err(ConfigError::Field { path: p, .. }) if p == path));
    }
}

#[test]
fn errors_locate_invalid_input_without_exposing_values() {
    for (input, path) in [
        (
            "[database]\npool_size = 'private-value'",
            "database.pool_size",
        ),
        ("[storage]\nunknown = 'private-value'", "storage.unknown"),
        (
            "[limits]\nmax_file_size = 'private-value'",
            "limits.max_file_size",
        ),
        ("listen = 'private-value' invalid", "config.toml:3:"),
    ] {
        let err = load(input).unwrap_err();
        assert!(err.to_string().contains(path), "{err}");
        assert!(!format!("{err} {err:?}").contains("private-"));
    }
}

#[cfg(unix)]
#[test]
fn switching_a_config_symlink_preserves_the_instance_directory() {
    let dir = tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let selected = root.join("config.toml");
    for name in ["old", "new"] {
        let source = root.join(name).join("settings.toml");
        fs::create_dir(root.join(name)).unwrap();
        fs::write(&source, SERVER).unwrap();
        std::os::unix::fs::symlink(&source, &selected).unwrap();
        assert_eq!(
            Config::load(&selected).unwrap().server.data_dir,
            root.join("data")
        );
        fs::remove_file(&selected).unwrap();
    }
}

#[test]
fn types_must_match_the_documented_toml_representation() {
    for (extra, field) in [
        ("data_dir = 2026-12-24", "server.data_dir"),
        ("[auth]\npassword = [true, true]", "auth.password"),
        (
            "[observability]\nlog_level = { trace = {} }",
            "observability.log_level",
        ),
        (
            "[auth]\nweb_session_hours = 2562047788015",
            "auth.web_session_hours",
        ),
        ("[auth]\nproviders = [false]", "auth.providers[0]"),
        ("[data]\ndefault_quota = 0", "data.default_quota"),
    ] {
        let error = load(extra).unwrap_err();
        assert!(error.to_string().contains(field), "{error}");
    }
}

#[test]
fn browser_origins_proxies_and_metrics_are_checked() {
    let cfg =
        load("allowed_origins = []\ntrusted_proxies = ['127.0.0.1', '2001:db8::/32']").unwrap();
    assert!(cfg.server.allowed_origins.is_empty());
    assert_eq!(cfg.server.trusted_proxies[0].prefix_len(), 32);
    assert_eq!(cfg.server.trusted_proxies[1].prefix_len(), 32);

    for extra in [
        "trusted_proxies = ['10.0.0.1/33']",
        "allowed_origins = ['https://*.example.org']",
        "allowed_origins = ['https://host/path']",
        "listen = 'example.com:8080'",
        "[observability]\nmetrics_listen = '0.0.0.0:8080'",
        "[observability]\nmetrics_listen = '[::ffff:127.0.0.1]:8080'",
        "[observability]\nlog_level = 'off'",
        "[observability]\nlog_format = 'yaml'",
    ] {
        assert!(load(extra).is_err(), "{extra}");
    }
    assert!(
        load("listen = '0.0.0.0:8080'\n[observability]\nmetrics_listen = '[::1]:8080'").is_ok()
    );
}

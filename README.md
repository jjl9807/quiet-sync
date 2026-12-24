# quiet-sync

An open-source, self-hosted sync server for Quiet.md, built with Rust.

The current build supports local and external accounts, web sessions, and device pairing with Quiet 0.2.16. Library sync, live updates and the web interface are still under development.

## Run locally

Use the stable Rust toolchain. Run the following commands from the repository root.

```sh
cp config.example.toml config.toml
cargo run --locked -- check-config
cargo run --locked -- account create alice
cargo run --locked -- serve
```

`quiet-sync` defaults to `serve`. It locks the instance directory, applies embedded migrations and verifies object writes, reads and deletions before listening on `127.0.0.1:8080`. Stop it with Ctrl+C or SIGTERM. The lock file remains in place after shutdown and can be reused.

| Endpoint | Current behavior |
| --- | --- |
| `GET /health` | Returns 200 while the process is serving requests. |
| `GET /ready` | Returns 200 when the database and object store respond to read probes. Returns 503 on failure or a three-second timeout. |
| `GET /metrics` | Exposes build information only on the optional metrics listener. |

## Configuration

The default configuration file is `config.toml` in the working directory. Use `quiet-sync --config /path/to/config.toml check-config` to validate a different file. The check creates no files, acquires no lock and makes no network calls. It cannot verify remote credentials or backend availability.

Only the public origin is required. Use HTTPS at the domain root in production and terminate TLS at a reverse proxy. HTTP is allowed for loopback development.

```toml
[server]
public_url = "https://sync.example.com"
```

See [config.example.toml](config.example.toml) for defaults and alternatives. Relative instance paths start at the configuration file's directory. Relative SQLite and object paths start at the instance directory. Changes take effect on restart.

String values and string array entries support `${NAME}` substitution after TOML parsing. Use `$$` for a literal dollar sign. Substitution runs once and never changes a value's type. Keep credentials out of version control. Logs go to standard error in text or JSON format.

## Accounts and pairing

Public registration is off by default. Run `quiet-sync account create alice` to create a local account. Passwords are prompted for privately on a terminal or read as one line from standard input. Commands return JSON. Use the stable `user_id` from `account create` or `account list` for subsequent operations.

```sh
quiet-sync account list
quiet-sync account reset-password "$USER_ID"
quiet-sync account disable "$USER_ID"
quiet-sync account enable "$USER_ID"
```

On Unix, run the CLI as the same operating system user as the server. Commands use the local `quiet-sync.sock` in the instance directory while the server is running. Offline commands take the instance lock and open the database directly. On other platforms, stop the server before managing accounts.

Register a separate callback at `<public_url>/auth/callback/<provider_id>` for each OIDC or OAuth 2.0 provider. Keep the provider ID stable. With password login disabled and every provider set to `bind_only`, create an external-only account first. Use its returned ID and the provider's exact OIDC subject or configured OAuth user ID to bind it.

```sh
quiet-sync account create --external-only
quiet-sync account bind "$USER_ID" work "$SUBJECT"
```

An `auto_create` login with a new external identity creates a separate account even when its email matches an existing account. To keep an existing account, log in to it first and bind the new identity. Disabling an account at the provider does not revoke existing quiet-sync sessions. Use `account disable` for immediate local revocation.

See the [authentication API](docs/authentication.md) to obtain a pairing link. Use it in Quiet's self-hosted server settings or pass it on standard input to `quiet sync connect -`. The CLI can then show the account and devices with `quiet sync status` and `quiet sync devices`.

## Persistence

Choose the metadata database and object store independently. The defaults are SQLite at `data/quiet-sync.sqlite3` and a local object store at `data/store/`. Keep the SQLite database and its journal files outside the object store. For PostgreSQL, create a dedicated database and grant the configured role permission to create and migrate tables.

For S3, create the bucket first and reserve a prefix for this instance. The service needs conditional writes with `If-None-Match: *`, reads including range requests, object metadata, deletions and listing under the prefix. Startup verifies these operations under `checks/`. Regular objects use unique, user-scoped keys under `objects/`. In versioned buckets, deleting an object can leave earlier versions behind.

Use a single instance directory even with remote backends. Only one process may manage a given database and store. Changing a path, URL, bucket or prefix does not copy existing data. Stop the server and back up the database and object store together before upgrading.

To apply migrations separately, stop the server and run `quiet-sync --config /path/to/config.toml migrate`. This command takes the same lock as `serve` and only accesses the database. Both commands reject unknown migration history or missing model columns.

When objects exist, startup checks the key and size of one stored object to catch an empty or incorrect mount. This is a limited check. Full recovery is still under development. The server stops if it detects unfinished uploads, deletions or exports that require recovery.

## Development

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
```

The default tests use temporary SQLite files, local storage, loopback identity providers and a Unix socket on Unix. The [manual CI workflow](.github/workflows/ci.yml) also tests PostgreSQL and an S3-compatible server across all four backend combinations. Run the optional tests only against fresh, disposable resources. Use separate databases for migration and authentication tests.

```sh
QUIET_SYNC_TEST_POSTGRES="$TEST_DATABASE_URL" cargo test --locked --test database -- --ignored
QUIET_SYNC_TEST_POSTGRES="$TEST_AUTH_DATABASE_URL" cargo test --locked --lib auth::accounts::tests::postgres_accounts -- --ignored --exact
QUIET_SYNC_TEST_POSTGRES="$TEST_AUTH_DATABASE_URL" cargo test --locked --test auth postgres -- --ignored --exact
QUIET_SYNC_TEST_CONFIG="$TEST_S3_CONFIG" cargo test --locked --lib storage::tests::s3_round_trip -- --ignored
QUIET_SYNC_TEST_CONFIG="$TEST_BACKEND_CONFIG" cargo test --locked --bin quiet-sync configured_backends_survive_restart -- --ignored
```

# quiet-sync

An open-source, self-hosted sync server for Quiet.md, built with Rust.

The current build initializes the metadata database and object store and serves operational endpoints. Login and note sync are still under development.

## Run locally

Use the stable Rust toolchain. Run the following commands from the repository root.

```sh
cp config.example.toml config.toml
cargo run --locked -- check-config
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

The default tests use temporary SQLite files and local storage. [CI](.github/workflows/ci.yml) also tests PostgreSQL and an S3-compatible server across all four backend combinations. Run the optional tests only against fresh, disposable resources. They modify the schema and remove test objects.

```sh
QUIET_SYNC_TEST_POSTGRES="$TEST_DATABASE_URL" cargo test --locked --test database -- --ignored
QUIET_SYNC_TEST_CONFIG="$TEST_S3_CONFIG" cargo test --locked --lib storage::tests::s3_round_trip -- --ignored
QUIET_SYNC_TEST_CONFIG="$TEST_BACKEND_CONFIG" cargo test --locked --bin quiet-sync configured_backends_survive_restart -- --ignored
```

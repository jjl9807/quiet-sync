# quiet-sync

An open-source, self-hosted sync server for Quiet.md, built with Rust.

The current build supports local and external accounts, device pairing, two-way library sync and live updates with Quiet 0.2.16. It targets Sync Protocol 4, object version 1 and library format 6. It also supports quotas, history, restore, trash, garbage collection, exports and account deletion. The server includes a web account center in English and Simplified Chinese.

## Run locally

To build from source, install stable Rust, Node.js 24 or later and npm. Cargo builds the web app and embeds it in the binary. The first build may download npm packages. Running the binary requires no Node.js installation or separate web server. Run the following commands from the repository root.

```sh
cp config.example.toml config.toml
cargo run --locked -- check-config
cargo run --locked -- account create alice
cargo run --locked -- serve
```

Open [the account center](http://127.0.0.1:8080/) and sign in as `alice`. Choose **Devices → Pair Device** to connect Quiet. **Profile** and **Sign-In & Security** let you update your details and manage sign-in methods.

`quiet-sync` defaults to `serve`. It locks the instance directory, applies embedded migrations and verifies object writes, reads and deletions before listening on `127.0.0.1:8080`. Stop it with Ctrl+C or SIGTERM. The lock file remains in place after shutdown and can be reused.

| Endpoint | Current behavior |
| --- | --- |
| `GET /health` | Returns 200 while the process is serving requests. |
| `GET /ready` | Returns 200 when the database and object store respond to read probes. Returns 503 on failure or a three-second timeout. |
| `GET /metrics` | Exposes build information only on the optional metrics listener. |

## Deployment

Run `docker compose up --build --wait` from the repository root to start [Docker Compose](deploy/docker/README.md#docker-compose). See also [docker run](deploy/docker/README.md#docker-run) and the [systemd service](deploy/systemd/README.md) for Linux. All examples use `/etc/quiet-sync/config.toml` and store instance data in `/var/lib/quiet-sync`. Run one server per instance and forward HTTP and WebSocket traffic from a TLS reverse proxy at the domain root.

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

Copy the one-time link from **Devices → Pair Device** or obtain it through the [authentication API](docs/authentication.md). Use it in Quiet's self-hosted server settings or pass it on standard input to `quiet sync connect -`. The CLI can then show the account and devices with `quiet sync status` and `quiet sync devices`.

## Sync a library

Pair both devices with the same account. On the first device, add a local folder to Quiet and enable sync. Skip the first command if the folder already appears in Quiet.

```sh
quiet folders add "$HOME/Documents/Notes"
quiet sync on Notes
quiet sync now Notes
```

On the second device, choose a new or empty destination for the remote library.

```sh
quiet sync list-remote
quiet sync clone Notes "$HOME/Documents/Notes"
```

After editing on either device, run `quiet sync now Notes` there and then on the other device to check the result. Quiet handles conflicts locally. The server accepts a new version only when its parent matches the current library head. A dropped live connection can catch up over HTTP.

Before switching accounts on the same computer, run `quiet sync logout`. Quiet 0.2.16 keeps the local files and turns off sync for those folders. Pairing directly with another account can leave the previous library ID attached locally and cause a `library_gone` warning on the next sync.

Forward WebSocket upgrades and allow request bodies of at least 32 MiB + 64 KiB at the reverse proxy. Preserve Quiet's JSON error responses and avoid logging authorization or WebSocket subprotocol headers. Only allow trusted browser origins in `server.allowed_origins`.

Files up to 32 MiB use a single blob. Larger files use 8 MiB chunks up to the configured file limit of 1 GiB or less. The server limits expanded snapshot metadata to 64 MiB, including repeated subtrees and path prefixes. If configured, `limits.max_upload_per_hour` counts uploaded object bytes including duplicates in each UTC hour and survives restarts.

## Manage data

In the account center, open **Storage** to check space usage and quota, move a library to the trash, restore it or delete it permanently. Open **Data & Privacy** to export active libraries as a ZIP file, optionally with history. Account deletion appears there when enabled by the operator.

Use Quiet to inspect cloud space, restore an earlier file as a new edit or copy all active libraries into a local directory. The version number comes from the history listing.

```sh
quiet sync space --json
quiet sync space Notes --history
quiet sync history Notes/readme.md
quiet sync restore Notes/readme.md 2
quiet sync export ./backup
```

The server keeps all versions by default. Set `data.history.mode = "tiered"` to keep progressively fewer versions as they age. The default tiers keep every version for seven days, then the last version of each UTC hour through day 30, each day through day 180 and each Monday-based week through day 365. Each library always keeps its current version. Manual history clearing accepts a whole library or a time cutoff. File-specific filters are rejected to preserve restorable snapshots.

Trashed libraries retain their history for `data.trash_days` (30 by default). Restoring a library preserves its last commit and sequence number. Permanent removal and history clearing drop references. Physical storage is released only after the last reference and upload protection have expired and deletion is confirmed.

```sh
quiet-sync account quota "$USER_ID"
quiet-sync account quota "$USER_ID" 10GiB
quiet-sync account quota "$USER_ID" unlimited
quiet-sync account quota "$USER_ID" inherit
quiet-sync gc --dry-run --user "$USER_ID"
quiet-sync gc --user "$USER_ID"
```

The default quota is unlimited. `inherit` uses `data.default_quota`, and `0B` blocks new bytes. Lowering a quota leaves existing data readable. Storage usage counts each object once per account across all libraries, including retained versions, trash and unpublished uploads. Uploads in progress reserve space. File listings show logical sizes and can count the same content more than once. The account's pending bytes are included in history.

Automatic maintenance runs at startup and every `data.gc_interval_hours` (six hours by default). Manual GC collects unreachable objects without pruning history or emptying trash. Omit `--user` to scan every account. A dry run reports candidate objects and bytes without changing any records or deleting files. Active exports and recently uploaded or reused objects remain protected. The default upload protection period is 24 hours.

Use `account disable` to suspend access and keep data. **Permanent deletion** requires `quiet-sync account delete "$USER_ID" --confirm`. Access is revoked immediately. The command reports `deleting` while cleanup is pending and `deleted` if it finishes immediately. Keep the service running to retry cleanup. Sign-in identities remain reserved until all data has been removed. Set `data.allow_account_deletion = false` to disable [self-service deletion](docs/authentication.md#web-requests).

## Persistence

Choose the metadata database and object store independently. The defaults are SQLite at `data/quiet-sync.sqlite3` and a local object store at `data/store/`. Keep the SQLite database and its journal files outside the object store. For PostgreSQL, create a dedicated database and grant the configured role permission to create and migrate tables.

For S3, create the bucket first and reserve a prefix for this instance. Grant conditional writes with `If-None-Match: *`, range reads, metadata, listing, deletion and multipart uploads. Startup probes a fresh key under `checks/`. Regular objects live under `objects/` and temporary archives under `exports/`. Permanent cleanup also requires listing object versions and deleting individual versions, even on an unversioned bucket. If the backend cannot confirm removal of all versions and delete markers, cleanup stays pending. Configure a bucket lifecycle rule to abort abandoned multipart uploads.

Use a single instance directory even with remote backends. Only one process may manage a given database and store. Changing a path, URL, bucket or prefix does not copy existing data. Stop the server and back up the database and object store together before upgrading.

To apply migrations separately, stop the server and run `quiet-sync --config /path/to/config.toml migrate`. This command takes the same lock as `serve` and only accesses the database. Both commands reject unknown migration history or missing model columns.

Startup samples one confirmed object to detect an empty or incorrect mount. Pending writes are checked at startup and retried in the background. An uncertain S3 write keeps its reservation until the server can verify the bytes or the client uploads the same object again. If an upload never becomes visible after account deletion has started, the reservation can block final cleanup. Check the provider's write records before intervening. The service retries unfinished deletions and rebuilds interrupted ZIP exports from the original pinned snapshots.

## Development

```sh
npm ci --prefix web
npm --prefix web run check
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
```

Cargo reuses installed dependencies in `web/node_modules` when current. Otherwise it installs the locked dependencies in its own build directory. For live UI editing, set `server.public_url` to `http://127.0.0.1:5173`, keep `server.listen` at `127.0.0.1:8080`, start the server and run `npm --prefix web run dev -- --host 127.0.0.1 --strictPort`. Open the port 5173 URL so the browser origin matches the configuration.

On Linux, the [Quiet interoperability test](tests/quiet.mjs) runs two unmodified Quiet 0.2.16 clients with separate home directories, session buses and keyrings. It interrupts the server during an upload and after a commit, then checks file contents, usage and account isolation. Install `quiet`, `dbus-daemon`, `gdbus` and `gnome-keyring-daemon` on your `PATH`.

```sh
cargo build --release --locked --bin quiet-sync
node --test tests/quiet.mjs
```

The test uses temporary SQLite and filesystem storage by default. To test other backends, set `QUIET_SYNC_TEST_BACKENDS` to a TOML file containing only database and storage settings. Use a fresh disposable database and bucket prefix for each run. Remote test data remains after the test exits.

Run the browser tests against the embedded app. Each test launches a server with a temporary instance directory and a loopback port. Set `QUIET_SYNC_BIN` to test another binary or `PLAYWRIGHT_CHROMIUM_EXECUTABLE` to use an installed Chrome executable and skip the browser download.

```sh
cargo build --locked --bin quiet-sync
cd web
npx playwright install chromium
npm run test:e2e
```

The default tests use temporary SQLite files, local storage, loopback identity providers and a Unix socket on Unix. The [manual CI workflow](.github/workflows/ci.yml) also tests PostgreSQL and Moto's S3 API across all four backend combinations, including versioned object deletion. Run the optional tests only against fresh, disposable resources. Use separate databases for migration and authentication tests.

```sh
QUIET_SYNC_TEST_POSTGRES="$TEST_DATABASE_URL" cargo test --locked --test database -- --ignored
QUIET_SYNC_TEST_POSTGRES="$TEST_AUTH_DATABASE_URL" cargo test --locked --lib auth::accounts::tests::postgres_accounts -- --ignored --exact
QUIET_SYNC_TEST_POSTGRES="$TEST_AUTH_DATABASE_URL" cargo test --locked --test auth postgres -- --ignored --exact
QUIET_SYNC_TEST_CONFIG="$TEST_S3_CONFIG" cargo test --locked --lib storage::tests::s3_round_trip -- --ignored
QUIET_SYNC_TEST_CONFIG="$TEST_S3_CONFIG" cargo test --locked --lib s3_redelivery -- --ignored
QUIET_SYNC_TEST_CONFIG="$TEST_S3_CONFIG" cargo test --locked --lib s3_purge -- --ignored --test-threads=1
QUIET_SYNC_TEST_CONFIG="$TEST_S3_CONFIG" cargo test --locked --lib multipart_round_trip -- --ignored
QUIET_SYNC_TEST_CONFIG="$TEST_BACKEND_CONFIG" cargo test --locked --bin quiet-sync configured_backends_survive_restart -- --ignored
QUIET_SYNC_TEST_CONFIG="$TEST_BACKEND_CONFIG" cargo test --locked --test sync configured -- --ignored --exact
```

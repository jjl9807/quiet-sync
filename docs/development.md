# Develop quiet-sync

Install stable Rust, Node.js 24 or later and npm. Run commands from the repository root. For a standalone release binary, follow [Build from source](deployment.md#build-from-source).

## Run the standard checks

```sh
npm ci --prefix web --ignore-scripts --no-audit --no-fund
npm --prefix web run check
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
```

The default tests use temporary SQLite databases, local object storage, loopback identity providers and a Unix socket on Unix. Cargo reuses up-to-date dependencies in `web/node_modules`. Otherwise it installs the locked dependencies in its own build directory.

## Work on the account center

For live editing, use a separate development configuration. Copy [config.example.toml](../config.example.toml) to `config.toml` in a fresh checkout. Set `server.public_url` to `http://127.0.0.1:5173` and keep `server.listen` at `127.0.0.1:8080`. Create a test account once and start the server.

```sh
cargo run --locked -- check-config
cargo run --locked -- account create alice
cargo run --locked -- serve
```

In another terminal, start Vite from the repository root.

```sh
npm --prefix web run dev -- --host 127.0.0.1 --strictPort
```

Open [the development site](http://127.0.0.1:5173/) so the browser origin matches the configuration. Vite forwards account requests to port 8080. To test the embedded app directly, restore the original public URL and rebuild the binary.

## Test with Quiet

The server accepts a commit only if the client's expected library head matches the current one. If another device has already committed changes, the server returns `409 head_moved`. Quiet reconciles edits locally. WebSocket notifications prompt other devices to fetch changes, and the client can catch up over HTTP after a disconnect.

On Linux, the [Quiet interoperability test](../tests/quiet.mjs) runs two unmodified Quiet 0.2.16 CLI clients with separate home directories, session buses and keyrings. It interrupts the server during an upload and after a commit, then checks file contents, usage and account isolation. Install `quiet`, `dbus-daemon`, `gdbus` and `gnome-keyring-daemon` on your `PATH`.

```sh
cargo build --release --locked --bin quiet-sync
node --test tests/quiet.mjs
```

The test uses temporary SQLite and filesystem storage by default. To test other backends, set `QUIET_SYNC_TEST_BACKENDS` to a TOML file containing only database and storage settings. Use a fresh disposable database and bucket prefix for each run. Remote test data remains after the test exits.

## Test in a browser

Run the browser tests against the embedded app. Each test launches a server with a temporary instance directory and a loopback port. Set `QUIET_SYNC_BIN` to test another binary or `PLAYWRIGHT_CHROMIUM_EXECUTABLE` to use an installed Chrome executable and skip the browser download.

```sh
cargo build --locked --bin quiet-sync
(cd web && npx playwright install chromium && npm run test:e2e)
```

## Test PostgreSQL and S3

The [manual CI workflow](../.github/workflows/ci.yml) also tests PostgreSQL and Moto's S3 API across all four backend combinations, including versioned object deletion. Run the optional tests only against fresh, disposable resources. Use separate databases for migration and authentication tests.

Set `TEST_DATABASE_URL` and `TEST_AUTH_DATABASE_URL` to PostgreSQL connection URLs. Set `TEST_S3_CONFIG` and `TEST_BACKEND_CONFIG` to paths to complete [server configuration files](configuration.md). The first must use S3, and the second selects the database and object store to test together.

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

## Publish a release

The [release workflow](../.github/workflows/release.yml) runs when you push a tag matching `v*.*.*`. The tag must be `v` followed by the exact Cargo version, such as `v0.1.0` or `v0.2.0-rc.1`, and must be a valid container tag. Update the workspace version and lockfile together. Check the [compatibility statement](../README.md#compatibility) before tagging.

1. The build job compiles `quiet-sync` for `x86_64-unknown-linux-gnu`, strips and compresses it with Zstandard, and generates release notes from the tagged history using [git-cliff](../cliff.toml).
2. The release job creates the GitHub Release with the notes, `quiet-sync-x86_64-unknown-linux-gnu.zst` and `SHA256SUMS`. Versions with a prerelease suffix become GitHub prereleases.
3. The image job downloads the published archive, verifies the checksum and supplies the executable, CA certificates and GCC runtime to the [Dockerfile](../Dockerfile) through the `runtime-files` build context. It pushes the exact Git tag to GHCR. Only the latest stable release also gets `latest`.

If image publication fails, rerun the failed job. It can rebuild the image from the existing release. On first publication, check the [package visibility](https://docs.github.com/en/packages/working-with-a-github-packages-registry/working-with-the-container-registry#pushing-container-images). New GHCR packages are private by default.

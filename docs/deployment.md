# Deploy quiet-sync

For a first installation, use the default SQLite database and local file storage. The server includes the account center and database migrations. Run one server per database and object store.

| Installation | Where to start | Instance data |
| --- | --- | --- |
| Docker | [Docker Compose](../deploy/docker/README.md#docker-compose) or [docker run](../deploy/docker/README.md#docker-run) | A named volume mounted at `/var/lib/quiet-sync` |
| Linux service | [Install with systemd](../deploy/systemd/README.md) | `/var/lib/quiet-sync` |
| Standalone binary | [Download a release](#download-a-release) or [build from source](#build-from-source) | `data/` beside `config.toml` by default |

If the server will sync more than one computer, decide on an [HTTPS address](#connect-other-devices) before pairing. A pairing link tells Quiet which server address to keep using.

## Download a release

The [GitHub releases](https://github.com/jjl9807/quiet-sync/releases) provide a Linux x86_64 binary for glibc systems. Download `quiet-sync-x86_64-unknown-linux-gnu.zst` and `SHA256SUMS` from the same release into a new directory. Install `zstd` and verify the download before unpacking it.

```sh
sha256sum --check SHA256SUMS
zstd -d quiet-sync-x86_64-unknown-linux-gnu.zst -o quiet-sync
chmod 0755 quiet-sync
./quiet-sync --version
```

For a new instance, save the [minimal configuration](configuration.md) as `config.toml` in that directory. Run `./quiet-sync check-config`, then `./quiet-sync account create alice` and `./quiet-sync serve`. For an existing installation, follow the [upgrade instructions](operations.md#upgrade-the-server).

## Build from source

Install stable Rust, Node.js 24 or later and npm. Cargo builds and embeds the web app. The first build may download npm packages. The resulting binary runs without Node.js.

For a new local instance, run these commands from the repository root. Keep an existing `config.toml` if you already have one.

```sh
cargo build --release --locked --bin quiet-sync
test -f config.toml || cp config.example.toml config.toml
./target/release/quiet-sync check-config
./target/release/quiet-sync account create alice
./target/release/quiet-sync serve
```

Enter a password when prompted. With the [example configuration](../config.example.toml), open [the account center](http://127.0.0.1:8080/) on the same computer and sign in as `alice`. Follow [Using Quiet](usage.md) to pair the app and sync a folder.

The binary looks for `config.toml` in the working directory. To use a different file, put `--config /path/to/config.toml` before the command. Running the binary without a command starts `serve`.

At startup, the server locks the instance directory, applies migrations and checks that it can write, read and delete objects. Stop it with Ctrl+C or SIGTERM. Leave the lock file in place for the next start.

## Connect other devices

A pairing link that starts with `http://127.0.0.1` points back to the device opening it. Give the server a hostname that all your devices can reach, such as `sync.example.com`, and use a TLS certificate they trust. HTTP is supported only for local use on loopback.

1. Set the public address to `https://sync.example.com`. For Compose, copy [.env.example](../.env.example) to `.env` if needed and set `QUIET_SYNC_PUBLIC_URL=https://sync.example.com`. For a standalone binary or systemd, edit `public_url` under `[server]` in `config.toml`.
2. Terminate TLS at a reverse proxy. Forward the entire site, including WebSocket connections, to the HTTP listener. With the proxy on the same host, the examples use `http://127.0.0.1:8080`. Quiet connects at the domain root, so a path such as `/sync` will not work.
3. Restart the service or run `docker compose up --force-recreate --wait` to apply changes. Open the HTTPS address on each computer and sign in. [Pair each device](usage.md#pair-quiet) with a fresh link from that address. If a computer is still connected to the old address, [disconnect it first](usage.md#switch-accounts-on-a-computer).

### Reverse proxy checklist

- Preserve the original host and browser `Origin`, cookies, authorization headers and Quiet headers. Pass through WebSocket upgrades and `Sec-WebSocket-Protocol` so other devices receive live updates.
- Accept request bodies of at least **32 MiB + 64 KiB**. A 33 MiB limit leaves room for framing. Preserve the server's status codes and JSON error bodies.
- Keep request bodies, cookies, authorization headers, WebSocket subprotocols, sign-in callback query strings and download links under `/v1/exports/` out of access logs.
- If the proxy forwards client addresses, configure it to replace untrusted forwarding headers. List only your proxies in [`server.trusted_proxies`](configuration.md#set-the-public-address) so sign-in rate limits can distinguish clients.

Check the public endpoint from another computer. Replace the sample hostname with yours. A successful readiness check returns HTTP 200. The status endpoint lets Quiet discover the server without signing in.

```sh
curl -fsS https://sync.example.com/ready
curl -fsS https://sync.example.com/v1/status
```

If sign-in fails, compare the browser address, including the port, with `server.public_url`. If edits arrive only after reconnecting, check WebSocket forwarding. If small notes sync but large attachments fail, check the proxy's request limit and the server's [file and upload limits](configuration.md#set-limits-and-retention).

## Plan storage

The default instance directory contains `quiet-sync.sqlite3` and `store/`. Keep the database and its journal files outside the object store. Even when both backends are remote, the server needs its own writable instance directory for the lock and local management socket.

You can switch either backend independently when setting up a new instance. Changing a path, URL, bucket or prefix on a running installation does not transfer existing data. [Back up the database and objects together](operations.md#back-up-and-restore-an-instance) before moving or upgrading a server.

### PostgreSQL

Create a dedicated database and grant the service account permission to create and migrate tables. Set the [database settings](configuration.md#database) and make the connection URL available to the server and management commands.

### S3-compatible storage

Create a bucket and reserve a prefix for this instance. Configure the [object store](configuration.md#object-store) and allow conditional writes with `If-None-Match: *`, range reads, metadata requests, listing, deletion and multipart uploads. Set a bucket lifecycle rule to abort abandoned multipart uploads.

The server writes a temporary object under `checks/` at startup. It keeps library content under `objects/` and temporary ZIP archives under `exports/`. Permanent cleanup requires permission to list object versions and delete individual versions, even for an unversioned bucket. Cleanup stays pending until the server can confirm removal of every version and delete marker.

The server can read synced content. Restrict access to the database, object store and backups, and configure encryption at rest in your storage environment.

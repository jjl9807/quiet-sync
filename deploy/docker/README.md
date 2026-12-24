# Run quiet-sync with Docker

Choose Docker Compose or `docker run`. Both examples use the `quiet-sync-data` volume by default. Stop the existing server before switching methods. Create the first account only on a fresh installation. Public registration is off by default.

## Docker Compose

Run these commands from the repository root. The [Compose file](../../docker-compose.yml) uses `ghcr.io/jjl9807/quiet-sync:latest`, the latest stable release for Linux amd64. The first command waits for the server to pass its `/ready` check.

```sh
docker compose up --wait
docker compose exec quiet-sync quiet-sync account create alice
```

Sign in to the [local account center](http://127.0.0.1:8080/) and [connect Quiet](../../docs/usage.md). For access from another computer, [configure HTTPS](#configuration) before pairing.

### Customize Compose

The defaults work without a `.env` file. To change them, copy [.env.example](../../.env.example) to `.env` in the repository root and edit the copy. Run `docker compose up --force-recreate --wait` to apply changes.

| Variable | Default | Purpose |
| --- | --- | --- |
| `QUIET_SYNC_IMAGE` | `ghcr.io/jjl9807/quiet-sync:latest` | Full image name and tag. To pin a version, use a [published tag](https://github.com/jjl9807/quiet-sync/releases) such as `ghcr.io/jjl9807/quiet-sync:v0.1.0`. |
| `QUIET_SYNC_PORT` | `8080` | Host port on `127.0.0.1` |
| `QUIET_SYNC_PUBLIC_URL` | `http://127.0.0.1:<host-port>` | Public origin for pairing and browser requests. Leave it empty to follow the host port. |
| `QUIET_SYNC_CONFIG` | `./deploy/docker/config.toml` | Host file mounted read-only at `/etc/quiet-sync/config.toml` |

For a custom configuration, set `QUIET_SYNC_CONFIG=./config.toml` and follow the [configuration instructions](#configuration). If the file references additional variables such as `${DATABASE_URL}`, explicitly pass them to the service under `environment` in the Compose file.

### Build from source

To use a local image with Compose, set `QUIET_SYNC_IMAGE=quiet-sync:local` in `.env`. Build it from the repository root and start the service.

```sh
docker build -t quiet-sync:local .
docker compose up --pull never --wait
```

### Check or stop the service

```sh
docker compose ps
docker compose logs quiet-sync
docker compose exec quiet-sync quiet-sync account list
```

Run `docker compose down` to stop the service and keep the data volume. Adding `--volumes` deletes it. A different Compose project name selects a different volume. When switching from `docker run`, Compose may warn that it did not create `quiet-sync-data`. Check that this is the intended volume before proceeding.

## Docker run

Use the latest stable image or replace `latest` with a published tag. To run a [local build](#build-from-source), use `quiet-sync:local` as the image name.

```sh
docker run --detach --name quiet-sync --restart unless-stopped --read-only \
  --publish 127.0.0.1:8080:8080 \
  --mount type=volume,src=quiet-sync-data,dst=/var/lib/quiet-sync \
  ghcr.io/jjl9807/quiet-sync:latest
```

The image checks `/ready` on port 8080. Once the container is healthy, create a local account.

```sh
docker ps --filter name=quiet-sync
docker exec -it quiet-sync quiet-sync account create alice
```

Sign in to the [local account center](http://127.0.0.1:8080/) and [pair Quiet](../../docs/usage.md#pair-quiet).

## Configuration

For a public deployment, set `QUIET_SYNC_PUBLIC_URL=https://sync.example.com` in the Compose `.env` file or pass it with `--env` before the image name in `docker run`. Replace the domain with the public origin used by your devices. Keep the host port on loopback and follow the [reverse proxy checklist](../../docs/deployment.md#reverse-proxy-checklist) for TLS, WebSocket upgrades and upload limits.

For additional settings, save a copy of the [container configuration](config.toml) as `config.toml` in the repository root and add sections from [config.example.toml](../../config.example.toml). For Compose, set `QUIET_SYNC_CONFIG=./config.toml` and run `docker compose run --rm quiet-sync check-config`. For `docker run`, validate the file with the same image you plan to deploy.

```sh
docker run --rm --read-only \
  --mount type=bind,src="$PWD/config.toml",dst=/etc/quiet-sync/config.toml,readonly \
  ghcr.io/jjl9807/quiet-sync:latest check-config
```

For `docker run`, add the same bind mount alongside the data volume in the server command. Keep `listen = "0.0.0.0:8080"` and `data_dir = "/var/lib/quiet-sync"` in the container. The bundled file reads `QUIET_SYNC_PUBLIC_URL` through [TOML substitution](../../docs/configuration.md#use-environment-variables). A custom file can use a literal public URL instead. Pass the same environment variables to validation and startup.

## Operations

The server and CLI run as UID and GID 10001. Keep the configuration file readable by this user. The named volume holds the SQLite database, object store, instance lock and local management socket. If you use a host directory instead, make it writable by this user.

For containers started with `docker run`, check the logs, configuration and accounts with these commands.

```sh
docker logs quiet-sync
docker exec quiet-sync quiet-sync check-config
docker exec quiet-sync quiet-sync account list
```

Before upgrading, run `docker compose stop` or `docker stop quiet-sync` and [back up the database and object store together](../../docs/operations.md#back-up-and-restore-an-instance). Keep the volume even when using PostgreSQL and S3. Startup applies embedded migrations automatically.

- For Compose with a published image, update `QUIET_SYNC_IMAGE` if you pinned a version, then run `docker compose pull` and `docker compose up --wait`.
- For Compose with a local image, [rebuild from source](#build-from-source) in the updated checkout.
- For `docker run`, remove the stopped container with `docker rm quiet-sync` and start the new image with the same volume and configuration.

## Runtime and diagnostics

The image uses BusyBox with glibc and includes a CA certificate bundle and `libgcc_s.so.1`. The health check uses BusyBox `wget` to probe `/ready` directly on the container's loopback interface.

For local source builds, only the runtime copy of `quiet-sync` is stripped. To keep the matching executable with symbols for profiling or crash analysis, export it alongside the image build from the same checkout and BuildKit cache. The export writes `target/docker-unstripped/quiet-sync` on the host.

```sh
docker build --target unstripped --output type=local,dest=target/docker-unstripped .
```

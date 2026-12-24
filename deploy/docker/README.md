# Run quiet-sync with Docker

Choose one of the following methods and run the commands from the repository root. Both use the same local image and the `quiet-sync-data` volume by default. Stop the existing server before switching methods. Public registration is off by default.

## Docker Compose

Use the [Compose file](../../docker-compose.yml) to build the image locally and wait for the server to pass its `/ready` check. Create the first account and sign in at [http://127.0.0.1:8080](http://127.0.0.1:8080).

```sh
docker compose up --build --wait
docker compose exec quiet-sync quiet-sync account create alice
```

If `quiet-sync:local` is already built or loaded, use `docker compose up --no-build --wait`. Set any of the following variables in a `.env` file at the repository root. After editing the configuration, run `docker compose up --force-recreate --wait`.

| Variable | Default | Purpose |
| --- | --- | --- |
| `QUIET_SYNC_PORT` | `8080` | Host port on `127.0.0.1` |
| `QUIET_SYNC_PUBLIC_URL` | `http://127.0.0.1:<host-port>` | Public origin used for pairing and browser requests |
| `QUIET_SYNC_CONFIG` | `./deploy/docker/config.toml` | Host file mounted read-only at `/etc/quiet-sync/config.toml` |

For a custom configuration, set `QUIET_SYNC_CONFIG=./config.toml` and follow the [configuration instructions](#configuration). If the file references additional variables such as `${DATABASE_URL}`, explicitly pass them to the service under `environment` in the Compose file.

```sh
docker compose ps
docker compose logs quiet-sync
docker compose exec quiet-sync quiet-sync account list
docker compose down
```

`docker compose down` keeps the data volume. Adding `--volumes` deletes it. A different Compose project name selects a different volume. When switching from `docker run`, Compose may warn that it did not create `quiet-sync-data`. Check that this is the intended volume before proceeding.

## Docker run

Build the image with Docker BuildKit and start the server.

```sh
docker build -t quiet-sync:local .
docker run --detach --name quiet-sync --restart unless-stopped --read-only \
  --publish 127.0.0.1:8080:8080 \
  --mount type=volume,src=quiet-sync-data,dst=/var/lib/quiet-sync \
  quiet-sync:local
```

The image checks `/ready` on port 8080. Once the container is healthy, create a local account and sign in at [http://127.0.0.1:8080](http://127.0.0.1:8080).

```sh
docker ps --filter name=quiet-sync
docker exec -it quiet-sync quiet-sync account create alice
```

## Runtime and diagnostics

The image uses BusyBox with glibc and includes the CA certificate bundle and `libgcc_s.so.1` from the Rust build stage. The health check uses BusyBox `wget` to probe `/ready` directly on the container's loopback interface.

Only the runtime copy of `quiet-sync` is stripped. To keep the matching executable with symbols for profiling or crash analysis, export it alongside the image build from the same checkout and BuildKit cache. The export writes `target/docker-unstripped/quiet-sync` on the host.

```sh
docker build --target unstripped --output type=local,dest=target/docker-unstripped .
```

## Configuration

For a public deployment, set `QUIET_SYNC_PUBLIC_URL=https://sync.example.com` in the Compose `.env` file or pass it with `--env` before the image name in `docker run`. Replace the domain with the public origin used by your devices. Terminate TLS at a reverse proxy on the host, forward WebSocket upgrades and allow request bodies of at least 32 MiB + 64 KiB. The host port stays on loopback.

For additional settings, save a copy of the [container configuration](config.toml) as `config.toml` in the repository root and add sections from [config.example.toml](../../config.example.toml). Validate the file with the image before starting the server.

```sh
docker run --rm --read-only \
  --mount type=bind,src="$PWD/config.toml",dst=/etc/quiet-sync/config.toml,readonly \
  quiet-sync:local check-config
```

For `docker run`, add the same bind mount alongside the data volume in the server command. Keep `listen = "0.0.0.0:8080"` and `data_dir = "/var/lib/quiet-sync"` in the container. The bundled file reads `QUIET_SYNC_PUBLIC_URL` through [TOML substitution](../../README.md#configuration). A custom file can use a literal public URL instead. Pass the same environment variables to validation and startup.

## Operations

The server and CLI run as UID and GID 10001. Keep the configuration file readable by this user. The named volume holds the SQLite database, object store, instance lock and local management socket. If you use a host directory instead, make it writable by this user.

For containers started with `docker run`, use the following commands.

```sh
docker logs quiet-sync
docker exec quiet-sync quiet-sync check-config
docker exec quiet-sync quiet-sync account list
docker stop quiet-sync
```

Before upgrading, stop the server and [back up the database and object store together](../../README.md#persistence). For Compose, run `docker compose up --build --wait` from the updated checkout. For `docker run`, remove the stopped container with `docker rm quiet-sync` and start the new image with the same volume and configuration. Keep the volume even when using PostgreSQL and S3. Startup applies embedded migrations automatically.

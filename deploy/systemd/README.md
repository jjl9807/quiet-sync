# Run quiet-sync with systemd

For a new installation, run these commands from the repository root with the [build prerequisites](../../docs/deployment.md#build-from-source) installed.

```sh
cargo build --release --locked --bin quiet-sync
sudo useradd --system --user-group --home-dir /var/lib/quiet-sync --no-create-home --shell /usr/sbin/nologin quiet-sync
sudo install -D -m 0755 target/release/quiet-sync /usr/local/bin/quiet-sync
sudo install -d -o root -g quiet-sync -m 0750 /etc/quiet-sync
sudo install -o root -g quiet-sync -m 0640 config.example.toml /etc/quiet-sync/config.toml
sudo install -m 0644 deploy/systemd/quiet-sync.service /etc/systemd/system/quiet-sync.service
sudoedit /etc/quiet-sync/config.toml
```

Edit the existing `[server]` section. Replace the example domain with your HTTPS origin and [configure the reverse proxy](../../docs/deployment.md#reverse-proxy-checklist) to forward HTTP and WebSocket requests at the domain root to `127.0.0.1:8080`.

```toml
[server]
public_url = "https://sync.example.com"
listen = "127.0.0.1:8080"
data_dir = "/var/lib/quiet-sync"
```

If your configuration contains `${NAME}` placeholders, [set up the environment file](#use-environment-variables) before running the next commands.

systemd creates `/var/lib/quiet-sync` for the service account on first start. This directory stays writable with `ProtectSystem=strict`. Keep the SQLite database, object store and instance lock there.

```sh
sudo -u quiet-sync /usr/local/bin/quiet-sync --config /etc/quiet-sync/config.toml check-config
sudo systemctl daemon-reload
sudo systemctl enable --now quiet-sync.service
curl -fsS --retry 15 --retry-delay 1 --retry-connrefused http://127.0.0.1:8080/ready
```

Public registration is off by default. Create the first account as the service user so the CLI can reach the running server through `/var/lib/quiet-sync/quiet-sync.sock`.

```sh
sudo -u quiet-sync /usr/local/bin/quiet-sync --config /etc/quiet-sync/config.toml account create alice
```

Sign in at your HTTPS address and [connect Quiet](../../docs/usage.md#pair-quiet).

## Use environment variables

If the configuration uses [environment variables](../../docs/configuration.md#use-environment-variables), put the corresponding `NAME=value` lines in `/etc/quiet-sync/quiet-sync.env` before validation and startup. Keep this optional file owned by root with mode `0600`. Run CLI commands with the same environment file. Replace `account list` in this example with `check-config` or `account create alice` as needed.

```sh
sudo systemd-run --pty --uid=quiet-sync --property=EnvironmentFile=/etc/quiet-sync/quiet-sync.env /usr/local/bin/quiet-sync --config /etc/quiet-sync/config.toml account list
```

## Operations

Use `sudo journalctl -u quiet-sync.service` to inspect logs. Restart the service after configuration changes. Before upgrading, run `sudo systemctl stop quiet-sync.service` and [back up the database and object store together](../../docs/operations.md#back-up-and-restore-an-instance). Replace the binary and start the service again to apply embedded migrations.

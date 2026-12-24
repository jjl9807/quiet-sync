# quiet-sync

An open-source, self-hosted sync server for Quiet.md, built with Rust.

The current build validates deployment settings and serves operational endpoints. Database access, object storage, login and note sync are still under development.

## Run locally

Use the stable Rust toolchain. Run the following commands from the repository root.

```sh
cp config.example.toml config.toml
cargo run --locked -- check-config
cargo run --locked -- serve
```

`quiet-sync` defaults to `serve`. It creates the instance directory, holds an exclusive lock on `quiet-sync.lock` and listens on `127.0.0.1:8080` by default. Stop it with Ctrl+C or SIGTERM. The lock file remains in place after shutdown and can be reused.

| Endpoint | Current behavior |
| --- | --- |
| `GET /health` | Returns 200 while the process is serving requests. |
| `GET /ready` | Returns 503 until sync is available. |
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

## Development

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
```

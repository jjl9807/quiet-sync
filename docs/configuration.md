# Configuration

quiet-sync reads `config.toml` from the working directory by default. Only `server.public_url` is required. Use this file to try quiet-sync on your own computer.

```toml
[server]
public_url = "http://127.0.0.1:8080"
```

The account center and sync API will be available on this computer only. Data lives in `./data` next to the file. Public registration is closed. For containers, use the [Docker configuration](../deploy/docker/README.md#configuration) to listen on the container network and write to the mounted volume.

See [config.example.toml](../config.example.toml) for a commented template. Run `quiet-sync --config /path/to/config.toml check-config` to catch unknown fields, invalid values and path conflicts. The check creates no files, takes no lock and cannot verify remote credentials or connectivity. Restart the server to apply changes.

## Set the public address

In `[server]`, set `public_url` to the exact origin people open in their browser. quiet-sync uses it for pairing links and sign-in callbacks. Behind a [reverse proxy](deployment.md#reverse-proxy-checklist), this might be `https://sync.example.com` while `listen` stays at `127.0.0.1:8080`.

| Setting | Default | Purpose |
| --- | --- | --- |
| `public_url` | Required | HTTPS origin with an optional port. HTTP works only on loopback addresses and `localhost`. |
| `listen` | `"127.0.0.1:8080"` | IP address and port for the HTTP listener. |
| `allowed_origins` | `["https://app.quiet.md"]` | Additional browser origins allowed to call the Quiet sync API. Use `[]` for same-origin access only. |
| `trusted_proxies` | `[]` | Proxy IP addresses or CIDR ranges trusted to supply `X-Forwarded-For` for sign-in rate limits. |
| `data_dir` | `"data"` | Writable directory for this instance, relative to the directory containing the selected configuration file. |

Origins contain only a scheme, host and optional port. Paths and wildcards are invalid. The account center and export downloads remain same-origin even if you allow additional sync origins.

## Choose where to store data

The database holds accounts and library metadata. The object store holds file content and export archives. Choose each backend independently. Changing a backend or path does not migrate existing data. Before moving an instance, [back up the database and object store together](operations.md#back-up-and-restore-an-instance).

### Database

In `[database]`, `pool_size` limits connections to either backend. It defaults to `4` and accepts integers from 1 to 65535.

| `backend` | Settings |
| --- | --- |
| `"sqlite"` (default) | `path` defaults to `"quiet-sync.sqlite3"`. Use a persistent file. |
| `"postgresql"` | Remove `path` and set `url = "${DATABASE_URL}"`. Use a `postgres://` or `postgresql://` URL with a host and database name. |

### Object store

In `[storage]`, the default `backend = "fs"` stores objects in `root = "store"`. Relative values of `database.path` and `storage.root` start at `server.data_dir`. Keep the configuration, instance lock, local socket, SQLite database and its journal files outside the object store.

For S3-compatible storage, create a bucket, remove `root` and set `backend = "s3"`. Supply `endpoint`, `region`, `bucket`, `access_key_id` and `secret_access_key`. Use an HTTP(S) endpoint without credentials, query or fragment. Add `session_token` for temporary credentials.

Give each instance a dedicated relative `prefix` (default `"quiet-sync/"`). Keep the bucket name separate from the prefix. Set `path_style = false` if your service expects the bucket name in the hostname. The default is `true`.

## Use environment variables

Use `${NAME}` in TOML strings and string array entries to read values from the process environment. For example, `client_secret = "${OIDC_CLIENT_SECRET}"` keeps the secret out of the file. Keep credentials out of version control. Supply the same variables to the server and to any commands that read this configuration. With Compose, pass them to the service under `environment`.

quiet-sync expands strings once after parsing TOML. A missing variable fails validation. Write `$$` for a literal dollar sign. Keep booleans and integers as native TOML values, such as `enabled = true` and `pool_size = 4`.

## Choose who can sign in

By default, `[auth.password]` allows password sign-in (`enabled = true`) and keeps registration closed (`allow_registration = false`). Set `allow_registration = true` to let people register in the account center. This setting only applies when password sign-in is enabled.

External providers have their own registration policy. For each provider, add a `[[auth.providers]]` block using the [examples](../config.example.toml). Set `name` for display, choose a unique, stable `id` and supply `client_id` and `client_secret`. The ID defaults to the name and accepts ASCII letters, digits, hyphens and underscores. Register `<public_url>/auth/callback/<id>` at the provider.

| `type` | Required provider settings | `scopes` |
| --- | --- | --- |
| `"oidc"` | Set `issuer` exactly as published, including any trailing slash. | Defaults to `["openid"]` and must include `openid`. |
| `"oauth2"` | Set `authorization_url`, `token_url`, `userinfo_url` and `user_id_pointer`. The pointer selects a stable string or integer ID from the user info response, for example `"/id"`. | Defaults to `[]`. |

Use HTTPS for all provider URLs. Providers are enabled by default. Setting `enabled = false` hides a provider and reserves its ID. Keep at least one sign-in method enabled.

**By default, signing in with a new external identity creates a new account.** This applies even when password registration is closed or an email address matches an existing account. To restrict access to existing accounts, change `provisioning` from `"auto_create"` to `"bind_only"`. [Link identities](operations.md#bind-an-external-identity-before-first-sign-in) before disabling the last alternative sign-in method.

### Session and pairing lifetimes

| Setting in `[auth]` | Default | Applies to |
| --- | --- | --- |
| `web_session_hours` | `168` | Account center session lifetime in hours. |
| `device_idle_days` | `90` | Days of inactivity before a device session expires. |
| `pair_code_minutes` | `10` | Lifetime of a one-time [pairing link](usage.md#pair-quiet) in minutes. Personal keys stay valid until rotated or revoked. |

## Set limits and retention

Write sizes as quoted whole numbers followed immediately by a case-sensitive unit, such as `"500MB"` or `"10GiB"`. Use `B`, decimal `KB` through `TB`, or binary `KiB` through `TiB`. Sizes, counts and durations must be positive, except that `default_quota` also accepts `"0B"`. Omit settings marked unlimited to leave them uncapped.

| Setting in `[limits]` | Default | Applies to |
| --- | --- | --- |
| `max_file_size` | `"1GiB"` | Maximum size of a single file. The upper bound is 1 GiB. |
| `max_files_per_library` | Unlimited | File count per library. |
| `max_upload_per_hour` | Unlimited | Uploaded object bytes per account, including duplicates. The counter resets on each UTC hour and survives restarts. |

Quiet sends each file up to 32 MiB as a single object and splits larger files into 8 MiB chunks. The server also limits expanded snapshot metadata to 64 MiB per library version, counting repeated subtrees and path prefixes. These limits apply independently of the configured file size.

| Setting in `[data]` | Default | Applies to |
| --- | --- | --- |
| `default_quota` | Unlimited | Storage per account that inherits the server quota. `"0B"` blocks new bytes. |
| `trash_days` | `30` | Days to restore a trashed library. |
| `upload_protection_hours` | `24` | Time before garbage collection can remove unreferenced uploads. |
| `gc_interval_hours` | `6` | Interval between automatic maintenance runs. |
| `max_export_size` | `"10GiB"` | Maximum size of a generated ZIP archive. |
| `export_ttl_hours` | `24` | Time a completed archive remains available. |
| `allow_account_deletion` | `true` | Lets users delete their own account in the account center. |

In `[data.history]`, `mode = "forever"` keeps every version by default. Set `mode = "tiered"` to reduce the number of older versions. Only tiered mode accepts the four settings below. Each value is an age in days, and the values must increase strictly.

| Setting | Default | Versions kept through this age |
| --- | --- | --- |
| `full_days` | `7` | Every version |
| `hourly_until_days` | `30` | Last version of each UTC hour |
| `daily_until_days` | `180` | Last version of each UTC day |
| `weekly_until_days` | `365` | Last version of each UTC week starting Monday |

Each library keeps its current version regardless of age. See [quota overrides](operations.md#set-a-storage-quota), [history cleanup](operations.md#manage-history-and-trash) and [garbage collection](operations.md#reclaim-storage).

## Logs and metrics

In `[observability]`, set `log_level` to `"error"`, `"warn"`, `"info"` (default), `"debug"` or `"trace"`. Logs go to standard error in `log_format = "text"` by default. Choose `"json"` for structured logs.

Metrics are disabled by default. Set `metrics_listen = "127.0.0.1:9090"` to expose Prometheus build information at `/metrics` on a separate listener. Its address must not conflict with `server.listen`.

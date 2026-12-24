# Operate a quiet-sync server

Use the `quiet-sync` binary on the server to manage accounts, storage and maintenance. To pair a device, restore a file or export your libraries, see [Using Quiet](usage.md).

## Run an operator command

Use the same configuration, environment variables and instance directory as the service. The examples assume `quiet-sync` is on your `PATH` and `config.toml` is in the working directory. If you built from source, use `./target/release/quiet-sync` from the repository root. Adjust the command for your [deployment](deployment.md).

| Installation | Command |
| --- | --- |
| Local binary | `quiet-sync account list` |
| [Docker Compose](../deploy/docker/README.md) | `docker compose exec quiet-sync quiet-sync account list` |
| [systemd](../deploy/systemd/README.md) | `sudo -u quiet-sync /usr/local/bin/quiet-sync --config /etc/quiet-sync/config.toml account list` |

On Unix, run the CLI as the same operating system user as the service. While the server is running, it handles `account` and `gc` commands through `quiet-sync.sock` in the instance directory. On other platforms, stop the server first.

With the server stopped, the CLI takes the instance lock and opens the database directly. Even `account list` can apply pending migrations. An offline `gc --dry-run` skips migrations. Run only one server per database and object store, even with remote backends. The lock file stays in place after shutdown and can be reused.

## Create an account

Public registration is off by default. To create a local account, run `quiet-sync account create alice`. With the Compose service running, use `docker compose exec quiet-sync quiet-sync account create alice`.

Enter the password twice when prompted. The terminal hides your input. For automation, the CLI reads one line from standard input. Use `docker compose exec -T` when piping a password into the container.

Account commands return JSON. Save the `user_id` from `account create` or look it up with `account list`. Set `USER_ID` to this stable ID for the commands below.

### Bind an external identity before first sign-in

If password sign-in is disabled and every provider uses `bind_only`, create a passwordless account with `quiet-sync account create --external-only`. Set `USER_ID` to the returned ID. For someone who already has an account, use their existing ID.

Replace `work` with the [configured provider ID](configuration.md#choose-who-can-sign-in). Set `SUBJECT` to the provider's exact OIDC `sub` or the OAuth 2.0 user ID selected by `user_id_pointer`.

```sh
quiet-sync account bind "$USER_ID" work "$SUBJECT"
```

With `auto_create`, a new external identity creates a separate account even if the email address matches. To keep an existing account, bind the identity before its first sign-in. Users can also sign in to the existing account and add the provider in the account center.

### Reset a password or revoke access

Disabling an account at the identity provider leaves existing quiet-sync sessions active. To suspend access immediately while keeping the user's data, disable the account on this server.

| Command | Effect |
| --- | --- |
| `quiet-sync account reset-password "$USER_ID"` | Changes the local password and signs out all web sessions. Paired devices stay connected. |
| `quiet-sync account disable "$USER_ID"` | Blocks sign-in and revokes web and device sessions, pairing credentials and export download links. |
| `quiet-sync account enable "$USER_ID"` | Restores sign-in. Users need to pair their devices again. |

## Set a storage quota

Run `quiet-sync account quota "$USER_ID"` to see the effective limit and usage in bytes. Add a value to change the limit, for example `quiet-sync account quota "$USER_ID" 10GiB`.

| Value | Behavior |
| --- | --- |
| `inherit` | Follow `data.default_quota`. New accounts inherit this setting, which defaults to unlimited. |
| `unlimited` | Remove the limit for this account even if the server has a default quota. |
| `10GiB` | Set a fixed limit. Lowering the limit leaves existing data readable. |
| `0B` | Block new bytes while allowing reuse of stored objects. |

The server counts each object once per account across all libraries. File listings show logical sizes and can count shared content more than once. Uploads in progress reserve space. The quota applies to `used_bytes` plus `reserved_bytes`. A null `quota_bytes` value means unlimited.

`current_bytes` measures the space used by the latest versions of active libraries. History is `used_bytes` minus `current_bytes`. It includes retained versions, trash and unpublished uploads, so `pending_bytes` already counts toward history.

## Manage history and trash

By default, quiet-sync keeps every version. Set `data.history.mode = "tiered"` to keep fewer versions as they age. The [default tiers](configuration.md#set-limits-and-retention) keep every version for seven days, then the last version of each hour through day 30, each day through day 180 and each week through day 365. Periods use UTC and weeks start on Monday. Pruning always preserves the current version.

Users can clear a library's entire history or just versions older than a cutoff. The server rejects file-specific filters so retained snapshots remain restorable. A library in the trash keeps its history until permanent removal. The default recovery window is 30 days (`data.trash_days`). Restoring the library preserves its last commit and sequence number.

## Reclaim storage

Automatic maintenance runs at startup and every six hours by default (`data.gc_interval_hours`). It prunes history, removes expired trash and collects unreferenced objects. Manual garbage collection skips history pruning and trash expiration.

Preview the eligible object count and bytes for one account. Omit `--user "$USER_ID"` to scan all accounts.

```sh
quiet-sync gc --dry-run --user "$USER_ID"
```

The preview leaves records and files unchanged. To collect the eligible objects, run `quiet-sync gc --user "$USER_ID"`.

If usage stays high after clearing history or deleting a library, other snapshots and active exports may still reference the same objects. Newly uploaded or reused objects also have a protection period of 24 hours by default. Usage falls only after the store confirms deletion.

## Delete an account permanently

**Account deletion is irreversible.** Verify the ID with `quiet-sync account list` before running `quiet-sync account delete "$USER_ID" --confirm`. To disable self-service deletion while retaining this operator command, set `data.allow_account_deletion = false`.

Access ends immediately. The command reports `deleted` if cleanup completes or `deleting` if work remains. Keep the server running so it can retry. Sign-in identities remain reserved until cleanup finishes.

## Check server health

Use `curl -fsS http://127.0.0.1:8080/ready` to check the default local endpoint. For a failed probe, inspect stderr, `docker compose logs quiet-sync` or `journalctl -u quiet-sync.service`.

| Request | What it checks |
| --- | --- |
| `GET /health` | Returns 200 while the server can respond to HTTP requests. |
| `GET /ready` | Returns 200 when both database and object store read probes succeed. A failure or three-second timeout returns 503. |
| `GET /metrics` | Reports build information only. Available on the separate `observability.metrics_listen` listener when enabled. |

## Back up and restore an instance

**Stop all writes for the entire backup.** A user's ZIP export contains library data only. Restoring the service requires a matching database, object store and configuration.

1. Stop the server with Ctrl+C, SIGTERM, `docker compose stop quiet-sync` or `sudo systemctl stop quiet-sync.service`. Wait for shutdown and any operator commands to finish. Keep maintenance jobs stopped.
2. Copy the SQLite database and any accompanying journal or WAL files, or take a backup of the PostgreSQL database. Save the complete filesystem store or S3 prefix, including export archives, from the same point in time.
3. Save the configuration, required environment values and server version alongside the backup. Protect the backup as you would the live data and credentials. With the default Compose setup, the database and store share the `quiet-sync-data` volume. The configuration lives outside it.

To restore, copy the matching database and object store into an isolated environment. Point the saved configuration at the restored copies. Check paths, credentials, file ownership and the S3 prefix before starting the original server version. Changing a path or URL does not move data.

Verify `/ready`, list the expected accounts and check that current files and retained versions can be read before reopening access. Startup tests object writes, reads and deletions and checks the size of one confirmed object if available. The startup check alone cannot verify every restored object.

## Upgrade the server

Stop the service and [take a backup](#back-up-and-restore-an-instance) before running the new binary or image against the instance. Validate the configuration with `quiet-sync check-config`. This check makes no network requests and cannot verify backend access.

Start the updated service with the same configuration and data. Startup applies embedded database migrations automatically. To apply them separately while stopped, run `quiet-sync migrate`. It takes the instance lock and accesses only the database. Both startup and migration reject incompatible migration history or missing model columns.

Check readiness and the service logs. If you need to roll back, restore the matching pre-upgrade backup with the previous version.

## Recover after an interruption

The server checks pending uploads at startup, retries unfinished deletions and rebuilds interrupted ZIP exports from their original snapshots. If an S3 write has an uncertain outcome, the server keeps the reservation until it can verify the bytes or the client uploads the same object again.

If account deletion stalls, check the provider's write records for uploads that never became visible. An unresolved reservation can block cleanup. Also check [S3 permissions](deployment.md#s3-compatible-storage) for listing and deleting object versions and delete markers. Cleanup stays pending until the provider confirms removal.

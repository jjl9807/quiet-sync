# Authentication API

Use this reference to automate account and device management. To connect the desktop app, follow [Pair Quiet](usage.md#pair-quiet).

The account center uses a same-origin web session for `/api` requests. Quiet uses a separate device token for authenticated `/v1` requests. Both identify one account by its stable user ID.

## Obtain a pairing link

The following example signs in to an existing [local account](operations.md#create-an-account), approves a single pairing operation and passes the resulting link to the [Quiet CLI](quiet-cli.md). Run it on the computer you want to connect. Set `origin` to the configured public URL without a trailing slash and replace `alice` with your username. Python reads the password from the terminal.

```sh
python3 - <<'PY' | quiet sync connect -
import getpass
import http.cookiejar
import json
import urllib.request

origin = "http://127.0.0.1:8080"
client = urllib.request.build_opener(
    urllib.request.HTTPCookieProcessor(http.cookiejar.CookieJar())
)

def post(path, **fields):
    request = urllib.request.Request(
        origin + path,
        data=json.dumps(fields).encode(),
        headers={"Content-Type": "application/json", "Origin": origin, "X-Quiet-Sync": "1"},
    )
    with client.open(request) as response:
        return json.load(response)

password = getpass.getpass()
post("/api/auth/login", username="alice", password=password)
try:
    post("/api/auth/reauth", password=password, operation="pair")
    print(post("/api/pair")["link"])
finally:
    post("/api/auth/logout")
PY
```

Web logout leaves the new device session active. A one-time link expires after ten minutes by default. A personal key works until rotated or revoked. Treat both the link and its QR code as credentials.

## Web requests

Send JSON with `Content-Type: application/json`. Every `/api` write requires `Origin` matching the configured public origin and `X-Quiet-Sync: 1`. Keep the HTTP-only session cookie set by login, registration or the external callback. HTTPS deployments use `__Host-quiet_session`. Loopback HTTP uses `quiet_session`.

| Method and path | Request or result |
| --- | --- |
| `GET /api/auth/methods` | Enabled password and registration flags and available providers |
| `POST /api/auth/register` | `username`, `password` and optional `email`. Creates a session if public registration is enabled. |
| `POST /api/auth/login` | Case-sensitive `username` and `password` |
| `POST /api/auth/logout` | Ends this web session |
| `GET /api/account` | Profile, username, enabled external identities, personal key rotation time and `allow_account_deletion` |
| `PATCH /api/account` | Update `name`, `email` or `picture`. Use an empty string to clear a field. Pictures require HTTPS URLs. |
| `POST /api/account/password` | `old_password` and `new_password`. A change or CLI reset revokes all web sessions. |
| `POST /api/auth/reauth` | Current `password` and one `operation` from the table below |
| `GET /api/devices` | Active device sessions and a summary grouped by device ID |
| `DELETE /api/sessions/{id}` | Revoke one device session |
| `DELETE /api/devices/{id}` | Revoke all sessions for one device |
| `DELETE /api/devices` | Revoke all devices for this account |
| `GET /api/space` | Account usage and per-library storage summaries |
| `GET /api/space/overview` | Account usage, active libraries and restorable trash in one snapshot. Both web space endpoints return `null` for an unlimited quota. |
| `GET /api/libraries` | Active libraries. Pass `?deleted=1` to list recoverable libraries. |
| `DELETE /api/libraries/{id}` | Move a library to the trash |
| `POST /api/libraries/{id}/undelete` | Restore a trashed library before its purge deadline |
| `POST /api/libraries/{id}/purge` | Permanently remove a trashed library |
| `POST /api/exports` | Start an [export](#download-an-export) or reuse the current job |
| `GET /api/exports` | Recent export jobs |
| `GET /api/exports/{id}` | Job details and a fresh download link when ready |

Reauthentication approves one operation for the current session for up to five minutes. A new approval replaces the earlier one. Pending approvals and external authorization flows expire on restart.

| Operation | Next request |
| --- | --- |
| `pair` | `POST /api/pair` returns `code`, `link`, `expires` in Unix milliseconds and `qr_svg`. |
| `rotate_key` | `POST /api/pair/key` issues or replaces the personal key, invalidates outstanding codes and returns `key`, `link` and `qr_svg` once. Existing devices stay connected. |
| `bind` | `POST /api/auth/start/{provider}` with `{"action":"bind"}` starts linking a new identity to this account. |
| `unbind` | `DELETE /api/account/identities` takes `provider` and `subject`. The account must retain an enabled login method. |
| `delete_account` | `DELETE /api/account` with `{"confirm":true}` revokes all access and queues permanent deletion when enabled. Device tokens cannot authorize this operation. |

## Download an export

Send `{"history":true}` to `POST /api/exports` or use `false` for the current files only. An optional `tz_offset` gives the local offset from UTC in minutes. A successful response returns HTTP 202 and a job ID. The server captures the names and versions of active libraries when the job starts. History includes added and changed files between retained versions. Each archive has a separate size limit of `data.max_export_size` and expires `data.export_ttl_hours` after completion.

Poll `GET /api/exports/{id}` until the status changes from `running`. When ready, open the returned `url` in the owner's signed-in browser. Each new detail request replaces the previous link. Quiet devices use `/v1/me/export` and `/v1/me/export/{id}` for the same jobs.

The initial link redirects to `/exports/download` and sets a ten-minute browser cookie. Opening the link does not consume it. If signed out, sign in as the owner in the same tab to return to the confirmation page. The owner confirms the download with a same-origin form containing a one-time value bound to the web session. Only the first successful POST can download the ZIP. Request a fresh link if the transfer is interrupted. Exclude paths under `/v1/exports/` from proxy logs.

## External authorization

Send `POST /api/auth/start/{provider}` using the configured provider ID. Use `{"action":"login"}` to sign in. To approve an operation with an identity already bound to the current account, use a request such as `{"action":"reauth","operation":"pair"}`.

Navigate the same browser to the returned `url`. Keep the temporary flow cookie. The provider returns the browser to `GET /auth/callback/{provider}`, which validates the authorization response and redirects to `/auth/complete` or `/auth/failed`. A binding or reauthentication must finish in the original web session. Exclude callback query strings, cookies, request bodies and authorization headers from reverse proxy logs.

## Quiet devices

`GET /v1/status` supports anonymous discovery. Send `Quiet-Protocol: 4` when exchanging a secret at `POST /v1/auth/pair` with `secret`, `device_id`, `device_name` and `platform`. Subsequent requests also require `Authorization: Bearer <token>`. The [browser origin allowlist](configuration.md#set-the-public-address) applies to Quiet routes except export downloads.

Use `GET /v1/me` and `GET /v1/sessions` to inspect the current account and its devices. Protocol 4 requires integer limits, so the response represents unlimited values as `9007199254740991`. Configuration and database values retain their unlimited semantics.

Use `POST /v1/pair` to add a device and `POST /v1/selfhost/key` to rotate the personal key. Revoke one session with `DELETE /v1/sessions/{id}`, a device with `DELETE /v1/sessions?device={device_id}`, or all device sessions with `DELETE /v1/sessions`. `POST /v1/auth/logout` revokes the calling device session.

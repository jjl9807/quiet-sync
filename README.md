# quiet-sync

[![Latest release](https://img.shields.io/github/v/release/jjl9807/quiet-sync?label=release&color=2f6feb)](https://github.com/jjl9807/quiet-sync/releases) [![Compatible with Quiet.md 0.2.16](https://img.shields.io/badge/quiet.md-0.2.16-8250df)](#compatibility) [![MIT license](https://img.shields.io/github/license/jjl9807/quiet-sync?color=green)](LICENSE) ![Beta](https://img.shields.io/badge/status-beta-orange)

quiet-sync is a self-hosted sync server for [Quiet](https://quiet.md/). Select a folder in the Quiet app to keep its notes and attachments in sync across your devices. You can use quiet-sync without a Quiet cloud account or a Cloudflare account.

Run it for yourself or a small team. Each person has separate libraries, devices and storage limits. The built-in account center lets you pair devices, restore deleted libraries and download your notes as a ZIP file. It's available in English and Simplified Chinese.

## Connect Quiet

If you have a server address and an account, start in your browser and the Quiet desktop app. To set up your own server, [try it locally](#try-it-locally).

1. Open the server address in your browser and sign in. Choose **Devices → Pair Device**, verify your identity and select **Copy Link**.
2. In Quiet, open **Settings → Sync** and turn on **Cloud Sync**. Choose **Your own server → Have a server? Connect to it**, paste the link and select **Connect**.
3. Under **Folders**, select **Sync** next to the folder you want to upload. Once it shows **Synced**, [download the same library on another computer](docs/usage.md#add-another-computer).

## Try it locally

From the repository root, use Docker Compose to start the latest stable image from GHCR and create your first account. The published image targets Linux amd64. If the image is unavailable, [build it locally](deploy/docker/README.md#build-from-source).

```sh
docker compose up --wait
docker compose exec quiet-sync quiet-sync account create alice
```

Enter a password when prompted. Public registration is off by default. Open the [account center](http://127.0.0.1:8080/) on this computer, sign in as `alice` and [connect Quiet](#connect-quiet). Run `docker compose down` to stop the server and keep your data.

To pin a version or change the port, copy [.env.example](.env.example) to `.env` and [customize Compose](deploy/docker/README.md#customize-compose). Before pairing other devices, [set up an HTTPS address](docs/deployment.md#connect-other-devices) they can all reach.

The default installation uses SQLite and local files. You can also use PostgreSQL for metadata, S3-compatible storage for files, or both.

## Documentation

| Guide | What you can do |
| --- | --- |
| [Using Quiet](docs/usage.md) | Sync a folder, recover notes, manage devices and export your data. |
| [Deployment](docs/deployment.md) | Run with [Docker](deploy/docker/README.md), install a [systemd service](deploy/systemd/README.md) or build from source. |
| [Configuration](docs/configuration.md) | Choose storage, enable external sign-in and set limits and retention. |
| [Operations](docs/operations.md) | Manage accounts, check server health, back up and upgrade. |
| [Quiet CLI](docs/quiet-cli.md) | Work with synced folders from a terminal. |
| [Authentication API](docs/authentication.md) | Automate sign-in, pairing and exports. |
| [Development](docs/development.md) | Build the web app and run the test suites. |

## Compatibility

quiet-sync targets [Quiet 0.2.16](https://github.com/s1dashu/quiet-md/tree/1809f7a2862db3373c70b59cbc35429567aebd29) with Sync Protocol 4, Object Version 1 and Library Format 6. The server can read synced content. It does not support end-to-end encryption or migration of older encrypted libraries.

quiet-sync is an independent, open-source project written in Rust and distributed under the [MIT license](LICENSE).

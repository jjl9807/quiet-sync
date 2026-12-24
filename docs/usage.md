# Use Quiet with quiet-sync

Write and edit your notes in Quiet. Open your server's address in a browser to reach the **account center**, where you can connect devices, manage your account and download your data. Quiet calls a collection of notes a **folder**. The account center calls its synced copy a **library**.

These steps use the English labels in the [Quiet 0.2.16 desktop app](https://github.com/s1dashu/quiet-md/tree/1809f7a2862db3373c70b59cbc35429567aebd29). If you prefer the terminal, see the [Quiet CLI guide](quiet-cli.md).

## Pair Quiet

You need a server address and an account on that server. Choose a host you trust with your notes because the server can read synced files. If you're hosting it yourself, [start the server and create an account](../README.md#try-it-locally). For more than one computer, use an [HTTPS address](deployment.md#connect-other-devices) that works on both.

1. Open the server address in your browser. Sign in with your username and password or the sign-in method provided by your host. If you need an account, select **Create Account** when available or ask your host for access.
2. Go to **Devices → Pair Device**. Verify your identity and select **Copy Link**. Keep the full link, including everything after `#`, private. Anyone with it can pair a device while it is valid.
3. In Quiet, open **Settings → Sync** and turn on **Cloud Sync**. If you're already signed in to a Quiet cloud account, finish syncing your changes and sign out first.
4. Choose **Your own server**. Below the Cloudflare setup button, select **Have a server? Connect to it**. Paste the full link and select **Connect**. The server name should now appear above **Folders**.

You can use each link once. It expires after ten minutes by default. If the link expires, repeat **Pair Device**. On a device that can open Quiet links from its camera, you can also scan the QR code in the pairing dialog.

## Sync your first folder

On the computer that holds your notes, open **Settings → Sync → Folders**. If your folder is missing, select **Add a folder** and open it in Quiet. Select **Sync** next to the folder and wait until its status changes to **Synced**.

Open **Storage → Libraries** in the account center to check that the library appears. Repeat the process for each folder you want to sync. Pairing alone leaves your local folders untouched.

## Add another computer

1. On the second computer, sign in to the same account in the browser and [pair Quiet](#pair-quiet) with a new link. You can also get a link on the first computer in Quiet under **Settings → Sync → Add Device → Copy Link**.
2. In Quiet on the second computer, open **Settings → Sync → Folders**. Expand **1 more folder in the cloud**. The number depends on how many libraries are available.
3. Find the library you uploaded and choose **Sync to this computer**. Quiet downloads it to your Documents folder. To choose a different destination, use **⋯ → Sync to Another Location…** and pick a new or empty location.

If Quiet already shows the folder as **In the cloud, not syncing here**, select **Sync** next to it. If both computers have independently edited copies, keep a backup of each before combining them.

To check both directions, create a short note on the first computer. Once it appears on the second, edit it there and check that the edit comes back to the first.

## Use Quiet in a browser

[Quiet on the web](https://app.quiet.md/) is a separate app from the account center. If your host [allows the web app](configuration.md#set-the-public-address), choose **Your own server** in Quiet, connect with a fresh link and select **Open in this browser** for the library you want. Disconnecting clears this browser's local copies. Wait for changes to sync first.

## Recover your notes

| What happened | What to do |
| --- | --- |
| You need an earlier version of one note. | In Quiet, open the note's **⋯ → Version history**. Preview a version, then choose **Restore this version**. Quiet syncs it as a new edit. |
| Two devices changed the same note. | In Quiet, open the folder's **⋯ → Review Conflicts** under **Settings → Sync**. Review both edits before deciding what to keep. |
| You removed a library from the server. | In the account center, open **Storage → Trash** and choose **Restore** before the displayed deletion date. The default recovery window is 30 days. |

**Move to Trash** stops sync for that library on all devices. To stop syncing only on this computer, choose **Stop Syncing** next to the folder in Quiet. **Delete Permanently** removes the server copy and its history irreversibly.

## Check storage and export your data

In the account center, **Storage** shows your quota and how much space goes to current files, history and trash, and pending uploads. Identical content counts once across your libraries. Moving a library to the trash keeps its data and history, so it still counts toward the quota.

To save an independent copy of your notes and attachments, first let all devices finish syncing. Restore any trashed libraries you want to include.

1. Open **Data & Privacy → Export Data**. Select **Include version history** if you want the retained versions as well.
2. Select **Create Export**. The ZIP captures all active libraries as they were when the export started.
3. Under **Recent exports**, wait for **Ready**. Choose **Download**, then confirm with **Download ZIP**. If the transfer breaks, return to **Recent exports** and choose **Download** again.

Completed exports expire after 24 hours by default. Keep a separate backup of important notes. If your host allows **Delete Account**, download and check your archive first. Deleting your account permanently removes all synced libraries and ends access on every device.

## Manage sign-in and devices

- **Profile** changes your display name, email and picture. Your username stays the same.
- **Sign-In & Security** lets you change your password or add a sign-in method. Sign in to your existing account before connecting a provider. Matching email addresses do not link accounts automatically.
- **Devices** lists connected devices. Expand one to **Revoke Session** for a single connection or **Remove Device** for all its sessions. Removing a device stops its access to the server and leaves downloaded files on it.

Signing out of the account center or changing your password leaves paired devices connected. If you lose a computer, remove it under **Devices**.

### Use a personal key

For a reusable pairing link, choose **Devices → Create Key** and save the key before closing the dialog. Anyone with the key can pair a new device. If you suspect someone else has it, choose **Rotate Key**. This invalidates the old key and outstanding links. Review the list of connected devices and remove any you don't recognize, since rotation leaves existing connections active.

### Switch accounts on a computer

Wait for sync to finish. In Quiet, choose **Settings → Sync → Disconnect**. Your files stay on disk and Quiet clears their sync associations. The **Cloud Sync** switch only pauses syncing.

Sign in to the other account in the browser and get a fresh pairing link. Make sure **Cloud Sync** is on and paste the link, even if Quiet already shows the server address. Choose which folders to sync with the new account. Pairing directly over the previous account can leave old library IDs attached and trigger a `library_gone` warning.

## If sync stops

| Symptom | First check |
| --- | --- |
| A pairing link works only on the server computer. | A link containing `localhost` or `127.0.0.1` points to the computer opening it. Ask your host for a link using the server's HTTPS address. |
| You're connected but the library is missing. | Check **Storage** in the account center. Verify that both devices use the same account and that the original folder shows **Synced** in Quiet. |
| You see a storage warning. | Check the quota in **Storage**. Your host sets the limits for this server. New edits may still be local. |
| Small notes sync but an attachment fails. | Ask your host to check the [file and upload limits](configuration.md#set-limits-and-retention) and [reverse proxy](deployment.md#reverse-proxy-checklist). |
| Changes appear only after reconnecting. | Quiet can catch up over HTTP. Ask your host to check WebSocket forwarding for live updates. |

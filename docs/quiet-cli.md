# Use the Quiet CLI

The `quiet` command comes with Quiet. It shares the desktop app's sign-in and synced folders on the same computer. You can switch between the [app](usage.md) and the terminal without pairing twice. The separate [`quiet-sync` command](operations.md) runs on the server.

## Connect a computer

If Quiet is already connected, skip to the status check. Otherwise, get a [one-time link](usage.md#pair-quiet) from the account center. Run this command to read the link from standard input and keep it out of your shell history.

```sh
quiet sync connect -
```

Paste the entire link on a line of its own, then signal the end of input. In a Linux or macOS terminal, press **Enter** followed by **Ctrl+D**.

Check which account and devices are connected.

```sh
quiet sync status
quiet sync devices
```

Before switching accounts, finish syncing and run `quiet sync logout`. This disconnects the app and CLI, keeps local files and clears the folder associations on this computer.

## Sync a folder between two computers

On the first computer, start with an existing folder such as `$HOME/Documents/Notes`. Skip the first command if it already appears in Quiet.

```sh
quiet folders add "$HOME/Documents/Notes"
quiet sync on Notes
quiet sync now Notes
```

On the second computer, connect to the same account with a new link. Find the remote library and download it to a new or empty destination. Quiet adds the downloaded folder to its sidebar.

```sh
quiet sync list-remote
quiet sync clone Notes "$HOME/Documents/Notes"
```

Edit a note and run `quiet sync now Notes` on that computer, then on the other one. To see edits that need review, run `quiet sync conflicts Notes` or [review them in the app](usage.md#recover-your-notes).

## Inspect and restore a note

Replace `Notes/readme.md` with a file in your synced folder. List its versions before restoring one.

```sh
quiet sync history Notes/readme.md
```

Use the version number from the listing. This example restores version 2 as a new edit and syncs it.

```sh
quiet sync restore Notes/readme.md 2
quiet sync now Notes
```

## Check storage and download a copy

```sh
quiet sync space --json
quiet sync space Notes --history
quiet sync export ./backup
```

The first two commands show account usage and the space occupied by older versions of `Notes`. The last downloads the current files from all active libraries into a local directory. For a ZIP archive with version history, [export from the account center](usage.md#check-storage-and-export-your-data).

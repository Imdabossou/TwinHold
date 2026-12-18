# User guide

## Profiles

A profile joins two folders. There are three types:

| Type | What it does |
| --- | --- |
| **Backup** | Copies new and changed files to the destination. Never deletes there. |
| **Mirror** | Makes the destination match the source, including deletions. |
| **Sync** | Carries changes and deletions both ways. |

**Preview** shows every change first. Use the menu on a row to skip it, or in a sync to choose the direction. **Run** without a preview does the whole job at once.

In a sync, a file changed on one side and deleted on the other is kept. A file changed on both sides is a conflict, and by default both versions are kept.

## Safety

A run stops without changing anything if:

- the source is missing, or the destination has gone since the last run
- the drive a folder was on isn't mounted
- more than half the files on a side would be replaced or deleted (you can change the limit). Preview the profile and run it from there if that's right.
- there isn't enough space

Folders that can't be read are left alone on both sides and listed as warnings.

## Old versions and restoring

Files that get replaced or deleted move to a `.twinhold` folder on the same side. By default the last 10 versions of each file are kept.

- **One file:** open **Old versions**, choose **Load list**, then **Restore**. For a backup or mirror it goes back to the source. The file it replaces is kept too.
- **Everything:** choose **Restore everything**, check the preview, then **Restore**. Nothing in the source is deleted.

If you turn old versions off, replaced and deleted files are gone for good.

## Remotes

Install `rclone`, run `rclone config` in a terminal and add a remote. Then type `remote:folder` as the path, or pick the remote from the list.

- Symbolic links, permissions and extended attributes aren't copied to remotes or encrypted folders.
- Some remotes don't store file dates. Backup and mirror then only notice changes in size, and sync isn't available.

## Encryption

The destination's contents and file names are encrypted in rclone's `crypt` format. Use an empty folder to start with. The password is saved on this computer, readable only by you, so schedules can use it. **Write it down elsewhere: without it the files can't be recovered.**

## Schedules

Schedules are systemd user timers. They run while you're logged in, whether or not TwinHold is open. To run them when you're logged out as well: `loginctl enable-linger`. If you move the program, save each scheduled profile again.

A missed daily or weekly run happens at the next login. You get a notification when a scheduled run has a problem.

## Commands before and after

They run in `sh`. If the one before fails, nothing is copied. The one after always runs, and can read `TWINHOLD_STATUS` (`ok`, `problems`, `stopped` or `failed`), `TWINHOLD_SUMMARY`, `TWINHOLD_PROFILE`, `TWINHOLD_LEFT` and `TWINHOLD_RIGHT`. Preview doesn't run either of them.

## Command line

```sh
twinhold list
twinhold preview Documents
twinhold run Documents
twinhold run --group Home
twinhold run --all
```

Exit codes: 0 finished, 1 failed or stopped, 2 finished but some files need attention.

## What isn't copied

Owner and group, ACLs, and special files such as sockets. Copied folders always stay writable by you. A change to permissions alone doesn't count as a change.

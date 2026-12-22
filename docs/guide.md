# User guide

## Profiles

A profile joins two folders. There are four types:

| Type | What it does |
| --- | --- |
| **Backup** | Copies new and changed files to the destination. Never deletes there. |
| **Mirror** | Makes the destination match the source, including deletions. |
| **Sync** | Carries changes and deletions both ways. |
| **Archive** | Puts everything into one dated `.zip` in the destination, if something changed since the last one. |

**Preview** shows every change first. Use the menu on a row to skip it, or in a sync to choose the direction. **Run** without a preview does the whole job at once.

Click a file's name in the preview to compare both sides line by line.

A path can hold `{date}`, `{year}`, `{month}`, `{day}`, `{hour}`, `{week}`, `{weekday}`, `{computer}` and `{user}`. A destination of `/backups/{weekday}` keeps one copy for each day of the week.

In a sync, a file changed on one side and deleted on the other is kept. A file changed on both sides is a conflict, and by default both versions are kept.

## Safety

A run stops without changing anything if:

- the source is missing, or the destination has gone since the last run
- the drive a folder was on isn't mounted
- more than half the files on a side would be replaced or deleted (you can change the limit). Preview the profile and run it from there if that's right.
- there isn't enough space

Every run also asks the system whether a drive reports that it's failing, and lists that as a problem.

Folders that can't be read are left alone on both sides and listed as warnings.

## Old versions and restoring

Files that get replaced or deleted move to a `.twinhold` folder on the same side. By default the last 10 versions of each file are kept.

- **One file:** open **Old versions**, choose **Load list**, then **Restore**. For a backup or mirror it goes back to the source. The file it replaces is kept too, and shows up in the same list with the side it was on.
- **Everything:** choose **Restore everything**, check the preview, then **Restore**. Nothing in the source is deleted.

If you turn old versions off, replaced and deleted files are gone for good.

**Check for damage** reads every file at a destination on a computer and reports any whose contents changed while its size and date didn't. The first check only records what's there.

For archives, the same limits decide how many `.zip` files are kept. Open them with any archive program. Encrypted ones use AES-256, which 7-Zip and Ark can open. The names in them stay readable.

## Files in use

A file that changes while it's copied is reported and picked up by the next run. On btrfs you can also turn on **Copy from a snapshot**, which copies everything as it was at one moment.

Making and removing snapshots needs permission. Either mount the drive with `user_subvol_rm_allowed` and own the subvolume, or allow the two commands without a password, with `sudo visudo -f /etc/sudoers.d/twinhold`:

```
yourname ALL=(root) NOPASSWD: /usr/bin/btrfs subvolume snapshot -r *, /usr/bin/btrfs subvolume delete *
```

This lets any program you run delete subvolumes, so only add it if you accept that. Subvolumes inside the source aren't part of a snapshot. They're listed as warnings and left alone.

## Remotes

Install `rclone`, then choose **Remotes** and **Add a server or account** beside a folder. Cloud accounts open your browser to sign in. Pick the new remote from the same list and type the folder after the colon. Anything set up with `rclone config` is in the list too. **More > Servers and accounts** shows them all and removes ones you no longer need.

- Symbolic links, permissions and extended attributes aren't copied to remotes or encrypted folders.
- Some remotes don't store file dates. Backup and mirror then only notice changes in size, and sync isn't available.

## Computers with TwinHold Link

TwinHold Link runs on the other computer and gives TwinHold the folders you choose there.

1. Start TwinHold Link on the other computer and choose **Share a folder**. **Read-only** folders can be backed up but not changed.
2. Choose **Pair a computer** there. It shows its address and a code that works once, for ten minutes.
3. In TwinHold, choose **Remotes** and **Add a server or account**, then **Computer with TwinHold Link**. Type the address and the code.
4. The shared folders are now under **Remotes**. Add folders below one if you like, such as `device:laptop/Documents/work`.

**Keep running when this window is closed** also starts it whenever you sign in to that computer. On Linux, `loginctl enable-linger` runs it without anyone signed in.

- Both computers have to reach each other, so they're normally on the same network. Allow TwinHold Link through the firewall if asked (TCP port 21470, and UDP 21470 for finding a device whose address changed). Use a VPN instead of opening the port to the internet.
- Restoring, old versions, moved files, checking for damage and comparing contents all work. Encryption, compression, snapshots and running on changes don't work for folders on a device.
- Symbolic links and extended attributes aren't copied. Windows doesn't store Unix permissions.
- Windows doesn't allow some names that Linux does. Those files are reported and left alone.
- Files another program keeps locked on Windows are reported, and tried again by the next run.
- macOS asks before TwinHold Link may read folders such as Documents. The download isn't signed, so the first start needs your permission in the system's privacy and security settings. Windows may ask too.

To stop a computer from connecting, remove it in TwinHold Link. Without a screen, use the command line: `twinhold-link --help`. On Windows that's `twinhold-link-cli`.

## Mailboxes

Add a **Mailbox (IMAP)** or **Mailbox (POP3)** under Remotes and choose it as the source of a backup or mirror. Each message becomes an `.eml` file. The mailbox itself is never changed, so messages can't be put back into it. Use an app password if your provider needs one. Gmail lists every message again under `[Gmail]/All Mail`, so leave that folder out with a pattern if you don't want both. POP3 only reaches the inbox, so prefer IMAP where you can.

## Encryption and compression

The destination's contents and file names are encrypted in rclone's `crypt` format. Use an empty folder to start with. The password is saved on this computer, readable only by you, so schedules can use it. **Write it down elsewhere: without it the files can't be recovered.** A command that prints the password, such as `pass show backup`, works instead of saving it.

Compressed destinations use rclone's `compress` format. Both need TwinHold or rclone to read the files back.

## Running by itself

Schedules are systemd user timers. They run while you're logged in, whether or not TwinHold is open. To run them when you're logged out as well: `loginctl enable-linger`. If you move the program, save each scheduled profile again.

Profiles can also run when files change, when their drive is connected, at login, and when a program starts or closes. A small background service does that.

Runs that start by themselves wait for what you choose: certain hours, a network (by its NetworkManager name), mains power, or nobody using the computer. How long it's been unused comes from the desktop, and a locked screen counts as unused. The computer can sleep or shut down after scheduled runs. It waits a minute first, and stays on if another profile is running or if the run was a missed one being caught up.

For email reports, fill in **More > Email settings** and choose per profile when to send one.

A missed daily or weekly run happens at the next login. You get a notification when a scheduled run has a problem.

## Commands before and after

They run in `sh`. If the one before fails, nothing is copied. The one after always runs, and can read `TWINHOLD_STATUS` (`ok`, `problems`, `stopped` or `failed`), `TWINHOLD_SUMMARY`, `TWINHOLD_PROFILE`, `TWINHOLD_LEFT` and `TWINHOLD_RIGHT`. Preview doesn't run either of them. Stopping a run also stops the command before. A command may leave something running in the background, such as `ssh -fN`.

## Scripts

A profile can have a small [Rhai](https://rhai.rs/book/) script that decides file by file. It can't open files or start programs.

```js
fn decide(file) {
    if file.name.ends_with(".iso") && file.left != () && file.left.size > 1000000000 { return "skip"; }
}
```

`file` has `path`, `name`, `action`, `why`, and `left` and `right` with `size` and `time` (seconds since 1970), or `()` if it isn't there. Return `"skip"`, `"left"`, `"right"`, `"both"`, or nothing to keep the plan.

## Other computers

**More > Other computers** is for running TwinHold itself on several computers. It lists the profiles on computers that have TwinHold and that `ssh` reaches without asking for a password. You can run them there, or copy the profile you're looking at. Passwords aren't sent along.

**More > Export profiles** saves all profiles to a file, without passwords. Imported ones don't run by themselves until you turn that on, and may contain commands, so only import files you trust.

## Command line

```sh
twinhold list
twinhold preview Documents
twinhold run Documents
twinhold run --group Home
twinhold run --all
twinhold check Documents
twinhold pair laptop 192.168.1.20 ABCD-EFGH-2345-MNOP
twinhold export Documents > documents.json
twinhold import documents.json
twinhold list --json
```

Exit codes: 0 finished, 1 failed or stopped, 2 finished but some files need attention.

## What isn't copied

Owner and group, ACLs, and special files such as sockets. Copied folders always stay writable by you. A change to permissions alone doesn't count as a change.

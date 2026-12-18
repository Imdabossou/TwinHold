# <img src="assets/twinhold.png" width="36" align="top" alt=""> TwinHold

**Keep a second copy of what matters, and see every change before it's made.**

TwinHold backs up, mirrors and synchronises folders on Linux, to another drive, a server or the cloud. No account, no tracking.

![Preview of a mirror run](docs/preview.png)

## Features

- **Backup, mirror, two-way sync or dated zip archives**, with a preview where you can change any decision
- **Old versions** of replaced and deleted files, restored with a click, and a side-by-side view of what changed
- **Careful by design**: it stops if a drive isn't mounted, a folder has vanished, or unusually many files would change
- **Remote and cloud storage** through [rclone](https://rclone.org): SFTP, network shares, S3, WebDAV, Google Drive, OneDrive and more
- **Windows, Mac and Linux computers** as a source or destination, with the small companion app TwinHold Link
- **Mailbox backup** over IMAP or POP3, one file per message
- **Encryption** of file contents and names, before they leave your computer
- **Runs by itself**: on a schedule, when files change, or when a drive is connected, with email reports if you want them
- **Other Linux computers**: see, start and copy profiles over SSH, or use the command line

<p>
  <img src="docs/edit.png" width="385" alt="Editing a profile">
  <img src="docs/history.png" width="385" alt="History, in the light theme">
</p>

## TwinHold Link

TwinHold itself runs on Linux. To back up, restore or sync folders on another computer, run TwinHold Link there, share the folders you choose, and pair the two with a one-time code. The connection is encrypted, only paired computers get in, and large files that changed a little are only sent in part.

<img src="docs/link.png" width="385" alt="TwinHold Link with two shared folders">

## Download

Get the Linux build from the [releases page](../../releases), unpack it and run `twinhold`. Install the `rclone` package too if you want remote storage or encryption. TwinHold Link is there too, for Windows, macOS and Linux. TwinHold is early software, so keep another copy of anything irreplaceable.

The [user guide](docs/guide.md) covers profiles, restoring, remotes and the command line.

## Licence

Free and open source under the [GNU GPL v3 or later](LICENSE). Want to build it yourself? See [BUILDING.md](BUILDING.md).

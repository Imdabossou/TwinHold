# Building TwinHold

## Requirements

- [Rust](https://rustup.rs) (stable)
- Linux with OpenGL
- Optional: `rclone`. Without it the remote and encryption tests are skipped. A temporary folder on btrfs or XFS also exercises partial updates of large files.

## Commands

```sh
cargo run --release                                  # the app
cargo run --release -p twinhold-link                 # TwinHold Link
cargo test --workspace --locked                      # tests, on temporary folders only
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
```

TwinHold Link also builds on Windows and macOS. Add `--no-default-features` for one without a window, which needs no graphics libraries.

CI runs these, tests TwinHold Link on Windows and macOS, and builds the downloads. Pushing a `v*` tag publishes it as a release.

## Source layout

| File | What |
| --- | --- |
| `src/model.rs` | Profiles, where they're saved, and mount point checks |
| `src/store.rs` | One side of a profile: a local folder, a folder on a device, a mailbox or an rclone remote |
| `src/rclone.rs` | The private `rclone rcd` process and its Unix socket |
| `src/plan.rs` | Decides what a run would do. Pure logic, no file access |
| `src/run.rs` | Carries out runs: locking, copying, old versions, sync state, logs, restoring |
| `src/archive.rs` | Writes and checks zip archives |
| `src/snapshot.rs` | btrfs snapshots to copy from |
| `src/mailbox.rs` | Mailboxes as a source, over IMAP or POP3 |
| `src/remotes.rs` | Setting up servers and cloud accounts in rclone |
| `src/devices.rs` | Computers with TwinHold Link: pairing, addresses and paths |
| `src/script.rs` | Per-profile scripts |
| `src/compare.rs` | Side-by-side comparison of text files |
| `src/schedule.rs` | systemd user timers and the watcher's service |
| `src/watch.rs` | Starts runs on changes, drives, login and programs |
| `src/conditions.rs` | What automatic runs wait for, and sleep or shutdown afterwards |
| `src/computers.rs` | Profiles on other computers, over SSH |
| `src/health.rs` | Drives that report they're failing |
| `src/mail.rs`, `src/notify.rs` | Email reports and desktop notifications |
| `src/app.rs` | The window |

`link/` is TwinHold Link, and a library the app uses too:

| File | What |
| --- | --- |
| `files.rs` | Scanning, exclusions, safe renames and checksums, for both programs |
| `wire.rs` | The protocol, and the checks on paths that come in |
| `secure.rs` | Certificates, pinning and pairing |
| `server.rs`, `client.rs` | The device's side and the app's side |
| `config.rs` | Shared folders, paired computers and codes |
| `background.rs` | Starting when signing in, on each system |
| `window.rs`, `cli.rs` | Its window and command line |
| `theme.rs`, `system_accent.rs` | Light, dark and the system accent colour, for both programs |

## Good to know

- Local copies go to a temporary file beside the target, then replace it with a rename.
- Profiles and passwords are in `~/.config/twinhold`, sync state and logs in `~/.local/state/twinhold`.
- TwinHold Link keeps its settings in `~/.config/twinhold-link`, `%APPDATA%\TwinHold Link` or `~/Library/Application Support/TwinHold Link`. `TWINHOLD_LINK_HOME` overrides that for tests.
- Change `VERSION` in `wire.rs` when older versions couldn't understand a message.
- Encryption is rclone's `crypt` format, so a copy can also be opened with rclone alone.

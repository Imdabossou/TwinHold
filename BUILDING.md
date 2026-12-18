# Building TwinHold

## Requirements

- [Rust](https://rustup.rs) (stable)
- Linux with OpenGL
- Optional: `rclone`. Without it the remote and encryption tests are skipped. A temporary folder on btrfs or XFS also exercises partial updates of large files.

## Commands

```sh
cargo run --release                                  # the app
cargo test --locked                                  # tests, on temporary folders only
cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings
```

CI runs these and builds the Linux `.tar.gz`. Pushing a `v*` tag publishes it as a release.

## Source layout

| File | What |
| --- | --- |
| `src/model.rs` | Profiles, where they're saved, and mount point checks |
| `src/filter.rs` | What a profile leaves out |
| `src/store.rs` | One side of a profile: a local folder, or an rclone remote |
| `src/rclone.rs` | The private `rclone rcd` process and its Unix socket |
| `src/plan.rs` | Decides what a run would do. Pure logic, no file access |
| `src/run.rs` | Carries out runs: locking, copying, old versions, sync state, logs, restoring |
| `src/archive.rs` | Writes and checks zip archives |
| `src/snapshot.rs` | btrfs snapshots to copy from |
| `src/mailbox.rs` | Mailboxes as a source, over IMAP or POP3 |
| `src/remotes.rs` | Setting up servers and cloud accounts in rclone |
| `src/script.rs` | Per-profile scripts |
| `src/compare.rs` | Side-by-side comparison of text files |
| `src/schedule.rs` | systemd user timers and the watcher's service |
| `src/watch.rs` | Starts runs on changes, drives, login and programs |
| `src/conditions.rs` | What automatic runs wait for, and sleep or shutdown afterwards |
| `src/computers.rs` | Profiles on other computers, over SSH |
| `src/health.rs` | Drives that report they're failing |
| `src/mail.rs`, `src/notify.rs` | Email reports and desktop notifications |
| `src/app.rs` | The window |
| `src/theme.rs`, `src/system_accent.rs` | Light, dark and the system accent colour |

## Good to know

- Local copies go to a temporary file beside the target, then replace it with a rename.
- Profiles and passwords are in `~/.config/twinhold`, sync state and logs in `~/.local/state/twinhold`.
- Encryption is rclone's `crypt` format, so a copy can also be opened with rclone alone.

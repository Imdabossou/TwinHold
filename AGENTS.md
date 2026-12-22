# AGENTS.md

Folder backup, mirror, two-way sync and archives for Linux. Rust, egui, rclone for remotes and encryption. `link/` is the companion for Windows, macOS and Linux computers that the app reaches over the network.

## Commands

- Tests: `cargo test --workspace --locked`
- Lint: `cargo fmt --all --check` and `cargo clippy --workspace --all-targets --locked -- -D warnings`
- Window flags for screenshots: `--theme light|dark --size WxH --profile <id>`
- More in [BUILDING.md](BUILDING.md)

## Conventions

- Branches: work on `development`; `main` only gets tested releases.
- Never lose data. Anything unreadable or unknown is "blocked" and left alone on both sides, never treated as deleted.
- Folders are only ever removed when empty. Never add a recursive delete.
- Decisions belong in `plan.rs`, which must not touch files. Every new rule needs a test.
- Everything is checked again just before it's changed, because a preview may be old.
- Follow the system theme and accent. Fixed colours only for red (delete, error), orange (decide) and green (fine).
- Keep README.md short. User how-to goes in `docs/guide.md`.

- Neither side of a device connection trusts paths from the other. Everything goes through `wire::parts`, and the device never follows a link.
- `link/` must build on Windows and macOS: put anything Unix-only behind `cfg`.

## Traps

- rclone silently hides names it can't decrypt, so a wrong password looks like an empty folder. `Stores::open` checks for this.
- A lock can be held for a moment by a child process that's just starting, so taking it retries for a second.
- A btrfs snapshot has an empty folder (inode 2) where a nested subvolume was. `prepare` blocks those, or a mirror would delete their backup.
- Mailbox sizes from IMAP are only roughly right, so a message that exists at the destination counts as the same.
- Automatic runs wait in their own process (`wait` in `main.rs`), not in the watcher.
- Imported profiles must not start by themselves: the file may be a stranger's.
- Size limits are judged on both sides together, or a file that grew past the limit would look deleted.
- A shared folder that isn't there is an error, never "missing", or a mirror would see everything as deleted.
- After a deliberate error (`Told`) a device connection is used again, so both sides must have read everything up to that point.
- Anything slow on a device goes through `work` in `server.rs`, or the app hears nothing for a minute and hangs up.
- `client::Lost` ends a run. Other errors only concern one file.
- Settings files are read with `read_settings`: a damaged one is an error, never an empty one that then gets saved.
- `notify` follows links unless told not to, and one can lead to the whole computer.
- `vendor/` holds a changed copy of winit. See [vendor/README.md](vendor/README.md).
- Windows can't rename a file over an open one, so close handles before replying.
- Test the window with a throwaway `HOME`, and don't save schedules there: they go to the real systemd user session. `twinhold import` does so too.

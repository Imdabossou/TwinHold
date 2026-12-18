# AGENTS.md

Folder backup, mirror and two-way sync for Linux. Rust, egui, rclone for remotes and encryption.

## Commands

- Tests: `cargo test --locked`
- Lint: `cargo fmt --check` and `cargo clippy --all-targets --locked -- -D warnings`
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

## Traps

- rclone silently hides names it can't decrypt, so a wrong password looks like an empty folder. `Stores::open` checks for this.
- A lock can be held for a moment by a child process that's just starting, so taking it retries for a second.
- Size limits are judged on both sides together, or a file that grew past the limit would look deleted.
- Test the window with a throwaway `HOME`, and don't save schedules there: they go to the real systemd user session.

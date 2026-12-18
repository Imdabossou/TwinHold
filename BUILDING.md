# Building TwinHold

## Requirements

- [Rust](https://rustup.rs) (stable)
- Linux with OpenGL
- Optional: `rclone`. Without it the remote and encryption tests are skipped.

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
| `src/schedule.rs` | systemd user timers |
| `src/notify.rs` | Desktop notifications |
| `src/app.rs` | The window |
| `src/theme.rs`, `src/system_accent.rs` | Light, dark and the system accent colour |

## Good to know

- Local copies go to a temporary file beside the target, then replace it with a rename.
- Profiles and passwords are in `~/.config/twinhold`, sync state and logs in `~/.local/state/twinhold`.
- Encryption is rclone's `crypt` format, so a copy can also be opened with rclone alone.

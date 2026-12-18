# Contributing to TwinHold

Thanks for helping! A few things to know first.

- **Bugs:** include your distribution, what both sides are (local drive, which kind of remote), and the log from the History tab. Check it for private file names first.
- **Branches:** open pull requests against `development`. `main` only gets tested releases.
- **Checks:** `cargo fmt --all --check`, `cargo clippy --workspace --all-targets --locked -- -D warnings` and `cargo test --workspace --locked` must pass. See [BUILDING.md](BUILDING.md).
- **Data safety first:** a change that copies, replaces or deletes needs a test that shows what happens when it goes wrong.
- **Licence:** contributions are accepted under the project's licence (GPL-3.0-or-later). Third-party code must be GPL-compatible.
- **Security issues:** please report them privately, see [SECURITY.md](SECURITY.md).

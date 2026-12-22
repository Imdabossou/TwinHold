# Changed libraries

A copy from crates.io, without its examples, tests and pictures. It has one change: it ignores events from a mouse that has just been unplugged.

| Library | Licence | Changed file | What the original does |
| --- | --- | --- | --- |
| `winit` 0.30.13 | Apache-2.0 | `src/platform_impl/linux/wayland/seat/pointer/mod.rs` | Ends the whole program, which could interrupt a running copy |

It happens on Wayland, when the last mouse goes away while it's still sending events. Remove the copy, and its `[patch.crates-io]` line in `Cargo.toml`, once egui uses a release with the fix.

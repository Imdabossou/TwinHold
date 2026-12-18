//! TwinHold Link: lets TwinHold reach chosen folders on another computer. The app uses the same
//! library for its side of the connection.

pub mod background;
pub mod cli;
pub mod client;
pub mod config;
pub mod files;
pub mod secure;
pub mod server;
#[cfg(feature = "gui")]
pub mod system_accent;
#[cfg(feature = "gui")]
pub mod theme;
#[cfg(feature = "gui")]
mod window;
pub mod wire;

#![allow(clippy::new_without_default)]

use git_version::git_version;

// builds from a source archive have neither git nor `.git`: fall back to the crate version
pub const GIT_VERSION: &str = git_version!(fallback = env!("CARGO_PKG_VERSION"));
pub const BUILD_TIME: &str = include!(concat!(env!("OUT_DIR"), "/build-time.txt"));
pub const REMOTE_URL: &str = include!(concat!(env!("OUT_DIR"), "/remote-url.txt"));

pub mod actor;
pub mod audio;
pub mod cache;
pub mod cdn;
pub mod connection;
pub mod error;
pub mod item_id;
pub mod lastfm;
pub mod metadata;
pub mod oauth;
pub mod player;
pub mod session;
pub mod system_info;
pub mod util;

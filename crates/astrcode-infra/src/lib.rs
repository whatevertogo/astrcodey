//! Process-level infrastructure primitives shared across entrypoints and core crates.
//!
//! Keeps directory discovery (`paths`) free of domain dependencies while providing
//! optional process logging initialization (`log`) behind the `log` Cargo feature.

#[cfg(feature = "log")]
pub mod log;
pub mod paths;

#[cfg(target_os = "macos")]
pub use paths::trusted_tmp_launch_path;
pub use paths::{astrcode_dir, extension_data_dir, user_home_dir};

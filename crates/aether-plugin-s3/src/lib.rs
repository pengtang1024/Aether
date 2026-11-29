//! S3-compatible object download plugin for Aether.

pub mod download;
pub mod plugin;
pub mod s3;
pub mod sigv4;
pub mod state;

pub use plugin::{effective_proxy, S3Plugin};

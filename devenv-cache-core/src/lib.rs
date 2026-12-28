//! # devenv-cache-core
//!
//! Core utilities for file tracking and caching in devenv.
//!
//! This library provides shared functionality that can be used by both
//! the task cache and eval cache implementations, including:
//!
//! - File hashing and change detection
//! - SQLite database utilities
//! - Time conversion utilities
//! - Common error types

pub mod db;
pub mod error;
pub mod file;
pub mod time;

// Re-export common types for convenience
pub use db::{Database, is_corruption_error};
pub use error::{CacheError, CacheResult};
pub use file::{
    TrackedFile, compute_directory_content_hash, compute_file_hash, compute_source_file_hash,
    compute_string_hash,
};

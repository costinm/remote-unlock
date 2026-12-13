//! Compatibility exports for existing Rust callers; new callers can use `lock-common`.
pub use lock_common::{local, request_console_unlock, request_unlock, runtime};

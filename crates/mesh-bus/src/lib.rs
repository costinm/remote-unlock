//! Headless brokers and optional desktop D-Bus endpoints.
/// Optional diagnostics must not panic when the session's log pipe closes.
#[macro_export]
macro_rules! log_error {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr(), $($arg)*);
    }};
}

#[cfg(feature = "broker")]
mod broker;
#[cfg(feature = "broker")]
pub use broker::{Broker, Bus};
#[cfg(feature = "broker")]
pub mod bus_policy;
#[cfg(feature = "broker")]
pub mod handoff;
pub mod systemd;

#[cfg(feature = "notifications")]
pub mod notifications;
#[cfg(feature = "tray")]
pub mod private_bus;
#[cfg(feature = "tray")]
pub mod portal;
#[cfg(feature = "tray")]
pub mod tray;

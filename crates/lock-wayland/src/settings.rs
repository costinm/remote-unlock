//! Optional features are independent and disabled by default.
use anyhow::{bail, ensure, Context, Result};
use std::{path::PathBuf, time::Duration};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum WireEncoding {
    #[default]
    Fval,
    JsonRpc,
}

impl WireEncoding {
    pub fn parse(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "fval" | "fval2" | "cbor" | "tagged-cbor" => Ok(Self::Fval),
            "json" | "jsonl" | "json-rpc" | "jsonrpc" => Ok(Self::JsonRpc),
            other => bail!("unknown idle service encoding '{other}' (expected fval or json-rpc)"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    pub idle_ms: Option<u32>,
    pub dpms_ms: Option<u32>,
    pub locked_dpms_ms: Option<u32>,
    pub blank: Option<Duration>,
    pub events: Option<PathBuf>,
    pub idle_service_socket: Option<PathBuf>,
    pub idle_service_to: Option<String>,
    pub idle_service_encoding: WireEncoding,
    pub idle_service_timeout: Duration,
    pub activity_heartbeat: Duration,
    pub seat_group: String,
    pub seat_id: Option<String>,
    pub idle_control_socket: Option<PathBuf>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            idle_ms: None,
            dpms_ms: None,
            locked_dpms_ms: None,
            blank: None,
            events: None,
            idle_service_socket: None,
            idle_service_to: None,
            idle_service_encoding: WireEncoding::Fval,
            idle_service_timeout: Duration::from_millis(1500),
            activity_heartbeat: Duration::from_secs(15),
            seat_group: "default".to_string(),
            seat_id: None,
            idle_control_socket: None,
        }
    }
}

fn seconds(value: Option<&str>) -> Result<Option<u32>> {
    let Some(value) = value else { return Ok(None) };
    let seconds: u32 = value.parse().context("timeout must be whole seconds")?;
    let ms = seconds.checked_mul(1000).context("timeout too large")?;
    Ok((ms != 0).then_some(ms))
}

fn bounded_range(value: Option<&str>, default: u64, min: u64, max: u64) -> Result<u64> {
    let Some(raw) = value else {
        return Ok(default);
    };
    let parsed: u64 = raw.trim().parse().context("must be an unsigned integer")?;
    ensure!(
        (min..=max).contains(&parsed),
        "value {parsed} must be within {min}..={max}"
    );
    Ok(parsed)
}

pub use lock_common::bar::sanitize_single_line;

fn abs_path_var(name: &str) -> Result<Option<PathBuf>> {
    let Some(raw) = std::env::var_os(name) else {
        return Ok(None);
    };
    let p = PathBuf::from(raw);
    if !p.is_absolute() {
        bail!("{name} must be an absolute path");
    }
    Ok(Some(p))
}

fn utf8_var(name: &str) -> Result<Option<String>> {
    std::env::var_os(name)
        .map(|s| {
            s.into_string()
                .map_err(|_| anyhow::anyhow!("{name} must be UTF-8"))
        })
        .transpose()
}

impl Settings {
    pub fn watch_enabled(&self) -> bool {
        self.idle_ms.is_some()
            || self.dpms_ms.is_some()
            || self.locked_dpms_ms.is_some()
            || self.idle_service_socket.is_some()
            || self.idle_control_socket.is_some()
    }

    pub fn load() -> Result<Self> {
        Self::load_with_defaults(false)
    }

    pub fn load_for_bar() -> Result<Self> {
        Self::load_with_defaults(true)
    }

    fn load_with_defaults(bar: bool) -> Result<Self> {
        let idle = utf8_var("LOCK_WAYLAND_IDLE_SECONDS")?;
        let dpms = utf8_var("LOCK_WAYLAND_DPMS_SECONDS")?;
        let locked_dpms = utf8_var("LOCK_WAYLAND_LOCKED_DPMS_SECONDS")?;
        let blank = utf8_var("LOCK_WAYLAND_BLANK_SECONDS")?;
        let events = abs_path_var("LOCK_WAYLAND_EVENT_SOCKET")?;
        let idle_service_socket = abs_path_var("LOCK_WAYLAND_IDLE_SERVICE_SOCKET")?;
        let idle_control_socket = abs_path_var("LOCK_WAYLAND_IDLE_CONTROL_SOCKET")?;

        let idle_service_to = utf8_var("LOCK_WAYLAND_IDLE_SERVICE_TO")?
            .map(|s| sanitize_single_line(&s, 128))
            .filter(|s| !s.is_empty());

        let idle_service_encoding = match utf8_var("LOCK_WAYLAND_IDLE_SERVICE_ENCODING")? {
            Some(s) => WireEncoding::parse(&s).context("LOCK_WAYLAND_IDLE_SERVICE_ENCODING")?,
            None => WireEncoding::Fval,
        };

        let timeout_ms = bounded_range(
            utf8_var("LOCK_WAYLAND_IDLE_SERVICE_TIMEOUT_MS")?.as_deref(),
            1500,
            100,
            10_000,
        )
        .context("LOCK_WAYLAND_IDLE_SERVICE_TIMEOUT_MS")?;

        let heartbeat_secs = bounded_range(
            utf8_var("LOCK_WAYLAND_ACTIVITY_HEARTBEAT_SECONDS")?.as_deref(),
            15,
            1,
            300,
        )
        .context("LOCK_WAYLAND_ACTIVITY_HEARTBEAT_SECONDS")?;

        let seat_group = utf8_var("LOCK_WAYLAND_SEAT_GROUP")?
            .map(|s| sanitize_single_line(&s, 64))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "default".to_string());

        let seat_id = utf8_var("LOCK_WAYLAND_SEAT_ID")?
            .map(|s| sanitize_single_line(&s, 64))
            .filter(|s| !s.is_empty());

        Ok(Self {
            idle_ms: seconds(idle.as_deref().or(bar.then_some("300")))
                .context("LOCK_WAYLAND_IDLE_SECONDS")?,
            dpms_ms: seconds(dpms.as_deref()).context("LOCK_WAYLAND_DPMS_SECONDS")?,
            locked_dpms_ms: seconds(locked_dpms.as_deref().or(bar.then_some("60")))
                .context("LOCK_WAYLAND_LOCKED_DPMS_SECONDS")?,
            blank: seconds(blank.as_deref())
                .context("LOCK_WAYLAND_BLANK_SECONDS")?
                .map(|ms| Duration::from_millis(ms.into())),
            events,
            idle_service_socket,
            idle_service_to,
            idle_service_encoding,
            idle_service_timeout: Duration::from_millis(timeout_ms),
            activity_heartbeat: Duration::from_secs(heartbeat_secs),
            seat_group,
            seat_id,
            idle_control_socket,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timers_are_opt_in_and_bounded() {
        assert_eq!(seconds(None).unwrap(), None);
        assert_eq!(seconds(Some("0")).unwrap(), None);
        assert_eq!(seconds(Some("12")).unwrap(), Some(12000));
        for value in ["", "-1", "0.1", "forever", "4294968", "4294967296"] {
            assert!(seconds(Some(value)).is_err());
        }
    }

    #[test]
    fn wire_encoding_and_bounded_ranges_validate_properly() {
        for valid in ["fval", "FVAL2", "cbor", "tagged-cbor"] {
            assert_eq!(WireEncoding::parse(valid).unwrap(), WireEncoding::Fval);
        }
        for valid in ["json", "jsonl", "json-rpc", "JSONRPC"] {
            assert_eq!(WireEncoding::parse(valid).unwrap(), WireEncoding::JsonRpc);
        }
        assert!(WireEncoding::parse("xml").is_err());

        assert_eq!(bounded_range(None, 1500, 100, 10_000).unwrap(), 1500);
        assert_eq!(bounded_range(Some("100"), 1500, 100, 10_000).unwrap(), 100);
        assert_eq!(
            bounded_range(Some("10000"), 1500, 100, 10_000).unwrap(),
            10_000
        );
        assert!(bounded_range(Some("99"), 1500, 100, 10_000).is_err());
        assert!(bounded_range(Some("10001"), 1500, 100, 10_000).is_err());
        assert!(bounded_range(Some("-5"), 1500, 100, 10_000).is_err());

        assert!(!Settings::default().watch_enabled());
        let mut s = Settings::default();
        s.dpms_ms = Some(5000);
        assert!(s.watch_enabled());
    }
}

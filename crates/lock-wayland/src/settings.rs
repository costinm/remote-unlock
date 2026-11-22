//! Optional features are independent and disabled by default.
use anyhow::{bail, Context, Result};
use std::{path::PathBuf, time::Duration};

#[derive(Default)]
pub struct Settings {
    pub idle_ms: Option<u32>,
    pub blank: Option<Duration>,
    pub events: Option<PathBuf>,
}
fn seconds(value: Option<&str>) -> Result<Option<u32>> {
    let Some(value) = value else { return Ok(None) };
    let seconds: u32 = value.parse().context("timeout must be whole seconds")?;
    let ms = seconds.checked_mul(1000).context("timeout too large")?;
    Ok((ms != 0).then_some(ms))
}
impl Settings {
    pub fn load() -> Result<Self> {
        let value = |name: &str| -> Result<Option<String>> {
            std::env::var_os(name)
                .map(|s| {
                    s.into_string()
                        .map_err(|_| anyhow::anyhow!("{name} must be UTF-8"))
                })
                .transpose()
        };
        let idle = value("LOCK_WAYLAND_IDLE_SECONDS")?;
        let blank = value("LOCK_WAYLAND_BLANK_SECONDS")?;
        let events = std::env::var_os("LOCK_WAYLAND_EVENT_SOCKET").map(PathBuf::from);
        if events.as_ref().is_some_and(|p| !p.is_absolute()) {
            bail!("LOCK_WAYLAND_EVENT_SOCKET must be an absolute UNIX datagram path");
        }
        Ok(Self {
            idle_ms: seconds(idle.as_deref()).context("LOCK_WAYLAND_IDLE_SECONDS")?,
            blank: seconds(blank.as_deref())
                .context("LOCK_WAYLAND_BLANK_SECONDS")?
                .map(|ms| Duration::from_millis(ms.into())),
            events,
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
}

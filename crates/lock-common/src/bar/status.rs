//! Local time and Linux power supplies, shared across all outputs.
use super::Slot;
use crate::notify::service::Preview;
use std::{
    fs,
    path::Path,
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// Resolve a bar override or the system timezone to a libc TZ value.
/// InitOS exposes zoneinfo under /etc, outside musl's search path.
pub fn clock_timezone(configured: Option<&str>) -> String {
    configured
        .into_iter()
        .map(str::to_owned)
        .chain(
            ["/z/c/initos/etc/timezone", "/etc/timezone"]
                .into_iter()
                .filter_map(|path| fs::read_to_string(path).ok()),
        )
        .find_map(|name| zone_file(name.trim()))
        .unwrap_or_else(|| zone_file("America/Los_Angeles").unwrap())
}

fn zone_file(name: &str) -> Option<String> {
    let name = match name {
        "PST" | "US/Pacific" => "America/Los_Angeles",
        name => name,
    };
    if matches!(name, "UTC" | "Etc/UTC") {
        return Some("UTC0".into());
    }
    if name.split('/').any(|s| matches!(s, "" | "." | "..")) {
        return None;
    }
    [
        "/etc/zoneinfo",
        "/usr/share/zoneinfo",
        "/opt/ui/share/zoneinfo",
    ]
    .into_iter()
    .map(|dir| Path::new(dir).join(name))
    .find(|p| p.is_file())
    .map(|p| p.display().to_string())
    // Minimal installations without tzdata: US Pacific daylight rules.
    .or_else(|| (name == "America/Los_Angeles").then(|| "PST8PDT,M3.2.0,M11.1.0".into()))
}

/// Discharge thresholds shared by text and graphical indicators.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BatteryWarning {
    Low,
    Critical,
}

/// The selected system battery. `plugged` includes charging and AC charge limits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Battery {
    pub percent: u8,
    pub charging: bool,
    pub plugged: bool,
    /// A weak adapter can be online while the battery still drains.
    pub discharging: bool,
}

impl Battery {
    /// Prefer a discharging pack, then the lowest percentage. Ignore peripherals.
    pub fn read() -> Option<Self> {
        let supplies = fs::read_dir("/sys/class/power_supply")
            .ok()?
            .flatten()
            .filter_map(|entry| fs::read_to_string(entry.path().join("uevent")).ok());
        Self::from_supplies(supplies)
    }

    fn from_supplies(supplies: impl IntoIterator<Item = impl AsRef<str>>) -> Option<Self> {
        let mut online = false;
        let mut battery: Option<Self> = None;
        for supply in supplies {
            let data = supply.as_ref();
            let field = |key: &str| data.lines().find_map(|line| line.strip_prefix(key));
            if field("POWER_SUPPLY_SCOPE=") == Some("Device") {
                continue;
            }
            if field("POWER_SUPPLY_TYPE=") != Some("Battery") {
                online |= matches!(field("POWER_SUPPLY_ONLINE="), Some("1" | "2"));
                continue;
            }
            if field("POWER_SUPPLY_PRESENT=") == Some("0") {
                continue;
            }
            let Some(percent) = field("POWER_SUPPLY_CAPACITY=")
                .and_then(|s| s.parse::<u8>().ok())
                .filter(|n| *n <= 100)
            else {
                continue;
            };
            let status = field("POWER_SUPPLY_STATUS=");
            let next = Self {
                percent,
                charging: status == Some("Charging"),
                plugged: false,
                discharging: status == Some("Discharging"),
            };
            if battery
                .is_none_or(|b| (!next.discharging, next.percent) < (!b.discharging, b.percent))
            {
                battery = Some(next);
            }
        }
        let mut b = battery?;
        b.plugged = b.charging || online;
        Some(b)
    }

    /// Renderable as plain text even if a frontend cannot display the icon.
    pub fn label(self) -> Slot {
        let prefix = if self.charging {
            "AC+ "
        } else if self.plugged && self.discharging {
            "AC- "
        } else if self.plugged {
            "AC "
        } else {
            ""
        };
        Slot {
            text: format!("{prefix}{}%", self.percent),
            icon: Some('🔋'),
        }
    }

    /// A persistent indicator independent of the temporary alert's lifetime.
    pub fn warning(self) -> Option<BatteryWarning> {
        match (self.plugged && !self.discharging, self.percent) {
            (false, 0..=10) => Some(BatteryWarning::Critical),
            (false, 11..=20) => Some(BatteryWarning::Low),
            _ => None,
        }
    }
}

/// Keep one instance per frontend. No background worker or timer is created.
#[derive(Default)]
pub struct Status {
    minute: Option<u64>,
    pub clock: Slot,
    pub battery: Option<Battery>,
    alert: Option<(Option<Instant>, Arc<Preview>)>,
}

impl Status {
    /// Call on startup, minute boundaries and power changes. Returns whether
    /// the display needs updating. With no power events, minute ticks suffice.
    pub fn refresh(&mut self, power_changed: bool) -> bool {
        let seconds = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let minute = seconds / 60;
        let tick = self.minute != Some(minute);
        if !tick && !power_changed {
            return false;
        }
        if tick {
            self.minute = Some(minute);
            let time = seconds as libc::time_t;
            let mut local = std::mem::MaybeUninit::uninit();
            // localtime_r initializes the caller-owned tm on success.
            if !unsafe { libc::localtime_r(&time, local.as_mut_ptr()) }.is_null() {
                let tm = unsafe { local.assume_init() };
                self.clock.text = format!("{:02}:{:02}", tm.tm_hour, tm.tm_min);
            }
        }
        // The minute boundary also covers suspend, missed events and drivers
        // that only signal changes of charging state.
        self.update(Battery::read()) || tick
    }

    fn update(&mut self, next: Option<Battery>) -> bool {
        if self.battery == next {
            return false;
        }
        let level = next.and_then(Battery::warning);
        if level != self.battery.and_then(Battery::warning) {
            self.alert = next.zip(level).map(|(b, level)| {
                let title = match level {
                    BatteryWarning::Low => "Low battery",
                    BatteryWarning::Critical => "Battery critical",
                };
                let action = if b.plugged {
                    "Battery draining on AC. Check charger."
                } else {
                    "Connect power now."
                };
                let body = format!("{}% remaining. {action}", b.percent);
                (None, Preview::new("", title, &body).into())
            });
        }
        self.battery = next;
        true
    }

    /// Call only when visible. The first presentation starts a 12-second
    /// window; further readings at the same severity do not restart it.
    pub fn warning(&mut self, now: Instant) -> Option<Arc<Preview>> {
        let (until, preview) = self.alert.as_mut()?;
        if now < *until.get_or_insert(now + Duration::from_secs(12)) {
            return Some(preview.clone());
        }
        self.alert = None;
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configured_zone_takes_precedence() {
        assert_eq!(clock_timezone(Some("UTC")), "UTC0");
        let pacific = clock_timezone(Some("PST"));
        assert!(pacific.ends_with("/America/Los_Angeles") || pacific.starts_with("PST8PDT"));
        assert_eq!(zone_file("../passwd"), None);
    }

    #[test]
    fn machine_battery_tracks_power_and_ignores_peripherals() {
        let mouse = "POWER_SUPPLY_TYPE=Battery\nPOWER_SUPPLY_SCOPE=Device\nPOWER_SUPPLY_CAPACITY=1";
        let ac = "POWER_SUPPLY_TYPE=Mains\nPOWER_SUPPLY_ONLINE=1";
        let idle =
            "POWER_SUPPLY_TYPE=Battery\nPOWER_SUPPLY_STATUS=Not charging\nPOWER_SUPPLY_CAPACITY=94";
        let low =
            "POWER_SUPPLY_TYPE=Battery\nPOWER_SUPPLY_STATUS=Discharging\nPOWER_SUPPLY_CAPACITY=9";
        let charging =
            "POWER_SUPPLY_TYPE=Battery\nPOWER_SUPPLY_STATUS=Charging\nPOWER_SUPPLY_CAPACITY=9";
        let bad = "POWER_SUPPLY_TYPE=Battery\nPOWER_SUPPLY_CAPACITY=101";
        assert_eq!(Battery::from_supplies([ac, mouse, bad]), None);
        assert_eq!(
            Battery::from_supplies([mouse, idle, ac])
                .unwrap()
                .label()
                .text,
            "AC 94%"
        );
        let b = Battery::from_supplies([ac, low, idle]).unwrap();
        assert_eq!(b.warning(), Some(BatteryWarning::Critical));
        assert_eq!(b.label().text, "AC- 9%");
        assert_eq!(Battery::from_supplies([low]).unwrap().label().text, "9%");
        let b = Battery::from_supplies([charging]).unwrap();
        assert_eq!(b.label().text, "AC+ 9%");
        assert_eq!(b.warning(), None);
    }

    #[test]
    fn alerts_on_each_threshold_once_and_clears_on_power() {
        let mut s = Status::default();
        let now = Instant::now();
        let level = |percent| {
            Some(Battery {
                percent,
                charging: false,
                plugged: false,
                discharging: true,
            })
        };
        s.update(level(21));
        assert!(s.warning(now).is_none());
        s.update(level(20));
        assert_eq!(s.warning(now).unwrap().title, "Low battery");
        let later = now + Duration::from_secs(13);
        s.update(level(18));
        assert!(s.warning(later).is_none());
        s.update(level(10));
        assert_eq!(s.warning(later).unwrap().title, "Battery critical");
        s.update(Some(Battery {
            percent: 10,
            charging: true,
            plugged: true,
            discharging: false,
        }));
        assert!(s.warning(later).is_none());
        s.update(level(9));
        assert!(s.warning(later).is_some());
    }

    #[test]
    fn clock_uses_hours_and_minutes() {
        let mut s = Status::default();
        assert!(s.refresh(false));
        assert_eq!(s.clock.text.len(), 5);
        let (h, m) = s.clock.text.split_once(':').unwrap();
        assert!(h.parse::<u8>().unwrap() < 24 && m.parse::<u8>().unwrap() < 60);
    }
}

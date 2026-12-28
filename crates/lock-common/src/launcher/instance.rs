//! Running compartment instances, independent of windows and desktop entries.

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Instance {
    name: String,
    pid: u32,
    frozen: bool,
    memory: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lifecycle {
    Freeze,
    Resume,
    Stop,
}

impl Instance {
    /// Accept active compartment slots only, never ordinary service names.
    pub fn from_status(name: &str, pid: u32, state: &str, memory: Option<u64>) -> Option<Self> {
        let (profile, slot) = name.strip_prefix("compartment-")?.rsplit_once('@')?;
        if !super::identity::valid_name(profile)
            || profile.is_empty()
            || slot.parse::<u32>().ok()? == 0
            || pid == 0
        {
            return None;
        }
        Some(Self {
            name: name.to_owned(),
            pid,
            frozen: match state {
                "running" => false,
                "frozen" => true,
                _ => return None,
            },
            memory,
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn label(&self) -> &str {
        &self.name["compartment-".len()..]
    }

    pub fn detail(&self) -> String {
        let state = if self.frozen { "Frozen" } else { "Running" };
        let mut text = format!("{state} · PID {}", self.pid);
        if let Some(bytes) = self.memory {
            text.push_str(&format!(" · {} MiB", bytes / 1048576));
        }
        text
    }

    pub fn toggle(&self) -> Lifecycle {
        if self.frozen {
            Lifecycle::Resume
        } else {
            Lifecycle::Freeze
        }
    }

    /// Recheck before using a selection: the supervisor reuses slot numbers.
    pub fn same_run(&self, other: &Self) -> bool {
        self.name == other.name && self.pid == other.pid && self.frozen == other.frozen
    }
}

#[test]
fn only_active_instances_and_matching_snapshots() {
    let instance = |name, pid, state| Instance::from_status(name, pid, state, None);
    assert!(instance("ssh-mesh", 1, "running").is_none());
    assert!(instance("compartment-dev@1", 2, "stopped").is_none());
    let running = instance("compartment-dev@1", 2, "running").unwrap();
    assert!(!running.same_run(&instance("compartment-dev@1", 3, "running").unwrap()));
    let frozen = instance("compartment-dev@1", 2, "frozen").unwrap();
    assert!(!running.same_run(&frozen));
    assert_eq!(frozen.toggle(), Lifecycle::Resume);
}

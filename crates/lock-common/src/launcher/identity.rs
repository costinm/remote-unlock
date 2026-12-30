//! Desktop identity policy. Only the supervisor assigns UIDs and private homes.
use anyhow::{ensure, Result};
use std::{collections::HashMap, env, os::unix::fs::MetadataExt, path::Path};

/// Fixed-account apps must use their supervisor template. Only `Local` entries
/// may offer an identity picker or expand a desktop command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Route {
    Local,
    Managed(String),
}

/// Match a desktop file ID against account homes, never its display name or
/// command. Recheck at launch and refuse a missing or changed route.
pub fn route(id: &str, homes: &Path, uid: u32) -> Option<Route> {
    let account = match id {
        "google-chrome" | "com.google.Chrome" if homes.join("browser").try_exists().ok()? => {
            "browser"
        }
        _ => id,
    };
    if account.is_empty() || account.starts_with(['.', '-']) || !valid_name(account) {
        return if id.len() <= 255 && !id.contains('/') && !homes.join(id).try_exists().ok()? {
            Some(Route::Local)
        } else {
            None
        };
    }
    let path = homes.join(account);
    match path.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(Route::Local),
        Ok(meta)
            if meta.is_dir()
                && meta.uid() == uid
                && uid != 0
                && env::var_os("HOME").is_some_and(|home| Path::new(&home) == path) =>
        {
            Some(Route::Local)
        }
        Ok(meta)
            if meta.is_dir()
                && meta.uid() != 0
                && meta.uid() != uid
                && !matches!(account, "system" | "ui" | "root") =>
        {
            Some(Route::Managed(account.into()))
        }
        _ => None,
    }
}

pub(super) fn valid_name(name: &str) -> bool {
    name.len() <= 100
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

pub fn validate_compartment(name: &str) -> Result<()> {
    ensure!(
        valid_name(name)
            && name
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphanumeric)
            && !matches!(name, "system" | "private"),
        "invalid compartment name: {name}"
    );
    Ok(())
}

/// `Session` uses an existing desktop session or fixed supervisor template.
/// `System` is an explicit desktop-owner choice, never a failure fallback.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Identity {
    Session,
    System,
    User,
    Compartment(String),
}

/// Session-local choices. Construct from configuration or interactive input;
/// registering a name does not create an account or contact the supervisor.
#[derive(Default)]
pub struct LaunchPolicy {
    session: bool,
    compartments: Vec<String>,
    defaults: HashMap<String, Identity>,
}

impl LaunchPolicy {
    /// Explicit compatibility mode for desktops without numeric compartments.
    pub fn session() -> Self {
        Self {
            session: true,
            ..Self::default()
        }
    }

    /// Named compartments in insertion order, including those used by defaults.
    pub fn compartments(&self) -> &[String] {
        &self.compartments
    }

    /// Validate and remember a shared name once. Reserved choices have
    /// meaning only in `set_default`.
    pub fn remember(&mut self, name: &str) -> Result<()> {
        validate_compartment(name)?;
        if !self.compartments.iter().any(|p| p == name) {
            ensure!(self.compartments.len() < 128, "too many compartments");
            self.compartments.push(name.into());
        }
        Ok(())
    }

    /// `private` uses the desktop ID; other names share a compartment.
    /// `system` explicitly allows direct execution with the desktop's HOME.
    pub fn set_default(&mut self, id: &str, name: &str) -> Result<()> {
        let identity = match name {
            "system" => Identity::System,
            "@user" => {
                validate_compartment(id)?;
                Identity::User
            }
            "private" => {
                validate_compartment(id)?;
                Identity::Compartment(id.into())
            }
            name => {
                self.remember(name)?;
                Identity::Compartment(name.into())
            }
        };
        self.defaults.insert(id.into(), identity);
        Ok(())
    }

    /// Unlisted apps get private compartments. Fixed accounts keep their template.
    pub fn identity(&self, id: &str, route: &Route) -> Identity {
        match route {
            Route::Local => self.defaults.get(id).cloned().unwrap_or_else(|| {
                if self.session {
                    Identity::Session
                } else {
                    Identity::Compartment(id.into())
                }
            }),
            Route::Managed(_) => Identity::Session,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aliases_keep_unlisted_apps_isolated() {
        let mut policy = LaunchPolicy::default();
        policy.set_default("editor", "@user").unwrap();
        assert_eq!(policy.identity("editor", &Route::Local), Identity::User);
        assert!(policy.set_default("../bad", "@user").is_err());
        policy.set_default("editor", "user").unwrap();
        assert_eq!(
            policy.identity("editor", &Route::Local),
            Identity::Compartment("user".into())
        );
        for id in ["foot", "editor"] {
            policy.set_default(id, "dev").unwrap();
            assert_eq!(
                policy.identity(id, &Route::Local),
                Identity::Compartment("dev".into())
            );
        }
        assert_eq!(
            policy.identity("browser", &Route::Local),
            Identity::Compartment("browser".into())
        );
        assert_eq!(
            LaunchPolicy::session().identity("browser", &Route::Local),
            Identity::Session
        );
    }

    #[test]
    fn defaults_cannot_override_a_fixed_account() {
        let mut policy = LaunchPolicy::default();
        for name in [
            "",
            "../dev",
            ".hidden",
            "with space",
            "system",
            "private",
            &"x".repeat(101),
        ] {
            assert!(policy.remember(name).is_err());
        }
        policy.set_default("editor", "dev").unwrap();
        policy.remember("dev").unwrap();
        assert_eq!(policy.compartments(), ["dev"]);
        policy.set_default("editor", "system").unwrap();
        assert_eq!(policy.identity("editor", &Route::Local), Identity::System);
        assert_eq!(
            policy.identity("editor", &Route::Managed("editor".into())),
            Identity::Session
        );
    }
}

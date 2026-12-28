//! Local menu configuration and action descriptions, independent of Wayland.

use anyhow::{ensure, Context, Result};
use lock_common::bar::{Menu, MenuOrigin, Slot};
use lock_common::launcher::{App, LaunchPolicy};
use lock_common::{auth, json::JsonValue};
use std::{fs::OpenOptions, io::Read, os::unix::fs::OpenOptionsExt, path::PathBuf};

const MAX_CONFIG: u64 = 64 * 1024;
pub(super) const MAX_OPTIONS: usize = 8;
const MAX_RIGHT: usize = 8;
pub(super) const REGIONS: [&str; 3] = ["left", "center", "right"];

#[derive(Default)]
pub(super) struct Config {
    pub timezone: Option<String>,
    pub launch: LaunchPolicy,
    pub apps: Vec<App>,
    pub app_dirs: Vec<PathBuf>,
    pub gateway: Option<Gateway>,
    pub regions: [Vec<Item>; 3],
}

fn parse_launch(value: &JsonValue) -> Result<LaunchPolicy> {
    check_fields(value, &["default", "compartments", "defaults"])?;
    let mut launch = match value.get("default") {
        None => LaunchPolicy::default(),
        Some(v) => match v.as_str() {
            Some("private") => LaunchPolicy::default(),
            Some("session") => LaunchPolicy::session(),
            _ => anyhow::bail!("launch.default must be private or session"),
        },
    };
    if let Some(list) = value.get("compartments") {
        for name in list.as_array().context("compartments must be a list")? {
            launch.remember(name.as_str().context("expected a compartment name")?)?;
        }
    }
    if let Some(defaults) = value.get("defaults") {
        for (id, name) in defaults.as_object().context("defaults must be a table")? {
            launch.set_default(id, name.as_str().context("expected a launch identity")?)?;
        }
    }
    Ok(launch)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ItemId {
    Local { region: usize, index: usize },
    Remote { publisher: u64, index: usize },
    Notifications,
    Apps,
    Windows,
}

impl ItemId {
    pub fn region(self) -> usize {
        match self {
            Self::Apps => 0,
            Self::Local { region, .. } => region,
            Self::Remote { .. } | Self::Notifications | Self::Windows => 2,
        }
    }
}

pub(super) struct Gateway {
    pub socket: PathBuf,
    pub uid: u32,
    pub json_rpc: bool,
}

pub(super) struct Item {
    pub label: Slot,
    pub behavior: Behavior,
}

pub(super) enum Behavior {
    Button(Choice),
    Menu {
        menu: Menu,
        choices: Vec<Choice>,
        image: Option<super::tray::Icon>,
    },
}

#[derive(Clone)]
pub(super) struct Choice {
    pub action: Option<Action>,
    pub input: Option<TextInput>,
}

#[derive(Clone)]
pub(super) struct TextInput {
    pub prompt: String,
    pub param: String,
}

#[derive(Clone)]
pub(super) struct Action {
    pub host: Option<String>,
    pub component: String,
    pub method: String,
    pub params: JsonValue,
}

impl Config {
    pub fn load() -> Result<Self> {
        if std::env::var_os("HOME").is_none() && std::env::var_os("XDG_CONFIG_HOME").is_none() {
            return Ok(Self::default());
        }
        Self::load_dir(&auth::config_dir()?)
    }

    fn load_dir(dir: &std::path::Path) -> Result<Self> {
        let path = dir.join("bar.toml");
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&path)
        {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            result => result.with_context(|| format!("open {}", path.display()))?,
        };
        ensure!(
            file.metadata()?.is_file(),
            "bar config must be a regular file"
        );
        let mut text = String::new();
        file.take(MAX_CONFIG + 1).read_to_string(&mut text)?;
        ensure!(text.len() as u64 <= MAX_CONFIG, "bar config is too large");
        Self::parse(&text).with_context(|| format!("parse {}", path.display()))
    }

    pub(super) fn parse(text: &str) -> Result<Self> {
        let root = menu_value(toml::Value::Table(text.parse()?), 0)?;
        check_fields(
            &root,
            &[
                "gateway", "apps", "app_dirs", "left", "center", "right", "launch", "timezone",
            ],
        )?;
        let mut app_dirs = Vec::new();
        if let Some(value) = root.get("app_dirs") {
            let dirs = value.as_array().context("app_dirs must be a list")?;
            ensure!(dirs.len() <= 64, "at most 64 application directories");
            for dir in dirs {
                let path = dir.as_str().context("app_dirs requires paths")?;
                ensure!(
                    path.starts_with('/') && !path.chars().any(char::is_control),
                    "app_dirs requires absolute paths"
                );
                app_dirs.push(PathBuf::from(path));
            }
        }
        let gateway = root.get("gateway").map(Gateway::parse).transpose()?;
        let mut apps = Vec::new();
        if let Some(list) = root.get("apps") {
            let list = list.as_array().context("apps must be a list")?;
            ensure!(list.len() <= 256, "at most 256 apps");
            ensure!(
                gateway.as_ref().is_some_and(|g| !g.json_rpc),
                "apps require an FVal gateway"
            );
            for app in list {
                check_fields(app, &["name", "unit", "host", "identity"])?;
                let token = |key| -> Result<String> {
                    let s = field(app, key)?;
                    ensure!(
                        s.len() <= 128
                            && s.bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b"_.-@".contains(&b)),
                        "invalid app {key}"
                    );
                    Ok(s.into())
                };
                let name = field(app, "name")?;
                ensure!(
                    name.len() <= 128 && !name.chars().any(char::is_control),
                    "invalid app name"
                );
                apps.push(App {
                    name: name.into(),
                    unit: token("unit")?,
                    host: app.get("host").map(|_| token("host")).transpose()?,
                    identity: app.get("identity").map(|_| token("identity")).transpose()?,
                });
            }
        }
        let mut regions = [Vec::new(), Vec::new(), Vec::new()];
        for (index, region) in REGIONS.into_iter().enumerate() {
            if let Some(value) = root.get(region) {
                regions[index] = if index == 2 {
                    parse_right(value, MenuOrigin::Config)?
                } else {
                    vec![Item::parse(value, MenuOrigin::Config)
                        .with_context(|| format!("{region} region"))?]
                };
            }
        }
        ensure!(
            gateway.is_some() || regions.iter().flatten().all(|item| !item.has_action()),
            "menu actions require a gateway socket and uid"
        );
        Ok(Self {
            timezone: root
                .get("timezone")
                .map(|v| {
                    v.as_str()
                        .context("timezone must be a string")
                        .map(str::to_owned)
                })
                .transpose()?,
            launch: root
                .get("launch")
                .map(parse_launch)
                .transpose()?
                .unwrap_or_default(),
            app_dirs,
            gateway,
            regions,
            apps,
        })
    }
}

// Local menus and live publishers use the same validation and action model.
fn menu_value(value: toml::Value, depth: usize) -> Result<JsonValue> {
    use toml::Value;
    ensure!(depth <= 32, "bar config nested too deeply");
    Ok(match value {
        Value::String(s) => JsonValue::Str(s),
        Value::Integer(n) => JsonValue::Int(n),
        Value::Boolean(b) => JsonValue::Bool(b),
        Value::Float(n) if n.is_finite() => JsonValue::Float(n),
        Value::Array(a) => JsonValue::Array(
            a.into_iter()
                .map(|v| menu_value(v, depth + 1))
                .collect::<Result<_>>()?,
        ),
        Value::Table(t) => JsonValue::Object(
            t.into_iter()
                .map(|(k, v)| Ok((k, menu_value(v, depth + 1)?)))
                .collect::<Result<_>>()?,
        ),
        _ => anyhow::bail!("quote dates and use finite numbers in bar.toml"),
    })
}

pub(super) fn parse_right(value: &JsonValue, origin: MenuOrigin) -> Result<Vec<Item>> {
    if let Some(items) = value.as_array() {
        ensure!(
            items.len() <= MAX_RIGHT,
            "right supports up to {MAX_RIGHT} items"
        );
        return items
            .iter()
            .map(|v| Item::parse(v, origin.clone()))
            .collect();
    }
    Ok(vec![Item::parse(value, origin)?])
}

impl Gateway {
    fn parse(value: &JsonValue) -> Result<Self> {
        check_fields(value, &["socket", "uid", "encoding"])?;
        let socket = PathBuf::from(field(value, "socket")?);
        ensure!(
            socket.is_absolute(),
            "gateway socket must be an absolute path"
        );
        let uid = value
            .get("uid")
            .and_then(JsonValue::as_u32)
            .context("gateway uid must be an unsigned integer")?;
        let json_rpc = match value.get("encoding").map(JsonValue::as_str) {
            None | Some(Some("fval")) => false,
            Some(Some("json-rpc")) => true,
            _ => anyhow::bail!("gateway encoding must be fval or json-rpc"),
        };
        Ok(Self {
            socket,
            uid,
            json_rpc,
        })
    }
}

impl Item {
    fn has_action(&self) -> bool {
        match &self.behavior {
            Behavior::Button(choice) => choice.action.is_some(),
            Behavior::Menu { choices, .. } => choices.iter().any(|choice| choice.action.is_some()),
        }
    }

    fn parse(value: &JsonValue, origin: MenuOrigin) -> Result<Self> {
        check_fields(value, &["text", "icon", "action", "options", "input"])?;
        let choice = |value: &JsonValue| {
            let mut choice = Choice::parse(value)?;
            if origin != MenuOrigin::Config {
                choice.action = None;
            }
            Ok::<_, anyhow::Error>(choice)
        };
        let label = label(value)?;
        let behavior = match value.get("options") {
            None => Behavior::Button(choice(value)?),
            Some(options) => {
                ensure!(
                    value.get("action").is_none() && value.get("input").is_none(),
                    "menu input and actions belong to individual options"
                );
                let options = options.as_array().context("options must be a list")?;
                ensure!(
                    (1..=MAX_OPTIONS).contains(&options.len()),
                    "options must contain 1–{MAX_OPTIONS} entries"
                );
                let (labels, choices): (Vec<_>, Vec<_>) = options
                    .iter()
                    .map(|option| {
                        check_fields(option, &["text", "icon", "action", "input"])?;
                        Ok((self::label(option)?, choice(option)?))
                    })
                    .collect::<Result<_>>()?;
                Behavior::Menu {
                    menu: Menu::options(origin, labels.iter()),
                    choices,
                    image: None,
                }
            }
        };
        Ok(Self { label, behavior })
    }
}

impl Choice {
    fn parse(value: &JsonValue) -> Result<Self> {
        let action = value.get("action").map(Action::parse).transpose()?;
        let input = value
            .get("input")
            .map(|input| {
                check_fields(input, &["prompt", "param"])?;
                let prompt = field(input, "prompt")?;
                ensure!(
                    prompt.chars().count() <= 96 && !prompt.chars().any(char::is_control),
                    "invalid input prompt"
                );
                let param = input
                    .get("param")
                    .map_or(Some("text"), JsonValue::as_str)
                    .context("input param must be a string")?;
                ensure!(
                    !param.is_empty()
                        && param.len() <= 64
                        && param
                            .bytes()
                            .all(|ch| ch.is_ascii_alphanumeric() || ch == b'_'),
                    "invalid input param"
                );
                Ok(TextInput {
                    prompt: prompt.into(),
                    param: param.into(),
                })
            })
            .transpose()?;
        Ok(Self { action, input })
    }
}

impl Action {
    fn parse(value: &JsonValue) -> Result<Self> {
        check_fields(value, &["host", "component", "method", "params"])?;
        let host = value
            .get("host")
            .map(|_| field(value, "host"))
            .transpose()?;
        let component = field(value, "component")?;
        let method = field(value, "method")?;
        for (kind, name) in [("component", component), ("method", method)]
            .into_iter()
            .chain(host.map(|host| ("host", host)))
        {
            ensure!(
                name.len() <= 256 && !name.chars().any(|ch| ch.is_control() || ch.is_whitespace()),
                "invalid action {kind}"
            );
        }
        let params = value
            .get("params")
            .cloned()
            .unwrap_or(JsonValue::Object(Vec::new()));
        ensure!(
            params.as_object().is_some(),
            "action params must be an object"
        );
        Ok(Self {
            host: host.map(str::to_owned),
            component: component.into(),
            method: method.into(),
            params,
        })
    }
}

fn check_fields(value: &JsonValue, allowed: &[&str]) -> Result<()> {
    let fields = value.as_object().context("expected an object")?;
    for (index, (key, _)) in fields.iter().enumerate() {
        ensure!(allowed.contains(&key.as_str()), "unknown field {key:?}");
        ensure!(
            !fields[..index].iter().any(|(seen, _)| seen == key),
            "duplicate field {key:?}"
        );
    }
    Ok(())
}

fn field<'a>(value: &'a JsonValue, name: &str) -> Result<&'a str> {
    value
        .get(name)
        .and_then(JsonValue::as_str)
        .filter(|value| !value.is_empty())
        .with_context(|| format!("{name} requires a nonempty string"))
}

fn label(value: &JsonValue) -> Result<Slot> {
    let slot = Slot::from_json(value, false).context("invalid text or icon")?;
    ensure!(!slot.is_empty(), "item requires text or an icon");
    Ok(slot)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_config_validates_compartment_names_and_deduplicates_defaults() {
        let c = Config::parse(
            r#"
            [launch]
            compartments = ["dev", "dev"]
            [launch.defaults]
            "org.example.App" = "dev"
            foot = "system"
            editor = "work"
            browser = "private"
        "#,
        )
        .unwrap();
        assert_eq!(c.launch.compartments(), ["dev", "work"]);
        assert!(Config::parse(r#"launch.compartments = ["../dev"]"#).is_err());
        assert!(Config::parse("launch.defaults.foot = 1000").is_err());
    }

    #[test]
    fn publisher_cannot_install_a_gateway_action() {
        let value = JsonValue::parse(r#"{"text":"App","options":[{"text":"Run","action":{"component":"mesh-init","method":"stop"}}]}"#).unwrap();
        let items = parse_right(&value, MenuOrigin::Publisher).unwrap();
        assert!(!items[0].has_action());
        let Behavior::Menu { menu, .. } = &items[0].behavior else {
            panic!()
        };
        assert_eq!(
            menu.select(0),
            Some(lock_common::bar::Selection::Publisher(0))
        );
    }

    #[test]
    fn timezone_override() {
        let config = Config::parse(r#"timezone = "America/Los_Angeles""#).unwrap();
        assert_eq!(config.timezone.as_deref(), Some("America/Los_Angeles"));
        assert!(Config::parse("timezone = 8").is_err());
    }

    #[test]
    fn extra_app_directories_need_no_gateway() {
        let config = Config::parse(r#"app_dirs = ["/opt/demo/apps"]"#).unwrap();
        assert_eq!(config.app_dirs, [PathBuf::from("/opt/demo/apps")]);
        for bad in [r#"["relative"]"#, r#""/opt/demo""#, "[null]"] {
            assert!(Config::parse(&format!("app_dirs = {bad}")).is_err());
        }
    }

    #[test]
    fn launcher_requires_named_units_and_an_fval_gateway() {
        let config =
            Config::parse(include_str!("../../../../examples/bar-mesh-init.toml")).unwrap();
        assert!(!config.gateway.unwrap().json_rpc);
        assert!(config.apps[0].host.is_none());
        assert_eq!(config.apps[0].identity.as_deref(), Some("browser"));
        assert_eq!(config.apps[1].host.as_deref(), Some("host4"));
        let example = include_str!("../../../../examples/bar-mesh-init.toml");
        for invalid in [
            example.replace("chrome-browser", "foo; exit"),
            example.replace("identity =", "uid ="),
            example.replace("unit =", "command ="),
            example.replace("\"fval\"", "\"json-rpc\""),
        ] {
            assert!(Config::parse(&invalid).is_err());
        }
    }

    #[test]
    fn example_has_a_menu_and_direct_actions() {
        let config = Config::parse(include_str!("../../../../examples/bar.toml")).unwrap();
        let Behavior::Menu { choices, .. } = &config.regions[0][0].behavior else {
            panic!("left slot should be a menu");
        };
        assert_eq!(
            choices[0]
                .action
                .as_ref()
                .unwrap()
                .params
                .get("limit")
                .and_then(JsonValue::as_i64),
            Some(5)
        );
        for region in &config.regions[1..] {
            assert!(matches!(region[0].behavior, Behavior::Button(_)));
        }
        assert!(Config::parse(r#"left = { text = "bad options", options = [] }"#).is_err());
        assert!(
            Config::parse(r#"gateway = { socket = "/tmp/gateway", uid = 123, uid = 456 }"#)
                .is_err()
        );
    }

    #[test]
    fn optional_toml_overrides_defaults() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        assert!(Config::load_dir(dir)?.app_dirs.is_empty());
        std::fs::write(dir.join("bar.toml"), "# extra apps\napp_dirs = ['/new']")?;
        assert_eq!(Config::load_dir(dir)?.app_dirs, [PathBuf::from("/new")]);
        std::fs::write(dir.join("bar.toml"), "invalid")?;
        assert!(Config::load_dir(dir).is_err());
        Ok(())
    }
}

//! Menu routing is assigned by the receiving adapter, never by the payload.
use crate::launcher::{Instance, Lifecycle};
use crate::notify::{service::Preview, Action};
use std::sync::Arc;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MenuOrigin {
    Config,
    Publisher,
    Card,
    Notification(u32),
    Instance(Instance, bool),
}

#[derive(Debug, PartialEq, Eq)]
pub enum Selection<'a> {
    Config(usize),
    Publisher(usize),
    Reply(&'a str),
    Notification(u32, &'a str),
    Cancel,
    ConfirmStop(&'a Instance),
    Control(&'a Instance, Lifecycle),
}

/// An immutable snapshot plus keyboard focus, shared by menu frontends.
#[derive(Clone)]
pub struct Menu {
    pub preview: Arc<Preview>,
    pub origin: MenuOrigin,
    pub cursor: usize,
}

impl Menu {
    /// Only a supervisor snapshot may supply lifecycle targets. Never parse
    /// an instance or operation out of a publisher's key or label.
    pub fn instance(instance: Instance, confirm_stop: bool) -> Self {
        let mut preview = Preview::new("", instance.label(), &instance.detail());
        preview.menu.push(Action::simple("", "Cancel"));
        if confirm_stop {
            preview.menu.push(Action::simple("", "Confirm stop"));
        } else {
            preview.menu.push(Action::simple(
                "",
                if instance.toggle() == Lifecycle::Freeze {
                    "Freeze"
                } else {
                    "Resume"
                },
            ));
            preview.menu.push(Action::simple("", "Stop…"));
        }
        Self::new(MenuOrigin::Instance(instance, confirm_stop), preview.into())
    }
    pub fn new(origin: MenuOrigin, preview: Arc<Preview>) -> Self {
        let cursor = preview.menu.iter().position(|a| !a.disabled).unwrap_or(0);
        Self {
            preview,
            origin,
            cursor,
        }
    }

    /// Convert positional choices to the same rows used for keyed callbacks.
    pub fn options<'a>(origin: MenuOrigin, labels: impl Iterator<Item = &'a super::Slot>) -> Self {
        let mut preview = Preview::new("", "", "");
        preview.menu = labels
            .map(|slot| {
                let mut row = Action::simple("", &slot.text);
                row.icon = slot.icon.map(String::from).unwrap_or_default();
                row
            })
            .collect();
        Self::new(origin, preview.into())
    }

    pub fn header(&self) -> bool {
        !matches!(self.origin, MenuOrigin::Config | MenuOrigin::Publisher)
    }

    pub fn step(&mut self, backwards: bool) {
        let rows = &self.preview.menu;
        for _ in rows {
            let step = if backwards { rows.len() - 1 } else { 1 };
            self.cursor = (self.cursor + step) % rows.len();
            if !rows[self.cursor].disabled {
                break;
            }
        }
    }

    pub fn select(&self, index: usize) -> Option<Selection<'_>> {
        let row = self.preview.menu.get(index).filter(|row| !row.disabled)?;
        Some(match self.origin {
            MenuOrigin::Config => Selection::Config(index),
            MenuOrigin::Publisher => Selection::Publisher(index),
            MenuOrigin::Card => Selection::Reply(&row.key),
            MenuOrigin::Notification(id) => Selection::Notification(id, &row.key),
            MenuOrigin::Instance(ref instance, confirm) => match (index, confirm) {
                (0, _) => Selection::Cancel,
                (1, true) => Selection::Control(instance, Lifecycle::Stop),
                (1, false) => Selection::Control(instance, instance.toggle()),
                (2, false) => Selection::ConfirmStop(instance),
                _ => return None,
            },
        })
    }
}

#[test]
fn stop_requires_a_second_selection_and_defaults_to_cancel() {
    let app = Instance::from_status("compartment-dev@1", 42, "running", None).unwrap();
    let menu = Menu::instance(app.clone(), false);
    assert_eq!(
        menu.select(1),
        Some(Selection::Control(&app, Lifecycle::Freeze))
    );
    assert_eq!(menu.select(2), Some(Selection::ConfirmStop(&app)));
    let confirm = Menu::instance(app.clone(), true);
    assert_eq!(confirm.select(confirm.cursor), Some(Selection::Cancel));
    assert_eq!(
        confirm.select(1),
        Some(Selection::Control(&app, Lifecycle::Stop))
    );
}

#[test]
fn origin_controls_dispatch_and_disabled_rows_are_skipped() {
    let mut preview = Preview::new("", "", "");
    let mut disabled = Action::simple("stop", "Stop");
    disabled.disabled = true;
    preview.menu = vec![disabled, Action::simple("freeze", "Freeze")];
    let mut menu = Menu::new(MenuOrigin::Card, preview.into());
    menu.step(true);
    assert_eq!(menu.cursor, 1);
    assert_eq!(menu.select(0), None);
    assert_eq!(menu.select(1), Some(Selection::Reply("freeze")));
    assert_eq!(
        Menu::new(MenuOrigin::Publisher, menu.preview).select(1),
        Some(Selection::Publisher(1))
    );
}

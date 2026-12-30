use super::{
    config::ItemId,
    desktop::{Desktop, Identity, Route},
    Config, Slot,
};
use lock_common::{
    launcher::{ranked, Instance, LaunchPolicy},
    window::{Entry, WindowRef},
};
use std::collections::HashMap;

pub(super) const PAGE: usize = 22;
pub(super) const ROW_HEIGHT: u32 = 32;

#[derive(Clone, PartialEq, Eq)]
pub(super) enum Selection<D = Desktop> {
    Desktop(D),
    App(usize),
    Instance(Instance),
    Window(WindowRef),
}

// Session only: no queries, window titles or executable arguments.
#[derive(Default)]
pub(super) struct Recent(Vec<Selection<String>>);

impl Recent {
    pub fn record(&mut self, selection: Selection) {
        let key = match selection {
            Selection::Desktop(app) => Selection::Desktop(app.id),
            Selection::Window(w) => Selection::Window(w),
            Selection::App(i) => Selection::App(i),
            Selection::Instance(_) => return,
        };
        self.0.retain(|old| *old != key);
        self.0.insert(0, key);
        self.0.truncate(64);
    }

    pub fn focus_changes(&mut self, old: &[Entry], new: &[Entry]) {
        for e in new.iter().filter(|e| e.window.active) {
            if !old
                .iter()
                .any(|p| p.window.active && p.host == e.host && p.window.id == e.window.id)
            {
                self.record(window_selection(e));
            }
        }
    }
}

impl Selection<String> {
    fn same_target(&self, other: &Selection) -> bool {
        match (self, other) {
            (Self::Desktop(a), Selection::Desktop(b)) => *a == b.id,
            (Self::Window(a), Selection::Window(b)) => a == b,
            (Self::App(a), Selection::App(b)) => a == b,
            _ => false,
        }
    }
}

fn window_selection(e: &Entry) -> Selection {
    Selection::Window(WindowRef {
        host: e.host.clone(),
        id: e.window.id,
    })
}

pub(super) struct Row {
    pub label: Slot,
    pub detail: Option<Slot>,
    pub image: Option<bytes::Bytes>,
    selection: Selection,
    keywords: String,
}

impl Row {
    pub fn selectable_identity(&self) -> bool {
        matches!(&self.selection, Selection::Desktop(d) if d.route == Route::Local)
    }
}

pub(super) struct Picker {
    pub title: String,
    pub choices: Vec<(String, Identity)>,
    pub cursor: usize,
    pub input: Option<String>,
    pub confirm_system: bool,
    pub error: Option<String>,
}

impl Picker {
    fn new(app: &Desktop, launch: &LaunchPolicy) -> Self {
        let default = launch.identity(&app.id, &app.route);
        let mut choices = vec![(
            format!("Private compartment · {}", app.id),
            Identity::Compartment(app.id.clone()),
        )];
        let mut add = |name: &str| {
            let id = Identity::Compartment(name.into());
            if !choices.iter().any(|(_, existing)| *existing == id) {
                choices.push((format!("{name} · Shared compartment"), id));
            }
        };
        for name in launch.compartments() {
            add(name);
        }
        if default == Identity::User {
            choices.push(("Shared files · /home/user".into(), Identity::User));
        }
        let cursor = choices.iter().position(|(_, id)| *id == default);
        if let Some(cursor) = cursor {
            choices[cursor].0.push_str("  (default)");
        }
        Self {
            title: format!("Launch {}", app.name),
            choices,
            cursor: cursor.unwrap_or(0),
            input: None,
            confirm_system: false,
            error: None,
        }
    }

    pub fn count(&self) -> usize {
        self.choices.len() + 2 // New compartment, Run as system
    }

    pub fn rows(&self, page: usize) -> usize {
        if self.input.is_some() || self.confirm_system {
            1
        } else {
            page.min(self.count())
        }
    }

    pub fn submit(&mut self, launch: &mut LaunchPolicy) -> Option<Identity> {
        if self.confirm_system {
            return Some(Identity::System);
        }
        if let Some(name) = &self.input {
            if let Err(err) = launch.remember(name) {
                self.error = Some(err.to_string());
                return None;
            }
            return Some(Identity::Compartment(name.clone()));
        }
        if self.cursor == self.choices.len() {
            self.input = Some(String::new());
            return None;
        }
        if self.cursor == self.choices.len() + 1 {
            self.confirm_system = true;
            return None;
        }
        self.choices.get(self.cursor).map(|(_, id)| id.clone())
    }
}

pub(super) struct Search {
    pub picker: Option<Picker>,
    pub open: Option<super::desktop::open::Open>,
    pub item: ItemId,
    pub query: String,
    pub rows: Vec<Row>,
    pub matches: Vec<usize>,
    pub cursor: usize,
    pub loading: bool,
    pub page: usize,
    navigated: bool,
}

impl Search {
    pub fn new(item: ItemId, config: &Config, windows: &[Entry], recent: &Recent) -> Self {
        let mut s = Self {
            picker: None,
            open: None,
            item,
            query: String::new(),
            rows: vec![],
            matches: vec![],
            cursor: 0,
            loading: matches!(item, ItemId::Apps | ItemId::Windows),
            page: PAGE,
            navigated: false,
        };
        if item == ItemId::Apps {
            for (i, app) in config.apps.iter().enumerate() {
                let text = match &app.host {
                    Some(host) => format!("{host}: {}", app.name),
                    None => app.name.clone(),
                };
                let host = app.host.as_deref().unwrap_or("local");
                let identity = app.identity.as_deref().unwrap_or_default();
                s.rows.push(Row {
                    detail: None,
                    image: None,
                    keywords: format!("{} {identity}@{host} {}", app.name, app.unit),
                    label: Slot {
                        text,
                        icon: Some('⠿'),
                    },
                    selection: Selection::App(i),
                });
            }
        }
        s.update_windows(windows, recent);
        s
    }

    pub fn add_instances(&mut self, instances: Vec<Instance>) {
        for instance in instances {
            let text = instance.label().to_owned();
            let detail = instance.detail();
            self.rows.push(Row {
                keywords: format!("instance compartment {text} {detail}"),
                label: Slot {
                    text,
                    icon: Some('⚙'),
                },
                detail: Some(Slot {
                    text: detail,
                    icon: None,
                }),
                image: None,
                selection: Selection::Instance(instance),
            });
        }
    }

    pub fn add_apps(
        &mut self,
        config: &Config,
        entries: Vec<Desktop>,
        windows: &[Entry],
        recent: &Recent,
    ) {
        self.loading = false;
        let previous = self.navigated.then(|| self.selected()).flatten();
        for entry in entries {
            if self.item == ItemId::Windows && entry.chrome.is_none() {
                continue;
            }
            if config.apps.iter().any(|a| {
                a.host.is_none()
                    && (a.unit == entry.id
                        || (entry.chrome.is_none() && a.name.eq_ignore_ascii_case(&entry.name)))
            }) {
                continue;
            }
            let identity = match &entry.route {
                Route::Local => "",
                Route::Managed(name) => name.as_str(),
            };
            let detail = entry.chrome.as_ref().map(|app| Slot {
                text: format!("Chrome · {}", app.detail()),
                icon: None,
            });
            self.rows.push(Row {
                keywords: format!(
                    "{} {identity}@local {} {}",
                    entry.name,
                    entry.id,
                    detail.as_ref().map_or("", |d| &d.text)
                ),
                image: entry.chrome.as_ref().and_then(|app| app.icon.clone()),
                detail,
                label: Slot {
                    text: entry.name.clone(),
                    icon: Some('⠿'),
                },
                selection: Selection::Desktop(entry),
            });
        }
        self.rebuild_windows(windows, recent, previous);
    }

    pub fn update_windows(&mut self, entries: &[Entry], recent: &Recent) {
        if self.open.is_some() {
            return;
        }
        let previous = self.selected();
        self.rebuild_windows(entries, recent, previous);
    }

    fn rebuild_windows(&mut self, entries: &[Entry], recent: &Recent, previous: Option<Selection>) {
        self.rows
            .retain(|r| !matches!(r.selection, Selection::Window(_)));
        // Chrome's crx_ class omits the profile. Never guess between profiles
        // or assign a local launcher's metadata to a remote window.
        let mut chrome = HashMap::new();
        for row in &self.rows {
            if let Selection::Desktop(d) = &row.selection {
                if let Some(app) = &d.chrome {
                    chrome.insert(d.id.clone(), Some((&d.name, app)));
                    chrome
                        .entry(format!("crx_{}", app.id))
                        .and_modify(|v| *v = None)
                        .or_insert(Some((&d.name, app)));
                }
            }
        }
        let mut counts = HashMap::new();
        fn key(e: &Entry) -> (&str, &str, &str) {
            (&e.host, &e.window.app, &e.window.title)
        }
        for e in entries {
            *counts.entry(key(e)).or_insert(0usize) += 1;
        }
        let mut rows = Vec::with_capacity(entries.len());
        for e in entries {
            let marker = match (e.keyboard, e.mouse) {
                (true, true) => "[KM]",
                (true, false) => "[K]",
                (false, true) => "[M]",
                _ => "",
            };
            let active = if e.window.active { "*" } else { "" };
            let host = if e.local {
                String::new()
            } else {
                format!("{}: ", e.host)
            };
            let mut name = e.window.app.clone();
            let mut image = None;
            if e.local {
                if let Some(Some((label, app))) = chrome.get(&name) {
                    name = format!("{label} · {}", app.detail());
                    image = app.icon.clone();
                }
            }
            if name.is_empty() {
                name = "Window".into();
            }
            let mut text = format!("{active}{marker} {host}{name}")
                .trim_start()
                .to_owned();
            if counts[&key(e)] > 1 {
                text = format!("#{:04x} {text}", e.window.id & 0xffff);
            }
            let keywords = format!(
                "{name} {} {} {marker} {} {text} {}",
                e.host,
                e.window.title,
                e.window.app,
                if e.local { "local" } else { "" }
            );
            rows.push(Row {
                label: Slot { text, icon: None },
                detail: Some(Slot {
                    text: e.window.title.clone(),
                    icon: Some('🗗'),
                }),
                image,
                selection: window_selection(e),
                keywords,
            });
        }
        self.rows.extend(rows);
        self.refresh(recent, previous);
    }

    fn refresh(&mut self, recent: &Recent, previous: Option<Selection>) {
        self.rows.sort_by_cached_key(|row| {
            let rank = recent
                .0
                .iter()
                .position(|s| s.same_target(&row.selection))
                .unwrap_or(usize::MAX);
            (rank, !matches!(row.selection, Selection::Window(_)))
        });
        self.rank();
        if let Some(previous) = previous {
            self.cursor = self
                .matches
                .iter()
                .position(|&i| self.rows[i].selection == previous)
                .unwrap_or(0);
        }
    }

    pub fn filter(&mut self) {
        self.navigated = false;
        self.rank();
    }

    fn rank(&mut self) {
        // Empty queries show recents. For equal text matches, switch to a
        // running window before offering another launch, preserving MRU ties.
        let mut order: Vec<_> = (0..self.rows.len()).collect();
        if self.item == ItemId::Windows {
            order.retain(|&i| matches!(self.rows[i].selection, Selection::Window(_)));
        }
        if !self.query.trim().is_empty() {
            order.sort_by_key(|&i| !matches!(self.rows[i].selection, Selection::Window(_)));
            self.matches = ranked(
                &self.query,
                order.iter().map(|&i| self.rows[i].keywords.as_str()),
            )
            .into_iter()
            .map(|i| order[i])
            .collect();
        } else {
            self.matches = order;
        }
        self.cursor = 0;
    }

    pub fn page_by(&mut self, direction: isize) {
        self.navigated = true;
        self.cursor = self
            .cursor
            .saturating_add_signed(direction * self.page as isize)
            .min(self.matches.len().saturating_sub(1));
    }

    pub fn step(&mut self, delta: isize) {
        self.navigated = true;
        self.cursor =
            (self.cursor as isize + delta).rem_euclid(self.matches.len().max(1) as isize) as usize;
    }

    pub fn selected(&self) -> Option<Selection> {
        self.matches
            .get(self.cursor)
            .map(|&i| self.rows[i].selection.clone())
    }

    pub fn pick(&mut self, launch: &LaunchPolicy) {
        if let Some(Selection::Desktop(app)) = self.selected() {
            if app.route == Route::Local {
                self.navigated = true;
                self.picker = Some(Picker::new(&app, launch));
            }
        }
    }

    pub fn back(&mut self) {
        if let Some(picker) = &mut self.picker {
            picker.error = None;
            if picker.confirm_system {
                picker.confirm_system = false;
            } else if picker.input.take().is_none() {
                self.picker = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lock_common::window::Window;

    #[test]
    fn picker_keeps_the_default_and_remembers_a_new_compartment_across_apps() {
        let mut config = Config::parse(
            r#"
            [launch]
            compartments = ["dev"]
            [launch.defaults]
            editor = "dev"
            terminal = "private"
        "#,
        )
        .unwrap();
        let recent = Recent::default();
        let mut search = Search::new(ItemId::Apps, &config, &[], &recent);
        let editor = Desktop::fixture("editor");
        let terminal = Desktop::fixture("terminal");
        search.add_apps(
            &config,
            vec![editor.clone(), terminal.clone()],
            &[],
            &recent,
        );
        search.query = "edt".into();
        search.filter();
        search.pick(&config.launch);
        let picker = search.picker.as_mut().unwrap();
        let shared = Identity::Compartment("dev".into());
        assert_eq!(picker.submit(&mut config.launch), Some(shared.clone()));
        picker.cursor = picker.count() - 1;
        assert_eq!(picker.submit(&mut config.launch), None);
        assert_eq!(picker.submit(&mut config.launch), Some(Identity::System));
        search.back();
        let picker = search.picker.as_mut().unwrap();
        picker.cursor = 0;
        assert_eq!(
            picker.submit(&mut config.launch),
            Some(Identity::Compartment("editor".into()))
        );
        picker.cursor = picker.choices.len();
        assert_eq!(picker.submit(&mut config.launch), None);
        picker.input = Some("../bad".into());
        assert_eq!(picker.submit(&mut config.launch), None);
        assert!(picker.error.is_some());
        picker.input = Some("work".into());
        let work = Identity::Compartment("work".into());
        assert_eq!(picker.submit(&mut config.launch), Some(work.clone()));
        assert_eq!(config.launch.identity(&editor.id, &editor.route), shared);
        search.back();
        search.back();
        assert!(search.picker.is_none());
        assert_eq!(search.query, "edt");
        assert!(search.selected() == Some(Selection::Desktop(editor)));
        let other = Picker::new(&terminal, &config.launch);
        assert_eq!(other.cursor, 0);
        assert!(other.choices.iter().any(|(_, id)| *id == work));
    }

    #[test]
    fn fixed_accounts_cannot_be_overridden() {
        let config = Config::parse(r#"launch.defaults.browser = "system""#).unwrap();
        let recent = Recent::default();
        let mut search = Search::new(ItemId::Apps, &config, &[], &recent);
        let mut browser = Desktop::fixture("browser");
        browser.route = Route::Managed("browser".into());
        assert_eq!(
            config.launch.identity(&browser.id, &browser.route),
            Identity::Session
        );
        search.add_apps(&config, vec![browser], &[], &recent);
        assert!(!search.rows[0].selectable_identity());
        search.pick(&config.launch);
        assert!(search.picker.is_none());
    }

    #[test]
    fn windows_split_titles_hide_local_hosts_and_distinguish_duplicates() {
        let local = Entry {
            host: "desk".into(),
            local: true,
            window: Window::new("Editor", "notes", false),
            keyboard: false,
            mouse: false,
        };
        let mut second = local.clone();
        second.window.id ^= 1;
        let mut remote = local.clone();
        remote.host = "tablet".into();
        remote.local = false;
        let mut s = Search::new(
            ItemId::Apps,
            &Config::default(),
            &[local, second, remote],
            &Recent::default(),
        );
        assert!(!s.rows[0].label.text.contains("desk"));
        assert_ne!(s.rows[0].label.text, s.rows[1].label.text);
        assert_eq!(s.rows[0].detail.as_ref().unwrap().text, "notes");
        assert_eq!(s.rows[2].label.text, "tablet: Editor");
        s.query = "desk".into();
        s.filter();
        assert_eq!(s.matches.len(), 2);
    }

    #[test]
    fn frozen_instance_is_searchable_without_a_window_or_desktop_file() {
        let config = Config::default();
        let recent = Recent::default();
        let mut s = Search::new(ItemId::Apps, &config, &[], &recent);
        s.query = "instance frozen dev".into();
        s.filter();
        let app = Instance::from_status("compartment-dev@1", 42, "frozen", None).unwrap();
        s.add_instances(vec![app.clone()]);
        s.add_apps(&config, vec![], &[], &recent);
        s.update_windows(&[], &recent);
        assert!(s.selected() == Some(Selection::Instance(app)));
    }

    #[test]
    fn combined_search_prefers_live_matches_and_keeps_launchers_after_close() {
        let mut config = Config::default();
        config.apps.push(lock_common::launcher::App {
            name: "Editor".into(),
            unit: "editor".into(),
            identity: None,
            host: None,
        });
        let mut entries = [Entry {
            host: "desk".into(),
            local: true,
            window: Window::new("Editor", "report", true),
            keyboard: true,
            mouse: false,
        }];
        let mut recent = Recent::default();
        recent.focus_changes(&[], &entries);
        recent.record(Selection::App(0));
        let mut s = Search::new(ItemId::Apps, &config, &entries, &recent);
        assert!(matches!(s.selected(), Some(Selection::App(0))));
        s.query = "editor".into();
        s.filter();
        assert!(s.selected() == Some(window_selection(&entries[0])));
        s.step(1);
        s.add_apps(&config, vec![], &entries, &recent);
        entries[0].window.title = "updated".into();
        s.update_windows(&entries, &recent);
        assert!(matches!(s.selected(), Some(Selection::App(0))));
        assert_eq!(s.matches.len(), 2);
        s.update_windows(&[], &recent);
        assert_eq!(s.matches.len(), 1);
        assert!(matches!(s.selected(), Some(Selection::App(0))));
    }

    #[test]
    fn focus_history_is_bounded_and_title_changes_do_not_promote() {
        let mut recent = Recent::default();
        let mut entries = [Entry {
            host: "desk".into(),
            local: true,
            window: Window::new("editor", "notes", true),
            keyboard: false,
            mouse: false,
        }];
        for i in 0..100 {
            recent.record(Selection::App(i));
        }
        recent.focus_changes(&[], &entries);
        recent.record(Selection::App(99));
        let old = entries.clone();
        entries[0].window.title = "notes*".into();
        recent.focus_changes(&old, &entries);
        assert_eq!(recent.0.len(), 64);
        assert!(matches!(recent.0[0], Selection::App(99)));
        assert!(recent.0[1].same_target(&window_selection(&entries[0])));
    }

    #[test]
    fn labels_show_only_names_and_remote_hosts() {
        let mut config = Config::default();
        for host in [None, Some("host4".into())] {
            config.apps.push(lock_common::launcher::App {
                name: "Chrome".into(),
                unit: "chrome-browser".into(),
                identity: Some("browser".into()),
                host,
            });
        }
        let mut search = Search::new(ItemId::Apps, &config, &[], &Recent::default());
        assert_eq!(search.rows[0].label.text, "Chrome");
        assert_eq!(search.rows[1].label.text, "host4: Chrome");
        search.query = "local browser".into();
        search.filter();
        assert_eq!(search.matches, [0]);
    }

    #[test]
    fn live_results_keep_the_host_and_window_id_across_pages() {
        let mut entries: Vec<_> = (0..PAGE + 3)
            .map(|i| Entry {
                local: false,
                host: format!("host{i}"),
                window: Window {
                    id: 42,
                    ..Window::new("editor", "notes", false)
                },
                mouse: false,
                keyboard: false,
            })
            .collect();
        let recent = Recent::default();
        let mut search = Search::new(ItemId::Windows, &Config::default(), &entries, &recent);
        search.page_by(-1);
        assert_eq!(search.cursor, 0);
        search.step(-1);
        search.page_by(1);
        assert_eq!(search.cursor, entries.len() - 1);
        assert!(search.cursor >= PAGE);
        let selected = search.selected().unwrap();
        entries.reverse();
        search.update_windows(&entries, &recent);
        assert_eq!(search.cursor, 0);
        assert!(search.selected() == Some(selected));
        search.query = format!("nots hst{}", PAGE + 2);
        search.filter();
        assert_eq!(search.matches.len(), 1);
        search.update_windows(&[], &recent);
        search.step(1);
        assert!(search.selected().is_none());
    }
}

//! Bar publishers: legacy one-shot captions and connection-scoped right items.

use super::config::{parse_right, Behavior, Item, ItemId};
use anyhow::{Context, Result};
use lock_common::notify::{service::Preview, wire};
use lock_common::{
    ipc,
    json::{self, JsonValue},
    local,
};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    os::unix::{
        fs::MetadataExt,
        net::{UnixListener, UnixStream},
    },
    path::PathBuf,
    time::{Duration, Instant},
};

const MAX_FRAME: usize = 64 * 1024;
const MAX_PENDING: usize = 8 * 1024;
const MAX_PUBLISHERS: usize = 16;
const MAX_CLIENTS: usize = MAX_PUBLISHERS + 8;
const READ_TIMEOUT: Duration = Duration::from_secs(2);

use lock_common::bar::{Menu, MenuOrigin, Slot, APPS, NOTIFICATIONS, WINDOWS};

struct Endpoint {
    _dir: File,
    path: PathBuf,
    identity: (u64, u64),
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        if fs::symlink_metadata(&self.path)
            .is_ok_and(|meta| (meta.dev(), meta.ino()) == self.identity)
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

pub(super) struct Input {
    pub listener: UnixListener,
    _endpoint: Option<Endpoint>,
    publisher_uid: u32,
    clients: Vec<Client>,
    next_publisher: u64,
    tray: Vec<TrayItem>,
    tray_changed: bool,
}

struct TrayItem {
    id: String,
    publisher: u64,
    item: Item,
    choices: super::tray::Choices,
}

fn card_item(card: std::sync::Arc<Preview>, image: Option<super::tray::Icon>) -> Item {
    let icon = super::render::symbol(&card.icon);
    let text = if icon.is_some() {
        String::new()
    } else {
        card.title.clone()
    };
    Item {
        label: Slot { text, icon },
        behavior: Behavior::Menu {
            menu: Menu::new(MenuOrigin::Card, card),
            choices: vec![],
            image,
        },
    }
}

struct Client {
    publisher: u64,
    stream: UnixStream,
    frame: Vec<u8>,
    since: Instant,
    items: Option<Vec<Item>>,
    pending: Vec<u8>,
}

#[derive(Default)]
pub(super) struct Update {
    pub search: Option<ItemId>,
    pub open: Vec<(String, super::desktop::open::Reply)>,
    pub caption: Option<Slot>,
    pub publications_changed: bool,
}

impl Input {
    pub fn pending(&self) -> bool {
        self.clients.iter().any(|c| c.items.is_none())
    }

    pub fn bind() -> Result<Self> {
        let dir = local::directory(true)?;
        let (listener, path) = local::bind_control(&dir, "bar.sock")?;
        let meta = fs::symlink_metadata(&path)?;
        let endpoint = Endpoint {
            _dir: dir,
            path,
            identity: (meta.dev(), meta.ino()),
        };
        Self::new(listener, Some(endpoint), unsafe { libc::geteuid() })
    }

    fn new(listener: UnixListener, endpoint: Option<Endpoint>, publisher_uid: u32) -> Result<Self> {
        listener.set_nonblocking(true)?;
        Ok(Self {
            listener,
            _endpoint: endpoint,
            publisher_uid,
            clients: Vec::new(),
            next_publisher: 0,
            tray: Vec::new(),
            tray_changed: false,
        })
    }

    pub fn items(&self) -> impl DoubleEndedIterator<Item = (ItemId, &Item)> {
        self.clients
            .iter()
            .flat_map(|client| {
                client
                    .items
                    .as_deref()
                    .unwrap_or_default()
                    .iter()
                    .enumerate()
                    .map(|(index, item)| {
                        (
                            ItemId::Remote {
                                publisher: client.publisher,
                                index,
                            },
                            item,
                        )
                    })
            })
            .chain(self.tray.iter().map(|t| {
                (
                    ItemId::Remote {
                        publisher: t.publisher,
                        index: 0,
                    },
                    &t.item,
                )
            }))
    }

    pub fn clear_tray(&mut self) {
        self.tray.clear();
        self.tray_changed = true;
    }

    pub fn update_tray(&mut self, update: super::tray::Update) {
        if update.id.is_empty() {
            // The desktop watcher restarted. Private buses have separate leases.
            self.tray.retain(|entry| !entry.id.starts_with(':'));
            self.tray_changed = true;
            return;
        }
        let pos = self.tray.iter().position(|t| t.id == update.id);
        if let Some(i) = pos {
            self.tray.remove(i);
        }
        if let Some((card, choices, image)) = update.card {
            // New identity for each revision, so old hit boxes cannot select a new item.
            self.tray.insert(
                pos.unwrap_or(self.tray.len()),
                TrayItem {
                    id: update.id,
                    publisher: self.next_publisher,
                    item: card_item(card, image),
                    choices,
                },
            );
            self.next_publisher = self.next_publisher.wrapping_add(1);
        }
        self.tray_changed = true;
    }

    pub fn select_card(&mut self, publisher: u64, key: &str) {
        if let Some(entry) = self.tray.iter().find(|t| t.publisher == publisher) {
            let _ = entry.choices.try_send(key.to_owned());
            return;
        }
        let Some(client) = self.clients.iter_mut().find(|c| c.publisher == publisher) else {
            return;
        };
        let Ok(frame) = wire::target(1, Some(key)) else {
            return;
        };
        if client.pending.len() + frame.len() <= MAX_PENDING {
            client.pending.extend_from_slice(&frame);
        }
    }

    pub fn send_selection(
        &mut self,
        publisher: u64,
        index: usize,
        option: Option<usize>,
        text: Option<String>,
    ) {
        let Some(client) = self
            .clients
            .iter_mut()
            .find(|client| client.publisher == publisher)
        else {
            return;
        };
        let mut event = vec![
            ("event", JsonValue::Str("selection".into())),
            ("item", JsonValue::Int(index as i64)),
        ];
        if let Some(option) = option {
            event.push(("option", JsonValue::Int(option as i64)));
        }
        if let Some(text) = text {
            event.push(("text", JsonValue::Str(text)));
        }
        let line = json::obj(event).to_json_string();
        if client.pending.len() + line.len() < MAX_PENDING {
            client.pending.extend_from_slice(line.as_bytes());
            client.pending.push(b'\n');
        } else {
            // Do not silently deliver an incomplete sequence.
            let _ = client.stream.shutdown(std::net::Shutdown::Both);
        }
    }

    pub fn poll(&mut self) -> Update {
        for _ in 0..MAX_CLIENTS {
            let Ok((stream, _)) = self.listener.accept() else {
                break;
            };
            if self.clients.len() < MAX_CLIENTS
                && ipc::peer_uid(&stream).ok() == Some(self.publisher_uid)
                && stream.set_nonblocking(true).is_ok()
            {
                self.clients.push(Client {
                    publisher: self.next_publisher,
                    stream,
                    frame: Vec::new(),
                    since: Instant::now(),
                    items: None,
                    pending: Vec::new(),
                });
                self.next_publisher = self.next_publisher.wrapping_add(1);
            }
        }

        let mut update = Update::default();
        update.publications_changed = std::mem::take(&mut self.tray_changed);
        let mut publishers = self.clients.iter().filter(|c| c.items.is_some()).count();
        self.clients.retain_mut(|client| {
            if client.items.is_some() {
                if !client.flush() {
                    update.publications_changed = true;
                    return false;
                }
                if !client.pending.is_empty() {
                    return true;
                }
                match client.replace() {
                    Ok(false) => return true,
                    Ok(true) => {
                        client.publisher = self.next_publisher;
                        self.next_publisher = self.next_publisher.wrapping_add(1);
                        update.publications_changed = true;
                        return client.flush();
                    }
                    Err(_) => {
                        update.publications_changed = true;
                        return false;
                    }
                }
            }
            if client.since.elapsed() >= READ_TIMEOUT {
                return false;
            }
            let mut buf = [0; 4096];
            let bytes = match client.stream.read(&mut buf) {
                Ok(0) => return false,
                Ok(len) => &buf[..len],
                Err(e) => {
                    return matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    )
                }
            };
            // A numeric frame can contain 0x0a, including in its length.
            let binary = client.frame.first().or(bytes.first()) == Some(&0xf4);
            let newline = if binary {
                None
            } else {
                bytes.iter().position(|&byte| byte == b'\n')
            };
            let tail = &bytes[..newline.unwrap_or(bytes.len())];
            if client.frame.len() + tail.len() > MAX_FRAME {
                return false;
            }
            client.frame.extend_from_slice(tail);
            if binary {
                if self.publisher_uid != unsafe { libc::geteuid() } {
                    return false;
                }
                match lock_common::fval_rpc::probe_record_end(&client.frame, MAX_FRAME) {
                    Ok(None) => return true,
                    Ok(Some(end)) if end == client.frame.len() => (),
                    _ => return false,
                }
                match client.frame.as_slice() {
                    APPS => update.search = Some(ItemId::Apps),
                    WINDOWS => update.search = Some(ItemId::Windows),
                    NOTIFICATIONS => update.search = Some(ItemId::Notifications),
                    frame => {
                        if let Ok(wire::Message::Publish(n)) = wire::decode(frame) {
                            if publishers >= MAX_PUBLISHERS {
                                return false;
                            }
                            publishers += 1;
                            let card = Preview::from_notification(&n.into());
                            client.items = Some(vec![card_item(card.into(), None)]);
                            client.frame = Vec::new();
                            update.publications_changed = true;
                            return true;
                        }
                        if let (Ok(target), Ok(stream)) = (
                            lock_common::bar::decode_open(frame),
                            client.stream.try_clone(),
                        ) {
                            update
                                .open
                                .push((target, super::desktop::open::Reply::new(stream)));
                        }
                    }
                }
                return false;
            }
            if newline.is_none() {
                return true;
            }
            let Some(value) = std::str::from_utf8(&client.frame)
                .ok()
                .and_then(|line| JsonValue::parse(line).ok())
            else {
                return false;
            };
            if let Some(items) = value.get("right") {
                if publishers >= MAX_PUBLISHERS
                    || value.as_object().is_none_or(|fields| fields.len() != 1)
                    || newline != Some(bytes.len() - 1)
                {
                    return false;
                }
                match parse_right(items, MenuOrigin::Publisher) {
                    Ok(items) => {
                        publishers += 1;
                        client.frame = Vec::new();
                        client.items = Some(items);
                        client.pending.extend_from_slice(b"{\"event\":\"shown\"}\n");
                        let ready = client.flush();
                        update.publications_changed |= ready;
                        return ready;
                    }
                    Err(_) => return false,
                }
            }
            if client.frame.len() <= 4096 {
                if let Some(slot) = Slot::from_json(&value, true) {
                    update.caption = Some(slot);
                    let _ = client.stream.write_all(b"OK\n");
                }
            }
            false
        });
        update
    }
}

impl Client {
    // JSONL publishers wait for "shown" before sending the next snapshot.
    // Earlier selections precede that ack, including during partial reads.
    fn replace(&mut self) -> Result<bool> {
        let mut buf = [0; 4096];
        let n = match self.stream.read(&mut buf) {
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                return Ok(false)
            }
            other => other?,
        };
        anyhow::ensure!(
            n != 0 && self.frame.len() + n <= MAX_FRAME,
            "closed or oversized"
        );
        anyhow::ensure!(
            !self
                .items
                .iter()
                .flatten()
                .any(|item| matches!(&item.behavior, Behavior::Menu { menu, .. } if menu.origin == MenuOrigin::Card)),
            "single FVal publication"
        );
        self.frame.extend_from_slice(&buf[..n]);
        let Some(end) = self.frame.iter().position(|b| *b == b'\n') else {
            return Ok(false);
        };
        anyhow::ensure!(end + 1 == self.frame.len(), "wait for shown");
        let value = JsonValue::parse(std::str::from_utf8(&self.frame[..end])?)?;
        anyhow::ensure!(
            value.as_object().is_some_and(|fields| fields.len() == 1),
            "invalid publication"
        );
        self.items = Some(parse_right(
            value.get("right").context("missing right")?,
            MenuOrigin::Publisher,
        )?);
        self.frame = Vec::new();
        self.pending.extend_from_slice(b"{\"event\":\"shown\"}\n");
        Ok(true)
    }

    fn flush(&mut self) -> bool {
        if self.pending.is_empty() {
            return true;
        }
        match self.stream.write(&self.pending) {
            Ok(0) => false,
            Ok(n) => {
                self.pending.drain(..n);
                true
            }
            Err(err) => matches!(
                err.kind(),
                io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader},
        os::{linux::net::SocketAddrExt, unix::net::SocketAddr},
    };

    #[test]
    fn launcher_is_visible_and_clickable_without_configuration() {
        use super::super::{render, Config, Contents, HEIGHT};
        let dir = tempfile::tempdir().unwrap();
        let listener = UnixListener::bind(dir.path().join("bar.sock")).unwrap();
        let input = Input::new(listener, None, unsafe { libc::geteuid() }).unwrap();
        let contents = Contents {
            status: &Default::default(),
            font: &render::Typeface::new(18.),
            search_font: &render::Typeface::new(21.),
            config: &Config::default(),
            input: &input,
            caption: &Slot::default(),
            notifications: &Default::default(),
            notification_item: None,
        };
        let mut pixels = vec![0; 800 * HEIGHT as usize * 4];
        let hits = render::paint(&mut pixels, (800, HEIGHT), 1, &contents, None);
        assert!(hits.iter().any(|(rect, target)| matches!(
            target,
            render::Target::Item(ItemId::Apps)
        ) && rect.contains((16., 12.))));
        assert!(pixels.chunks_exact(4).any(|px| px != &pixels[..4]));

        use super::super::{
            desktop::Desktop,
            search::{Recent, Search, ROW_HEIGHT},
            Panel,
        };
        let recent = Recent::default();
        let mut search = Search::new(ItemId::Apps, contents.config, &[], &recent);
        search.add_apps(
            contents.config,
            vec![Desktop::fixture("demo")],
            &[],
            &recent,
        );
        let mut panel = Panel::Search(search);
        let height = HEIGHT + ROW_HEIGHT * 4;
        let mut pixels = vec![0; 800 * height as usize * 4 * 4];
        let hits = render::paint(&mut pixels, (800, height), 2, &contents, Some(&panel));
        let point = (780., f64::from(HEIGHT + ROW_HEIGHT + 4));
        let mut at_arrow = hits.iter().filter(|(rect, _)| rect.contains(point));
        assert!(matches!(
            at_arrow.next(),
            Some((_, render::Target::Pick(0)))
        ));
        assert!(at_arrow.next().is_none());
        let Panel::Search(search) = &mut panel else {
            unreachable!()
        };
        search.pick(&contents.config.launch);
        let hits = render::paint(&mut pixels, (800, height), 2, &contents, Some(&panel));
        assert!(hits
            .iter()
            .any(|(r, t)| r.contains(point) && matches!(t, render::Target::Identity(0))));
        assert!(hits.iter().any(|(_, t)| matches!(t, render::Target::Back)));
        assert!(!hits
            .iter()
            .any(|(_, t)| matches!(t, render::Target::Result(_))));
    }

    #[test]
    fn publishers_leave_room_for_commands_and_dropped_open_replies() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("bar.sock");
        let mut input = Input::new(UnixListener::bind(&path)?, None, unsafe { libc::geteuid() })?;
        let mut publishers = Vec::new();
        for _ in 0..MAX_CLIENTS {
            let mut client = UnixStream::connect(&path)?;
            client.write_all(b"{\"right\":[]}\n")?;
            publishers.push(client);
            input.poll();
        }
        assert_eq!(input.clients.len(), MAX_PUBLISHERS);
        UnixStream::connect(&path)?.write_all(WINDOWS)?;
        let mut open = UnixStream::connect(&path)?;
        open.set_read_timeout(Some(Duration::from_secs(1)))?;
        open.write_all(&lock_common::bar::open_frame("/demo")?)?;
        let update = input.poll();
        assert_eq!(update.search, Some(ItemId::Windows));
        assert_eq!(update.open.len(), 1);
        drop(update);
        let mut result = Vec::new();
        open.read_to_end(&mut result)?;
        assert_eq!(result, [0xf4, 3, 1, 6, 4, 0xff]);
        Ok(())
    }

    #[test]
    fn native_card_returns_opaque_key_and_expires() {
        use lock_common::notify::{Action, IncomingNotification};
        let addr = SocketAddr::from_abstract_name(format!("card-{}", std::process::id())).unwrap();
        let mut input = Input::new(UnixListener::bind_addr(&addr).unwrap(), None, unsafe {
            libc::geteuid()
        })
        .unwrap();
        let mut socket = UnixStream::connect_addr(&addr).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let card = IncomingNotification {
            summary: "Mail".into(),
            app_icon: "mail".into(),
            actions: vec![Action::simple("reply", "Reply")],
            ..Default::default()
        };
        socket
            .write_all(&wire::publish(&card, None).unwrap())
            .unwrap();
        assert!(input.poll().publications_changed);
        let Some((ItemId::Remote { publisher, .. }, item)) = input.items().next() else {
            panic!()
        };
        assert_eq!(item.label.icon, Some('✉'));
        input.select_card(publisher, "reply");
        input.poll();
        let expected = wire::target(1, Some("reply")).unwrap();
        let mut bytes = vec![0; expected.len()];
        socket.read_exact(&mut bytes).unwrap();
        assert_eq!(bytes, expected);
        drop(socket);
        assert!(input.poll().publications_changed);
        assert!(input.items().next().is_none());
    }

    #[test]
    fn selection_goes_only_to_the_publisher_and_items_leave_on_eof() {
        let address =
            SocketAddr::from_abstract_name(format!("bar-publication-{}", std::process::id()))
                .unwrap();
        let listener = UnixListener::bind_addr(&address).unwrap();
        let mut input = Input::new(listener, None, unsafe { libc::geteuid() }).unwrap();
        let connect = |record: &[u8]| {
            let mut stream = UnixStream::connect_addr(&address).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(1)))
                .unwrap();
            stream.write_all(record).unwrap();
            BufReader::new(stream)
        };
        let mut first = connect(br#"{"right":[{"text":"First"}]}"#);
        first.get_mut().write_all(b"\n").unwrap();
        let mut second = connect(br#"{"right":{"text":"Second","options":[{"text":"Skip"},{"text":"Reply","input":{"prompt":"Message"}}]}}"#);
        second.get_mut().write_all(b"\n").unwrap();
        let line = |client: &mut BufReader<UnixStream>| {
            let mut line = String::new();
            client.read_line(&mut line).unwrap();
            line
        };
        assert!(input.poll().publications_changed);
        assert_eq!(line(&mut first), "{\"event\":\"shown\"}\n");
        assert_eq!(line(&mut second), "{\"event\":\"shown\"}\n");
        let Some((ItemId::Remote { publisher, index }, _)) = input.items().next_back() else {
            panic!("expected a remote item");
        };
        input.send_selection(publisher, index, Some(1), Some("a \"reply\"".into()));
        input.poll();
        assert_eq!(
            line(&mut second),
            "{\"event\":\"selection\",\"item\":0,\"option\":1,\"text\":\"a \\\"reply\\\"\"}\n"
        );
        first.get_mut().set_nonblocking(true).unwrap();
        assert_eq!(
            first.read(&mut [0]).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        second.get_mut().write_all(b"{\"right\":").unwrap();
        assert!(!input.poll().publications_changed);
        second
            .get_mut()
            .write_all(b"{\"icon\":\"+\",\"text\":\"Changed\"}}\n")
            .unwrap();
        assert!(input.poll().publications_changed);
        assert_eq!(line(&mut second), "{\"event\":\"shown\"}\n");
        input.send_selection(publisher, index, None, None);
        let Some((
            ItemId::Remote {
                publisher: new,
                index,
            },
            item,
        )) = input.items().next_back()
        else {
            panic!()
        };
        assert_eq!(item.label.text, "Changed");
        assert_ne!(publisher, new);
        input.send_selection(new, index, None, None);
        input.poll();
        assert_eq!(line(&mut second), "{\"event\":\"selection\",\"item\":0}\n");
        drop(second);
        assert!(input.poll().publications_changed);
        assert_eq!(
            input
                .items()
                .map(|(_, item)| item.label.text.as_str())
                .collect::<Vec<_>>(),
            ["First"]
        );
    }
}

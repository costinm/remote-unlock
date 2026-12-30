//! SNI and DBusMenu adapter. All calls stay on the registering session bus.
use anyhow::{ensure, Context, Result};
use calloop::channel;
use futures_util::{
    future::{select, Either},
    StreamExt,
};
use lock_common::notify::{service::Preview, wire, Action, IncomingNotification};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
    time::Duration,
};
use zbus::{
    fdo,
    message::{Header, Type},
    object_server::SignalEmitter,
    wire::{OwnedObjectPath, OwnedVariant, Variant},
    Connection, MatchRule, MessageStream,
};
use zruntime::mpmc;

pub type Choices = mpmc::Sender<String>;
type LoadIcon = fn() -> Option<bytes::Bytes>;

#[derive(Clone)]
pub struct Events {
    pub updates: channel::SyncSender<Update>,
    pub chrome_icon: LoadIcon,
    pub known_symbol: fn(&str) -> bool,
}

impl Events {
    // Backpressure only the publishing item, never the shared bus executor.
    async fn update(&self, mut update: Update) -> Result<()> {
        use std::sync::mpsc::TrySendError;
        loop {
            match self.updates.try_send(update) {
                Ok(()) => return Ok(()),
                Err(TrySendError::Disconnected(_)) => anyhow::bail!("bar closed"),
                Err(TrySendError::Full(value)) => update = value,
            }
            zruntime::SharedRuntime::current()?
                .sleep(Duration::from_millis(16))
                .await;
        }
    }
}

pub struct Update {
    pub id: String,
    pub card: Option<(Arc<Preview>, mpmc::Sender<String>, Option<Icon>)>,
}

#[derive(Clone, PartialEq, Eq)]
pub struct Icon {
    pub side: usize,
    pub rgba: bytes::Bytes,
}

// SNI a(iiay): square pixmaps in network-order ARGB. Only copy the chosen size.
fn pixmap(value: &OwnedVariant) -> Option<Icon> {
    let sizes = <&zbus::wire::Array>::try_from(value).ok()?;
    let (side, pixels) = sizes
        .inner()
        .iter()
        .filter_map(|v| {
            let Variant::Structure(s) = v else {
                return None;
            };
            let [Variant::I32(w), Variant::I32(h), Variant::Array(data)] = s.fields() else {
                return None;
            };
            let side = usize::try_from(*w).ok()?;
            (w == h && (1..=256).contains(&side) && data.len() == 4 * side * side)
                .then_some((side, data.inner()))
        })
        .min_by_key(|(side, _)| side.abs_diff(32))?;
    let mut rgba = Vec::with_capacity(pixels.len());
    for pixel in pixels.chunks_exact(4) {
        let [Variant::U8(a), Variant::U8(r), Variant::U8(g), Variant::U8(b)] = pixel else {
            return None;
        };
        rgba.extend_from_slice(&[*r, *g, *b, *a]);
    }
    Some(Icon {
        side,
        rgba: rgba.into(),
    })
}

fn tray_icon(props: &Props, chrome_icon: LoadIcon) -> Option<Icon> {
    if let Some(image) = props.get("IconPixmap").and_then(pixmap) {
        return Some(image);
    }
    // Some Chrome builds publish only a generated ID. Never follow a
    // publisher's IconThemePath or treat its icon name as a filesystem path.
    if !["Id", "Title", "IconName"].iter().any(|key| {
        let name = string(props, key).to_ascii_lowercase();
        name.starts_with("chrome_status_ic")
            || matches!(name.as_str(), "google-chrome" | "google chrome")
    }) {
        return None;
    }
    chrome_icon().map(|rgba| Icon { side: 32, rgba })
}

const WATCHER: &str = "org.kde.StatusNotifierWatcher";
const ITEM: &str = "org.kde.StatusNotifierItem";
const MENU: &str = "com.canonical.dbusmenu";
const BUS: &str = "org.freedesktop.DBus";

#[derive(Clone)]
struct Watcher(Arc<Mutex<HashSet<String>>>, Events, String);

pub(super) fn register(
    builder: zbus::connection::Builder<'_>,
    events: Events,
    scope: String,
) -> zbus::connection::Builder<'_> {
    builder
        .serve_at(
            "/StatusNotifierWatcher",
            Watcher(Default::default(), events, scope),
        )
        .name(WATCHER)
}

pub(crate) async fn owner(conn: &Connection, name: &str) -> Result<String> {
    Ok(conn
        .call_method(
            Some(BUS),
            "/org/freedesktop/DBus",
            Some(BUS),
            "GetNameOwner",
            &(name,),
        )
        .await?
        .body()
        .deserialize()?)
}

#[zbus::interface(name = "org.kde.StatusNotifierWatcher")]
impl Watcher {
    #[zbus(property)]
    fn registered_status_notifier_items(&self) -> Vec<String> {
        self.0.lock().unwrap().iter().cloned().collect()
    }
    #[zbus(property)]
    fn is_status_notifier_host_registered(&self) -> bool {
        true
    }
    #[zbus(property)]
    fn protocol_version(&self) -> i32 {
        0
    }

    async fn register_status_notifier_item(
        &self,
        service: &str,
        #[zbus(header)] header: Header<'_>,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        let sender = header
            .sender()
            .ok_or_else(|| fdo::Error::AccessDenied("missing sender".into()))?
            .to_string();
        let (name, path) = if service.starts_with('/') {
            (sender.clone(), service.to_owned())
        } else {
            (service.to_owned(), "/StatusNotifierItem".to_owned())
        };
        if path.len() > 512
            || OwnedObjectPath::try_from(path.clone()).is_err()
            || owner(emitter.connection(), &name).await.as_deref().ok() != Some(&sender)
        {
            return Err(fdo::Error::AccessDenied(
                "register only your own item".into(),
            ));
        }
        let id = format!("{sender}{path}");
        {
            let mut items = self.0.lock().unwrap();
            if items.contains(&id) {
                return Ok(());
            }
            if items.len() >= 16 {
                return Err(fdo::Error::LimitsExceeded("tray full".into()));
            }
            items.insert(id.clone());
        }
        let this = self.clone();
        let emitter = emitter.into_owned();
        zruntime::spawn(async move {
            let _ = Self::status_notifier_item_registered(&emitter, &id).await;
            let _ = this
                .registered_status_notifier_items_changed(&emitter)
                .await;
            // Join separately so a panicking item cannot strand its registration.
            let conn = emitter.connection().clone();
            let events = this.1.clone();
            let item_id = format!("{}{id}", this.2);
            let task = zruntime::spawn(async move {
                serve_item(&conn, &sender, &name, &path, &item_id, &events).await
            });
            match task.await {
                Ok(Ok(())) => (),
                Ok(Err(e)) => crate::log_error!("tray: {id}: {e:#}"),
                Err(e) => crate::log_error!("tray: {id}: task failed: {e}"),
            }
            let _ = this
                .1
                .update(Update {
                    id: format!("{}{id}", this.2),
                    card: None,
                })
                .await;
            this.0.lock().unwrap().remove(&id);
            let _ = Self::status_notifier_item_unregistered(&emitter, &id).await;
            let _ = this
                .registered_status_notifier_items_changed(&emitter)
                .await;
        })
        .detach();
        Ok(())
    }

    // This watcher already includes a host.
    fn register_status_notifier_host(&self, _service: &str) {}
    #[zbus(signal)]
    async fn status_notifier_item_registered(
        emitter: &SignalEmitter<'_>,
        service: &str,
    ) -> zbus::Result<()>;
    #[zbus(signal)]
    async fn status_notifier_item_unregistered(
        emitter: &SignalEmitter<'_>,
        service: &str,
    ) -> zbus::Result<()>;
}

type Props = HashMap<String, OwnedVariant>;
type Node = (i32, Props, Vec<OwnedVariant>);

fn string(props: &Props, key: &str) -> String {
    props
        .get(key)
        .and_then(|v| <&str>::try_from(v).ok())
        .unwrap_or_default()
        .to_owned()
}

fn symbolic(name: String) -> String {
    if name.len() <= 80
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
    {
        name
    } else {
        String::new()
    }
}

fn flatten(
    nodes: Vec<OwnedVariant>,
    prefix: &str,
    depth: usize,
    actions: &mut Vec<Action>,
    budget: &mut usize,
) -> Result<()> {
    ensure!(depth <= 4, "menu nesting limit");
    for node in nodes {
        if *budget == 0 || actions.len() >= wire::MAX_MENU {
            break;
        }
        *budget -= 1;
        let (id, props, children) = Node::try_from(node)?;
        let enabled = |k| {
            props
                .get(k)
                .is_none_or(|v| bool::try_from(v).unwrap_or(false))
        };
        if !enabled("visible") || string(&props, "type") == "separator" {
            continue;
        }
        let label = string(&props, "label").replace('_', "");
        let label: String = label.chars().filter(|c| !c.is_control()).take(60).collect();
        if label.is_empty() {
            continue;
        }
        let label = format!("{prefix}{label}");
        if !children.is_empty() {
            if enabled("enabled") {
                flatten(children, &format!("{label} › "), depth + 1, actions, budget)?;
            }
            continue;
        }
        let key = id.to_string();
        if actions.iter().any(|a| a.key == key) {
            continue;
        }
        let mut action = Action::simple(key, label.chars().take(120).collect::<String>());
        action.disabled = !enabled("enabled");
        action.icon = if props
            .get("toggle-state")
            .and_then(|v| i32::try_from(v).ok())
            == Some(1)
        {
            "check".into()
        } else {
            symbolic(string(&props, "icon-name"))
        };
        actions.push(action);
    }
    Ok(())
}

#[derive(PartialEq, Eq)]
struct Item {
    card: IncomingNotification,
    icon: Option<Icon>,
    menu: String,
}

async fn snapshot(
    conn: &Connection,
    sender: &str,
    path: &str,
    chrome_icon: LoadIcon,
) -> Result<Option<Item>> {
    let reply = conn
        .call_method(
            Some(sender),
            path,
            Some("org.freedesktop.DBus.Properties"),
            "GetAll",
            &(ITEM,),
        )
        .await?;
    ensure!(
        reply.body().len() <= 1024 * 1024,
        "oversized tray properties"
    );
    let props: Props = reply.body().deserialize()?;
    let status = string(&props, "Status");
    if status == "Passive" {
        return Ok(None);
    }
    let mut title = string(&props, "Title");
    if title.trim().is_empty() {
        title = string(&props, "Id");
    }
    if title.trim().is_empty() {
        title = "Status".into();
    }
    let mut card = IncomingNotification {
        summary: title.chars().take(100).collect(),
        app_icon: symbolic(string(&props, "IconName")),
        ..Default::default()
    };
    if status == "NeedsAttention" {
        card.body = "Needs attention".into();
    }
    if !props
        .get("ItemIsMenu")
        .and_then(|v| bool::try_from(v).ok())
        .unwrap_or(false)
    {
        card.actions.push(Action::simple("activate", "Open"));
    }
    let menu = props
        .get("Menu")
        .and_then(|v| OwnedObjectPath::try_from(v.clone()).ok())
        .map(|p| p.to_string())
        .unwrap_or_default();
    if !menu.is_empty() && menu != "/NO_DBUSMENU" {
        let props = [
            "label",
            "enabled",
            "visible",
            "type",
            "icon-name",
            "toggle-state",
        ];
        if let Ok(reply) = conn
            .call_method(
                Some(sender),
                menu.as_str(),
                Some(MENU),
                "GetLayout",
                &(0i32, -1i32, &props[..]),
            )
            .await
        {
            ensure!(reply.body().len() <= 256 * 1024, "oversized tray menu");
            let (_, (_, _, nodes)): (u32, Node) = reply.body().deserialize()?;
            flatten(nodes, "", 0, &mut card.actions, &mut 128)?;
        }
    }
    Ok(Some(Item {
        card,
        menu,
        icon: tray_icon(&props, chrome_icon),
    }))
}

async fn serve_item(
    conn: &Connection,
    sender: &str,
    name: &str,
    path: &str,
    id: &str,
    events: &Events,
) -> Result<()> {
    let mut lost = MessageStream::for_match_rule(
        MatchRule::builder()
            .msg_type(Type::Signal)
            .sender(BUS)
            .interface(BUS)
            .member("NameOwnerChanged")
            .arg(0, name)
            .build()?,
        conn,
        None,
    )
    .await?;
    let mut signals = MessageStream::for_match_rule(
        MatchRule::builder()
            .msg_type(Type::Signal)
            .sender(sender)
            .build()?,
        conn,
        None,
    )
    .await?;
    if owner(conn, name).await.as_deref().ok() != Some(sender) {
        return Ok(());
    }
    let mut item = None;
    let mut choices: Option<mpmc::Receiver<String>> = None;
    let mut dirty = true;
    loop {
        if dirty {
            let next = snapshot(conn, sender, path, events.chrome_icon).await?;
            if next != item {
                let card = next.as_ref().map(|n| {
                    let (tx, rx) = mpmc::bounded(4.try_into().unwrap());
                    choices = Some(rx);
                    let mut preview = Preview::from_notification(&n.card);
                    if let Some((uid, _)) = id.split_once('/').filter(|(s, _)| !s.starts_with(':'))
                    {
                        preview.title = format!("UID {uid} · {}", preview.title);
                    }
                    (Arc::new(preview), tx, n.icon.clone())
                });
                if card.is_none() {
                    choices = None;
                }
                if events
                    .update(Update {
                        id: id.into(),
                        card,
                    })
                    .await
                    .is_err()
                {
                    return Ok(());
                }
                item = next;
            }
            dirty = false;
        }
        let key = {
            let input = async {
                if let Some(rx) = &choices {
                    rx.recv().await
                } else {
                    std::future::pending().await
                }
            };
            let event = select(lost.next(), select(signals.next(), Box::pin(input))).await;
            match event {
                Either::Left(_) => return Ok(()),
                Either::Right((Either::Left((msg, _)), _)) => {
                    let msg = msg.context("session bus closed")??;
                    let header = msg.header();
                    if matches!(
                        header.interface().map(|i| i.as_str()),
                        Some(ITEM | MENU | "org.freedesktop.DBus.Properties")
                    ) {
                        dirty = true;
                    }
                    continue;
                }
                Either::Right((Either::Right((key, _)), _)) => key.context("tray closed")?,
            }
        };
        let current = item.as_ref().context("stale selection")?;
        if !current
            .card
            .actions
            .iter()
            .any(|a| !a.disabled && a.key == key)
        {
            continue;
        }
        if key == "activate" {
            let _ = conn
                .call_method(Some(sender), path, Some(ITEM), "Activate", &(0i32, 0i32))
                .await;
        } else {
            let id = key.parse::<i32>()?;
            let _ = conn
                .call_method(
                    Some(sender),
                    current.menu.as_str(),
                    Some(MENU),
                    "Event",
                    &(id, "clicked", Variant::from(0i32), 0u32),
                )
                .await;
        }
    }
}

pub fn run(events: Events) {
    lock_common::worker::supervise(
        "tray",
        || session(events.clone()),
        |delay| {
            if events
                .updates
                .send(Update {
                    id: String::new(),
                    card: None,
                })
                .is_err()
            {
                return false;
            }
            std::thread::sleep(delay);
            true
        },
    );
}

fn session(events: Events) -> Result<()> {
    zruntime::block_on(async {
        let conn = register(
            crate::notifications::session_builder()?,
            events,
            String::new(),
        )
        .method_timeout(Duration::from_secs(2))
        .build()
        .await?;
        let mut stream = MessageStream::from(&conn);
        while let Some(msg) = stream.next().await {
            msg?;
        }
        anyhow::bail!("session bus closed")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chrome_id_uses_local_icon_loader() {
        let props = Props::from([(
            "Id".into(),
            Variant::from("chrome_status_icon_1").try_into().unwrap(),
        )]);
        let icon = tray_icon(&props, || Some(bytes::Bytes::from_static(&[0, 0, 0, 255]))).unwrap();
        assert_eq!(icon.side, 32);
        assert!(icon.rgba.chunks_exact(4).any(|px| px[3] == 255));
    }

    struct Indicator;
    #[zbus::interface(name = "org.kde.StatusNotifierItem")]
    impl Indicator {
        #[zbus(property)]
        fn title(&self) -> &str {
            "Bluetooth"
        }
        #[zbus(property)]
        fn icon_name(&self) -> &str {
            "blueman"
        }
        #[zbus(property)]
        fn icon_pixmap(&self) -> Vec<(i32, i32, Vec<u8>)> {
            vec![(32, 32, vec![0]), (1, 1, vec![128, 10, 20, 30])]
        }
        #[zbus(property)]
        fn menu(&self) -> OwnedObjectPath {
            "/menu".try_into().unwrap()
        }
    }

    struct Menu(mpmc::Sender<i32>);
    #[zbus::interface(name = "com.canonical.dbusmenu")]
    impl Menu {
        fn get_layout(&self, _parent: i32, _depth: i32, _properties: Vec<String>) -> (u32, Node) {
            let props = HashMap::from([("label", Variant::from("_Devices"))]);
            let child = Variant::from((42i32, props, Vec::<Variant>::new()));
            (1, (0, Props::new(), vec![child.try_into().unwrap()]))
        }
        fn event(&self, id: i32, kind: &str, _data: Variant<'_>, _time: u32) {
            if kind == "clicked" {
                self.0.try_send(id).unwrap();
            }
        }
    }

    #[test]
    fn private_bus_menu() {
        zruntime::block_on(async {
            let (tx, updates) = channel::sync_channel(4);
            let events = Events {
                updates: tx,
                chrome_icon: || None,
                known_symbol: |_| false,
            };
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("bus");
            let mut bus = crate::Bus::for_address(Some(&format!("unix:path={}", path.display())))
                .await
                .unwrap();
            let (notify, requests) = std::sync::mpsc::sync_channel(4);
            let _host = super::super::private_bus::install(10123, &bus, events, Some(notify))
                .await
                .unwrap();
            let _server = zruntime::spawn(async move { bus.run().await });
            let (tx, rx) = mpmc::bounded(1.try_into().unwrap());
            let app = zbus::connection::Builder::unix_stream(
                std::os::unix::net::UnixStream::connect(path).unwrap(),
            )
            .method_timeout(Duration::from_secs(2))
            .serve_at("/indicator", Indicator)
            .serve_at("/menu", Menu(tx))
            .build()
            .await
            .unwrap();
            let service = "org.freedesktop.Notifications";
            let id: u32 = app
                .call_method(
                    Some(service),
                    "/org/freedesktop/Notifications",
                    Some(service),
                    "Notify",
                    &(
                        "Demo",
                        0u32,
                        "",
                        "Message",
                        "Hello",
                        vec!["reply", "Reply"],
                        Props::new(),
                        -1i32,
                    ),
                )
                .await
                .unwrap()
                .body()
                .deserialize()
                .unwrap();
            let lock_common::notify::service::PrivateRequest::Notify(origin, n) =
                requests.try_recv().unwrap()
            else {
                panic!("missing notification");
            };
            assert_eq!(origin.id, id);
            assert_eq!(n.app_name, "UID 10123 · Demo");
            assert_eq!(n.actions[0].key, "reply");
            let mut signals = MessageStream::for_match_rule(
                MatchRule::builder()
                    .msg_type(Type::Signal)
                    .interface(service)
                    .member("ActionInvoked")
                    .build()
                    .unwrap(),
                &app,
                None,
            )
            .await
            .unwrap();
            origin.sink.upgrade().unwrap()(
                &origin.sender,
                lock_common::notify::service::NotificationSignal::Action(id, "reply".into()),
            );
            let msg = zruntime::SharedRuntime::current()
                .unwrap()
                .timeout(Duration::from_secs(2), signals.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(
                msg.body().deserialize::<(u32, String)>().unwrap(),
                (id, "reply".into())
            );
            drop(signals);
            app.call_method(
                Some(WATCHER),
                "/StatusNotifierWatcher",
                Some(WATCHER),
                "RegisterStatusNotifierItem",
                &("/indicator",),
            )
            .await
            .unwrap();
            let next = || async {
                for _ in 0..200 {
                    if let Ok(u) = updates.try_recv() {
                        return u;
                    }
                    zruntime::SharedRuntime::current()
                        .unwrap()
                        .sleep(Duration::from_millis(10))
                        .await;
                }
                panic!("missing tray update");
            };
            let (card, choices, icon) = next().await.card.unwrap();
            assert_eq!(&icon.unwrap().rgba[..], &[10, 20, 30, 128]);
            assert_eq!(card.icon, "blueman");
            assert!(card.title.starts_with("UID 10123 · "));
            assert_eq!(card.menu.last().unwrap().label, "Devices");
            choices.try_send("42".into()).unwrap();
            let timeout = zruntime::SharedRuntime::current()
                .unwrap()
                .sleep(Duration::from_secs(2));
            assert!(matches!(
                select(Box::pin(rx.recv()), Box::pin(timeout)).await,
                Either::Left((Ok(42), _))
            ));
            app.close().await.unwrap();
            assert!(next().await.card.is_none());
            assert!(choices.try_send("42".into()).is_err());
        })
    }
}

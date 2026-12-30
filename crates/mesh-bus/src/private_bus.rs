//! A trusted endpoint inside each private bus. Never connect to an app path
//! as the desktop user and never relay arbitrary calls to the desktop bus.
use super::tray;
use anyhow::Result;
use futures_util::future::{select, try_join};
use lock_common::notify::{
    service::{NotificationSignal, PrivateOrigin, PrivateRequest, PrivateSink},
    wire, Action, IncomingNotification, Urgency,
};
use std::{
    collections::HashMap,
    os::unix::net::UnixStream,
    sync::{
        atomic::{AtomicU32, Ordering},
        mpsc::SyncSender,
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use zbus::{connection::Builder, fdo, message::Header, wire::OwnedVariant, Connection};
use zruntime::mpmc;

const NAME: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";

struct Notifications {
    uid: u32,
    burst: Mutex<(Instant, u32)>,
    known_symbol: fn(&str) -> bool,
    next: AtomicU32,
    requests: SyncSender<PrivateRequest>,
    sink: Arc<PrivateSink>,
}

impl Notifications {
    fn origin(&self, header: &Header<'_>, id: u32) -> fdo::Result<PrivateOrigin> {
        Ok(PrivateOrigin {
            sender: header
                .sender()
                .ok_or_else(|| fdo::Error::AccessDenied("no sender".into()))?
                .to_string(),
            id,
            sink: Arc::downgrade(&self.sink),
        })
    }

    fn send(&self, request: PrivateRequest) -> fdo::Result<()> {
        let mut burst = self.burst.lock().unwrap();
        if burst.0.elapsed() >= Duration::from_secs(1) {
            *burst = (Instant::now(), 0);
        }
        if burst.1 >= 16 {
            return Err(fdo::Error::LimitsExceeded("notification rate limit".into()));
        }
        burst.1 += 1;
        self.requests
            .try_send(request)
            .map_err(|_| fdo::Error::LimitsExceeded("notification queue full".into()))
    }
}

#[zbus::interface(name = "org.freedesktop.Notifications")]
impl Notifications {
    fn get_capabilities(&self) -> Vec<&str> {
        vec!["actions", "body"]
    }

    fn get_server_information(&self) -> (&str, &str, &str, &str) {
        ("lock-wayland", "mesh", env!("CARGO_PKG_VERSION"), "1.2")
    }

    #[allow(clippy::too_many_arguments)]
    fn notify(
        &self,
        app: &str,
        replaces: u32,
        icon: &str,
        summary: &str,
        body: &str,
        actions: Vec<String>,
        hints: HashMap<String, OwnedVariant>,
        timeout: i32,
        #[zbus(header)] header: Header<'_>,
    ) -> fdo::Result<u32> {
        if app.len() > 128
            || summary.len() > 1024
            || body.len() > 8192
            || actions.len() > 2 * wire::MAX_MENU
            || actions.len() % 2 != 0
            || actions
                .iter()
                .any(|s| s.len() > 128 || s.chars().any(char::is_control))
        {
            return Err(fdo::Error::InvalidArgs("invalid notification".into()));
        }
        // A caller cannot reserve a future ID and collide with a later Notify.
        let id = if replaces == 0 || replaces >= self.next.load(Ordering::Relaxed) {
            self.next
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
                .map_err(|_| fdo::Error::LimitsExceeded("notification IDs exhausted".into()))?
        } else {
            replaces
        };
        let origin = self.origin(&header, id)?;
        let mut n = IncomingNotification {
            app_name: format!("UID {} · {app}", self.uid),
            summary: summary.into(),
            body: body.into(),
            actions: actions
                .chunks_exact(2)
                .map(|pair| Action::simple(&pair[0], &pair[1]))
                .collect(),
            expire_timeout: timeout,
            ..Default::default()
        };
        if icon.len() <= 80 && (self.known_symbol)(icon) {
            n.app_icon = icon.into();
        }
        if let Some(level) = hints.get("urgency").and_then(|v| u8::try_from(v).ok()) {
            n.urgency = Urgency::from_byte(level);
            n.priority = n.urgency.to_priority();
        }
        n.resident = hints
            .get("resident")
            .and_then(|v| bool::try_from(v).ok())
            .unwrap_or(false);
        self.send(PrivateRequest::Notify(origin, Box::new(n)))?;
        Ok(id)
    }

    fn close_notification(&self, id: u32, #[zbus(header)] header: Header<'_>) -> fdo::Result<()> {
        self.send(PrivateRequest::Close(self.origin(&header, id)?))
    }
}

pub struct Lease(pub(crate) UnixStream);

impl Drop for Lease {
    fn drop(&mut self) {
        let _ = self.0.shutdown(std::net::Shutdown::Both);
    }
}

pub async fn install(
    uid: u32,
    bus: &crate::Bus,
    events: tray::Events,
    requests: Option<SyncSender<PrivateRequest>>,
) -> Result<Lease> {
    let (server, client) = UnixStream::pair()?;
    let lease = Lease(client.try_clone()?);
    let timeout = Duration::from_secs(2);
    // busd numbers accepted peers upwards from 1. Reserve the last ID for
    // this pre-connected peer, without widening the listener's UID policy.
    let accept = bus.peers().add(
        bus.guid(),
        usize::MAX,
        Builder::unix_stream(server),
        timeout,
        unsafe { libc::geteuid() },
    );
    let known_symbol = events.known_symbol;
    let mut builder = tray::register(
        Builder::unix_stream(client),
        events,
        format!("{uid}/{}/", bus.guid()),
    )
    .method_timeout(timeout);
    let (tx, rx) = mpmc::bounded(64.try_into().unwrap());
    let has_notifications = requests.is_some();
    if let Some(requests) = requests {
        let service = Notifications {
            uid,
            burst: Mutex::new((Instant::now(), 0)),
            known_symbol,
            next: AtomicU32::new(1),
            requests,
            sink: Arc::new(move |sender, signal| {
                let _ = tx.try_send((sender.to_owned(), signal));
            }),
        };
        builder = builder.serve_at(PATH, service).name(NAME);
    }
    let (_, conn) = try_join(accept, async {
        Ok::<_, anyhow::Error>(builder.build().await?)
    })
    .await?;
    zruntime::spawn(async move {
        if !has_notifications {
            return conn.closed().await;
        }
        let _ = select(Box::pin(conn.closed()), Box::pin(signals(&conn, rx))).await;
    })
    .detach();
    Ok(lease)
}

async fn signals(conn: &Connection, rx: mpmc::Receiver<(String, NotificationSignal)>) {
    while let Ok((sender, signal)) = rx.recv().await {
        let result = match signal {
            NotificationSignal::Action(id, key) => {
                conn.emit_signal(
                    Some(sender.as_str()),
                    PATH,
                    NAME,
                    "ActionInvoked",
                    &(id, key),
                )
                .await
            }
            NotificationSignal::Closed(id, reason) => {
                conn.emit_signal(
                    Some(sender.as_str()),
                    PATH,
                    NAME,
                    "NotificationClosed",
                    &(id, reason),
                )
                .await
            }
        };
        if result.is_err() {
            break;
        }
    }
}

//! Session notification adapter. No compositor or broker required.
use anyhow::{ensure, Result};
use futures_util::{future::select, StreamExt};
use lock_common::notify::{
    service::{NotificationSignal, SessionRequest, SessionSink},
    Action, IncomingNotification, Urgency,
};
use std::{collections::HashMap, sync::mpsc::SyncSender, time::Duration};
use zbus::{
    address::{
        transport::{Unix, UnixSocket},
        Address, Transport,
    },
    connection::Builder,
    fdo,
    message::Type,
    object_server::SignalEmitter,
    wire::{OwnedVariant, Variant},
    Connection, MatchRule, MessageStream,
};
use zruntime::{mpmc, SharedRuntime};

const NAME: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";
const TIMEOUT: Duration = Duration::from_secs(2);

// Keep desktop messages on a local session socket, even when a system bus
// is configured for Bluetooth. Select once, before sending any requests.
pub(crate) fn session_builder() -> Result<Builder<'static>> {
    let configured = std::env::var_os("DBUS_SESSION_BUS_ADDRESS");
    let raw = configured.as_deref().unwrap_or_default().to_string_lossy();
    for entry in raw.split(';').map(str::trim) {
        if raw.is_empty() || entry == "unix:runtime=yes" {
            let path = lock_common::runtime::path()?.join("bus");
            return Ok(Builder::address(Address::new(Transport::Unix(Unix::new(
                UnixSocket::File(path),
            )))));
        }
        if let Ok(address) = entry.parse::<Address>() {
            if matches!(address.transport(), Transport::Unix(_)) {
                return Ok(Builder::address(address));
            }
        }
    }
    anyhow::bail!("no Unix session bus address")
}

struct Notifications(SyncSender<SessionRequest>);

impl Notifications {
    fn enqueue(&self, request: SessionRequest) -> fdo::Result<()> {
        self.0
            .try_send(request)
            .map_err(|_| fdo::Error::LimitsExceeded("notification queue unavailable".into()))
    }
}

fn number(value: &OwnedVariant) -> Option<i64> {
    u8::try_from(value)
        .map(i64::from)
        .or_else(|_| u32::try_from(value).map(i64::from))
        .or_else(|_| i32::try_from(value).map(i64::from))
        .ok()
}

#[zbus::interface(name = "org.freedesktop.Notifications")]
impl Notifications {
    fn get_capabilities(&self) -> Vec<&str> {
        vec!["body", "body-markup", "actions", "persistence"]
    }

    fn get_server_information(&self) -> (&str, &str, &str, &str) {
        (
            "remote-notify",
            "remote-unlock",
            env!("CARGO_PKG_VERSION"),
            "1.2",
        )
    }

    #[allow(clippy::too_many_arguments)]
    async fn notify(
        &self,
        app_name: String,
        replaces_id: u32,
        app_icon: String,
        summary: String,
        body: String,
        actions: Vec<String>,
        hints: HashMap<String, OwnedVariant>,
        expire_timeout: i32,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> fdo::Result<u32> {
        if header.primary().body_len() > 16 * 1024 * 1024 {
            return Err(fdo::Error::LimitsExceeded("notification too large".into()));
        }
        if actions.len() % 2 != 0 {
            return Err(fdo::Error::InvalidArgs(
                "expected action key/label pairs".into(),
            ));
        }
        let text = |key: &str| {
            hints
                .get(key)
                .and_then(|v| <&str>::try_from(v).ok())
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };
        let flag = |key: &str| {
            hints.get(key).is_some_and(|v| {
                bool::try_from(v).unwrap_or_else(|_| number(v).is_some_and(|n| n != 0))
            })
        };
        let urgency = hints
            .get("urgency")
            .and_then(number)
            .map(|n| Urgency::from_byte(n.clamp(0, 2) as u8))
            .unwrap_or(Urgency::Normal);
        let category = text("category");
        let notification = IncomingNotification {
            app_name,
            replaces_id,
            app_icon,
            summary,
            body,
            expire_timeout,
            urgency,
            priority: urgency.to_priority(),
            actions: actions
                .chunks_exact(2)
                .map(|a| Action::simple(&a[0], &a[1]))
                .collect(),
            tags: category.iter().cloned().collect(),
            category,
            transient: flag("transient"),
            resident: flag("resident"),
            stack_tag: ["x-dunst-stack-tag", "synchronous", "private-synchronous"]
                .into_iter()
                .find_map(text),
            ..Default::default()
        };
        let (tx, rx) = mpmc::bounded(1.try_into().unwrap());
        self.enqueue(SessionRequest::Notify(
            Box::new(notification),
            Box::new(move |id| {
                let _ = tx.try_send(id);
            }),
        ))?;
        SharedRuntime::current()
            .map_err(|e| fdo::Error::Failed(e.to_string()))?
            .timeout(TIMEOUT, rx.recv())
            .await
            .map_err(|_| fdo::Error::Timeout("notification reply timed out".into()))?
            .map_err(|_| fdo::Error::Failed("notification service stopped".into()))
    }

    fn close_notification(&self, id: u32) -> fdo::Result<()> {
        self.enqueue(SessionRequest::Close(id))
    }

    #[zbus(signal)]
    async fn notification_closed(
        emitter: &SignalEmitter<'_>,
        id: u32,
        reason: u32,
    ) -> zbus::Result<()>;
    #[zbus(signal)]
    async fn action_invoked(
        emitter: &SignalEmitter<'_>,
        id: u32,
        action_key: &str,
    ) -> zbus::Result<()>;
}

async fn signals(conn: &Connection, rx: mpmc::Receiver<NotificationSignal>) -> Result<()> {
    let emitter = SignalEmitter::new(conn, PATH)?;
    let rt = SharedRuntime::current()?;
    while let Ok(signal) = rx.recv().await {
        rt.timeout(TIMEOUT, async {
            match signal {
                NotificationSignal::Action(id, key) => {
                    Notifications::action_invoked(&emitter, id, &key).await
                }
                NotificationSignal::Closed(id, reason) => {
                    Notifications::notification_closed(&emitter, id, reason).await
                }
            }
        })
        .await??;
    }
    Ok(())
}

async fn serve(builder: Builder<'_>, requests: SyncSender<SessionRequest>) -> Result<SessionSink> {
    let conn = builder
        .method_timeout(TIMEOUT)
        .serve_at(PATH, Notifications(requests))
        .build()
        .await?;
    let mut lost = MessageStream::for_match_rule(
        MatchRule::builder()
            .msg_type(Type::Signal)
            .sender("org.freedesktop.DBus")
            .interface("org.freedesktop.DBus")
            .member("NameLost")
            .arg(0, NAME)
            .build()?,
        &conn,
        None,
    )
    .await?;
    conn.request_name_with_flags(
        NAME,
        fdo::RequestNameFlags::ALLOW_REPLACEMENT | fdo::RequestNameFlags::DO_NOT_QUEUE,
    )
    .await?;
    let (tx, rx) = mpmc::bounded(64.try_into().unwrap());
    let task = zruntime::spawn(async move {
        let _ = select(Box::pin(lost.next()), Box::pin(signals(&conn, rx))).await;
        let _ = conn.close().await;
    });
    Ok(Box::new(move |signal| {
        // Dropping this sink cancels the task even during a stalled signal write.
        let _guard = &task;
        let _ = tx.try_send(signal);
    }))
}

pub fn start(requests: SyncSender<SessionRequest>) -> Result<Option<SessionSink>> {
    if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none()
        && !lock_common::runtime::path().is_ok_and(|p| p.join("bus").exists())
    {
        return Ok(None);
    }
    zruntime::block_on(async {
        Ok(Some(
            SharedRuntime::current()?
                .timeout(TIMEOUT, serve(session_builder()?, requests))
                .await??,
        ))
    })
}

async fn deliver(builder: Builder<'_>, n: &IncomingNotification) -> Result<u32> {
    let conn = builder.method_timeout(TIMEOUT).build().await?;
    let actions: Vec<_> = n
        .actions
        .iter()
        .flat_map(|a| [a.key.as_str(), a.label.as_str()])
        .collect();
    let mut hints = HashMap::from([("urgency", Variant::from(n.urgency as u8))]);
    if let Some(category) = &n.category {
        hints.insert("category", Variant::from(category.as_str()));
    }
    if let Some(tag) = &n.stack_tag {
        hints.insert("x-dunst-stack-tag", Variant::from(tag.as_str()));
    }
    for (name, enabled) in [("transient", n.transient), ("resident", n.resident)] {
        if enabled {
            hints.insert(name, Variant::from(true));
        }
    }
    let reply = conn
        .call_method(
            Some(NAME),
            PATH,
            Some(NAME),
            "Notify",
            &(
                &n.app_name,
                n.replaces_id,
                &n.app_icon,
                &n.summary,
                &n.body,
                actions,
                hints,
                n.expire_timeout,
            ),
        )
        .await?;
    let id = reply.body().deserialize::<u32>()?;
    ensure!(id != 0, "notification daemon returned an invalid ID");
    Ok(id)
}

pub fn send(n: &IncomingNotification) -> Result<u32> {
    zruntime::block_on(async {
        SharedRuntime::current()?
            .timeout(TIMEOUT, deliver(session_builder()?, n))
            .await?
    })
}

#[cfg(all(test, feature = "broker"))]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn session_ownership_notifications_and_signals() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let address = format!("unix:path={}/bus", dir.path().display());
        zruntime::block_on(async {
            let rt = SharedRuntime::current()?;
            let mut bus = crate::Bus::for_address(Some(&address)).await?;
            let _server = zruntime::spawn(async move { bus.run().await });
            let connect = || Builder::address(address.as_str()).method_timeout(TIMEOUT);
            let (tx, rx) = mpsc::sync_channel(4);
            let sink = serve(connect(), tx).await?;
            let (other, _) = mpsc::sync_channel(1);
            assert!(serve(connect(), other).await.is_err());
            let app = connect().build().await?;
            let mut events = MessageStream::for_match_rule(
                MatchRule::builder()
                    .msg_type(Type::Signal)
                    .interface(NAME)
                    .build()?,
                &app,
                None,
            )
            .await?;

            let n = IncomingNotification {
                body: "done".into(),
                resident: true,
                stack_tag: Some("build".into()),
                actions: vec![Action::simple("open", "Open")],
                ..Default::default()
            };
            let worker = std::thread::spawn(move || {
                let SessionRequest::Notify(n, reply) = rx.recv_timeout(TIMEOUT).unwrap() else {
                    panic!("missing notification");
                };
                assert!(n.resident);
                assert_eq!(n.stack_tag.as_deref(), Some("build"));
                assert_eq!(n.actions[0].key, "open");
                reply(42);
                rx
            });
            assert_eq!(deliver(connect(), &n).await?, 42);
            let rx = worker.join().unwrap();
            sink(NotificationSignal::Action(42, "open".into()));
            let action = rt.timeout(TIMEOUT, events.next()).await?.unwrap()?;
            assert_eq!(
                action.body().deserialize::<(u32, String)>()?,
                (42, "open".into())
            );
            app.call_method(Some(NAME), PATH, Some(NAME), "CloseNotification", &(42u32,))
                .await?;
            assert!(matches!(rx.try_recv(), Ok(SessionRequest::Close(42))));
            sink(NotificationSignal::Closed(42, 3));
            let closed = rt.timeout(TIMEOUT, events.next()).await?.unwrap()?;
            assert_eq!(closed.body().deserialize::<(u32, u32)>()?, (42, 3));

            app.request_name_with_flags(
                NAME,
                fdo::RequestNameFlags::REPLACE_EXISTING | fdo::RequestNameFlags::DO_NOT_QUEUE,
            )
            .await?;
            rt.timeout(TIMEOUT, async {
                while !matches!(rx.try_recv(), Err(mpsc::TryRecvError::Disconnected)) {
                    rt.sleep(Duration::from_millis(5)).await;
                }
            })
            .await?;
            Ok(())
        })
    }
}

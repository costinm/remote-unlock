//! Private XDG request adapter. Implementations live outside the broker.
use crate::{private_bus::Lease, tray::owner, Bus};
use anyhow::{ensure, Context, Result};
use futures_util::{
    future::{select, try_join, Either},
    StreamExt,
};
use std::{collections::HashMap, os::unix::net::UnixStream, sync::Arc, time::Duration};
use zbus::{
    connection::Builder,
    fdo,
    message::{Header, Type},
    wire::{OwnedObjectPath as Path, OwnedVariant},
    Connection, MatchRule, MessageStream,
};
use zruntime::{mpmc, SharedRuntime};

pub mod documents;
mod video;
pub use video::Capture;
#[cfg(test)]
mod tests;
const NAME: &str = "org.freedesktop.portal.Desktop";
const ROOT: &str = "/org/freedesktop/portal/desktop";
const REQUEST: &str = "org.freedesktop.portal.Request";
const GTK: &str = "org.freedesktop.impl.portal.desktop.gtk";
const DBUS: &str = "org.freedesktop.DBus";
const WAIT: Duration = Duration::from_secs(300);
type Options = HashMap<String, OwnedVariant>;
type Response = (u32, Options);
type Launch = fn(u32, &str) -> Result<()>;
type Documents = fn() -> Result<UnixStream>;

#[derive(Clone, Copy)]
struct Chooser {
    name: &'static str,
    program: &'static str,
    documents: Option<Documents>,
}

impl Chooser {
    fn configured(value: &str) -> Result<Self> {
        // Only the desktop process selects this pair. No caller-supplied
        // service name, environment, path or command line reaches mesh-init.
        let (name, program) = match value {
            "gtk" => (
                GTK,
                "xdg-desktop-portal-gtk",
            ),
            "gtk4" => (
                "org.freedesktop.impl.portal.desktop.gtk4",
                "xdg-desktop-portal-gtk4",
            ),
            "cosmic" => (
                "org.freedesktop.impl.portal.desktop.cosmic",
                "xdg-desktop-portal-cosmic",
            ),
            "gpui" => (
                "org.freedesktop.impl.portal.desktop.gpui",
                "xdg-desktop-portal-gpui",
            ),
            _ => anyhow::bail!("unknown portal backend {value:?}"),
        };
        Ok(Self {
            name,
            program,
            documents: None,
        })
    }
}

pub async fn install(
    uid: u32,
    bus: &Bus,
    launch: Launch,
    documents: Documents,
    capture: Capture,
    backend: Option<&str>,
) -> Result<Lease> {
    let video = std::env::var("MESH_SCREENCAST_UIDS")
        .is_ok_and(|list| list.split(',').any(|s| s.parse::<u32>() == Ok(uid)));
    // The bar passes its configured backend; a bare broker keeps the
    // environment override. Config wins, the environment is the fallback.
    let configured = backend
        .map(str::to_owned)
        .unwrap_or_else(|| std::env::var("MESH_FILE_CHOOSER").unwrap_or_else(|_| "gpui".into()));
    let mut chooser = Chooser::configured(&configured)?;
    if (10000..=19999).contains(&uid)
        && std::env::var("MESH_DOCUMENT_UIDS")
            .is_ok_and(|list| list.split(',').any(|s| s.parse::<u32>() == Ok(uid)))
    {
        chooser.documents = Some(documents);
    }
    attach(
        uid,
        bus,
        (chooser, launch),
        video.then(|| video::ScreenCast::new(uid, capture, crate::notifications::session_builder)),
    )
    .await
}

async fn attach(
    uid: u32,
    bus: &Bus,
    (chooser, launch): (Chooser, Launch),
    video: Option<video::ScreenCast>,
) -> Result<Lease> {
    // Separate peer: interactive backend calls outlive the tray's two-second timeout.
    let (server, client) = UnixStream::pair()?;
    let lease = Lease(client.try_clone()?);
    let accept = bus.peers().add(
        bus.guid(),
        usize::MAX - 1,
        Builder::unix_stream(server),
        Duration::from_secs(2),
        unsafe { libc::geteuid() },
    );
    let mut builder = Builder::unix_stream(client).name(NAME).serve_at(
        ROOT,
        Files {
            uid,
            chooser,
            launch,
            busy: Arc::default(),
        },
    );
    if let Some(video) = video {
        builder = builder.serve_at(ROOT, video);
    }
    let (_, conn) = try_join(accept, async {
        Ok::<_, anyhow::Error>(builder.build().await?)
    })
    .await?;
    zruntime::spawn(async move { conn.closed().await }).detach();
    Ok(lease)
}

fn failed(_: impl std::fmt::Display) -> fdo::Error {
    fdo::Error::Failed("portal unavailable".into())
}

fn sender(header: &Header<'_>) -> fdo::Result<String> {
    header
        .sender()
        .map(ToString::to_string)
        .ok_or_else(|| fdo::Error::AccessDenied("missing sender".into()))
}

fn handle(who: &str, kind: &str, options: &Options, key: &str) -> fdo::Result<Path> {
    let token = options
        .get(key)
        .map(<&str>::try_from)
        .transpose()
        .map_err(|_| fdo::Error::InvalidArgs("invalid token".into()))?
        .unwrap_or("mesh");
    if token.is_empty()
        || token.len() > 128
        || !token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return Err(fdo::Error::InvalidArgs("invalid token".into()));
    }
    let id = who.trim_start_matches(':').replace('.', "_");
    Path::try_from(format!("{ROOT}/{kind}/{id}/{token}")).map_err(failed)
}

async fn disconnected(conn: &Connection, who: &str) -> Result<()> {
    let mut events = MessageStream::for_match_rule(
        MatchRule::builder()
            .msg_type(Type::Signal)
            .sender(DBUS)
            .interface(DBUS)
            .member("NameOwnerChanged")
            .arg(0, who)
            .build()?,
        conn,
        None,
    )
    .await?;
    ensure!(owner(conn, who).await? == who, "caller gone");
    events.next().await;
    Ok(())
}

struct Request(String, mpmc::Sender<()>);
#[zbus::interface(name = "org.freedesktop.portal.Request")]
impl Request {
    fn close(&self, #[zbus(header)] h: Header<'_>) -> fdo::Result<()> {
        if sender(&h)? != self.0 {
            return Err(fdo::Error::AccessDenied("wrong caller".into()));
        }
        let _ = self.1.try_send(());
        Ok(())
    }
}

async fn request(
    conn: &Connection,
    who: String,
    path: Path,
    work: impl std::future::Future<Output = Result<Response>> + Send + 'static,
) -> fdo::Result<Path> {
    let (tx, rx) = mpmc::bounded(1.try_into().unwrap());
    if conn
        .object_server()
        .at(&path, Request(who.clone(), tx))
        .await
        .map_err(failed)?
        .is_some()
    {
        return Err(fdo::Error::LimitsExceeded("request already pending".into()));
    }
    let client = conn.clone();
    let id = path.clone();
    zruntime::spawn(async move {
        let rt = SharedRuntime::current().unwrap();
        let cancel = select(Box::pin(rx.recv()), Box::pin(disconnected(&client, &who)));
        let result = select(Box::pin(rt.timeout(WAIT, work)), Box::pin(cancel)).await;
        let _ = client.object_server().remove::<Request, _>(&id).await;
        if let Either::Left((reply, _)) = result {
            let response = reply
                .ok()
                .and_then(Result::ok)
                .unwrap_or_else(|| (2, Options::new()));
            let _ = client
                .emit_signal(Some(who.as_str()), &id, REQUEST, "Response", &response)
                .await;
        }
    })
    .detach();
    Ok(path)
}

#[derive(Default)]
struct Busy(std::sync::atomic::AtomicBool);
struct Permit(Arc<Busy>);
impl Busy {
    fn acquire(self: &Arc<Self>) -> fdo::Result<Permit> {
        if self.0.swap(true, std::sync::atomic::Ordering::AcqRel) {
            return Err(fdo::Error::LimitsExceeded("portal busy".into()));
        }
        Ok(Permit(self.clone()))
    }
}
impl Drop for Permit {
    fn drop(&mut self) {
        self.0 .0.store(false, std::sync::atomic::Ordering::Release);
    }
}

struct Files {
    uid: u32,
    chooser: Chooser,
    launch: Launch,
    busy: Arc<Busy>,
}

struct Dialog(Option<(Connection, String, Path)>);
impl Drop for Dialog {
    fn drop(&mut self) {
        if let Some((conn, dest, id)) = self.0.take() {
            zruntime::spawn(async move {
                let call = conn.call_method(
                    Some(dest.as_str()),
                    &id,
                    Some("org.freedesktop.impl.portal.Request"),
                    "Close",
                    &(),
                );
                let _ = SharedRuntime::current()
                    .unwrap()
                    .timeout(Duration::from_secs(2), call)
                    .await;
            })
            .detach();
        }
    }
}

async fn backend(
    conn: &Connection,
    uid: u32,
    chooser: Chooser,
    launch: Launch,
    permit: Permit,
) -> Result<(String, Permit)> {
    if let Ok(name) = owner(conn, chooser.name).await {
        return Ok((name, permit));
    }
    let (tx, rx) = mpmc::bounded(1.try_into().unwrap());
    std::thread::Builder::new()
        .name("portal-launch".into())
        .spawn(move || {
            // Cancellation cannot release the slot while mesh-init is still
            // starting the chooser on the blocking worker.
            let _ = tx.try_send(launch(uid, chooser.program).map(|()| permit));
        })?;
    let permit = rx.recv().await.context("chooser launch failed")??;
    let rt = SharedRuntime::current()?;
    for _ in 0..100 {
        if let Ok(name) = owner(conn, chooser.name).await {
            return Ok((name, permit));
        }
        rt.sleep(Duration::from_millis(50)).await;
    }
    anyhow::bail!("chooser failed to register")
}

impl Files {
    async fn choose(
        &self,
        conn: &Connection,
        h: Header<'_>,
        parent: String,
        title: String,
        mut options: Options,
    ) -> fdo::Result<Path> {
        let permit = self.busy.acquire()?;
        let who = sender(&h)?;
        let path = handle(&who, "request", &options, "handle_token")?;
        let method = h.member().unwrap().to_string();
        options.remove("handle_token");
        let chooser = self.chooser;
        let (uid, launch, client, id) = (self.uid, self.launch, conn.clone(), path.clone());
        if let Some(start) = chooser.documents.filter(|_| method == "OpenFile") {
            if ["directory", "writable"].iter().any(|k| {
                options
                    .get(*k)
                    .is_some_and(|v| bool::try_from(v) != Ok(false))
            }) {
                return Err(fdo::Error::NotSupported(
                    "shared imports are read-only files".into(),
                ));
            }
            return request(conn, who, path, documents::import(uid, id, start, permit)).await;
        }
        request(conn, who, path, async move {
            let (dest, _permit) = backend(&client, uid, chooser, launch, permit).await?;
            let mut dialog = Dialog(Some((client.clone(), dest.clone(), id.clone())));
            let reply = client
                .call_method(
                    Some(dest.as_str()),
                    ROOT,
                    Some("org.freedesktop.impl.portal.FileChooser"),
                    method.as_str(),
                    &(id, "", parent, title, options),
                )
                .await?;
            dialog.0 = None;
            Ok(reply.body().deserialize()?)
        })
        .await
    }
}

#[zbus::interface(name = "org.freedesktop.portal.FileChooser")]
impl Files {
    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        3
    }
    async fn open_file(
        &self,
        parent: String,
        title: String,
        options: Options,
        #[zbus(header)] h: Header<'_>,
        #[zbus(connection)] conn: &Connection,
    ) -> fdo::Result<Path> {
        self.choose(conn, h, parent, title, options).await
    }
    async fn save_file(
        &self,
        parent: String,
        title: String,
        options: Options,
        #[zbus(header)] h: Header<'_>,
        #[zbus(connection)] conn: &Connection,
    ) -> fdo::Result<Path> {
        self.choose(conn, h, parent, title, options).await
    }
    async fn save_files(
        &self,
        parent: String,
        title: String,
        options: Options,
        #[zbus(header)] h: Header<'_>,
        #[zbus(connection)] conn: &Connection,
    ) -> fdo::Result<Path> {
        self.choose(conn, h, parent, title, options).await
    }
}

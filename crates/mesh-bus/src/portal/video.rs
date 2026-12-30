//! One dedicated desktop portal connection per approved private capture session.
//! Never expose the desktop bus socket or accept a desktop object path.
use super::*;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Mutex,
};
use zbus::wire::{OwnedFd, Str};

const CAST: &str = "org.freedesktop.portal.ScreenCast";
const SESSION: &str = "org.freedesktop.portal.Session";

type Desktop = Arc<dyn Fn() -> Result<Builder<'static>> + Send + Sync>;
#[derive(Clone, Default)]
pub struct Capture(Arc<Mutex<State>>);
#[derive(Default)]
struct State {
    locked: bool,
    active: Option<(u32, mpmc::Sender<()>, Arc<AtomicBool>)>,
}
struct Grant(Capture);
impl Drop for Grant {
    fn drop(&mut self) {
        self.0 .0.lock().unwrap().active = None;
    }
}
impl Capture {
    /// Revoke even pending selections on lock. Never auto-resume.
    pub fn update(&self, locked: bool) -> Option<u32> {
        let mut state = self.0.lock().unwrap();
        state.locked = locked;
        let (uid, stop, started) = state.active.as_ref()?;
        if locked {
            let _ = stop.try_send(());
            return None;
        }
        started.load(Ordering::Acquire).then_some(*uid)
    }
    fn reserve(
        &self,
        uid: u32,
        stop: mpmc::Sender<()>,
        started: Arc<AtomicBool>,
    ) -> fdo::Result<Grant> {
        let mut state = self.0.lock().unwrap();
        if state.locked || state.active.is_some() {
            return Err(fdo::Error::AccessDenied(
                "desktop locked or capture busy".into(),
            ));
        }
        state.active = Some((uid, stop, started));
        Ok(Grant(self.clone()))
    }
}

pub(super) struct ScreenCast(u32, Capture, Desktop);
impl ScreenCast {
    pub(super) fn new(
        uid: u32,
        capture: Capture,
        connect: impl Fn() -> Result<Builder<'static>> + Send + Sync + 'static,
    ) -> Self {
        Self(uid, capture, Arc::new(connect))
    }
}

#[derive(Clone)]
struct Session {
    who: String,
    desktop: Connection,
    service: String,
    remote: Path,
    stop: mpmc::Sender<()>,
    pending: Arc<Busy>,
    started: Arc<AtomicBool>,
}

#[zbus::interface(name = "org.freedesktop.portal.Session")]
impl Session {
    fn close(&self, #[zbus(header)] h: Header<'_>) -> fdo::Result<()> {
        self.check(&h)?;
        let _ = self.stop.try_send(());
        Ok(())
    }
}

impl Session {
    fn check(&self, h: &Header<'_>) -> fdo::Result<()> {
        if sender(h)? != self.who {
            return Err(fdo::Error::AccessDenied("wrong session owner".into()));
        }
        Ok(())
    }

    async fn lookup(client: &Connection, path: &Path, h: &Header<'_>) -> fdo::Result<Self> {
        let object = client
            .object_server()
            .interface::<_, Self>(path)
            .await
            .map_err(failed)?;
        let session = object.get().await;
        session.check(h)?;
        Ok(session.clone())
    }
}

// Directed signals may arrive before the method return. Match both the
// responding unique name and exact returned handle, including on cold start.
async fn signal(
    stream: &mut MessageStream,
    service: &str,
    path: &Path,
    iface: &str,
    member: &str,
) -> Result<zbus::Message> {
    while let Some(msg) = stream.next().await {
        let msg = msg?;
        let h = msg.header();
        if h.message_type() == Type::Signal
            && h.sender().is_some_and(|s| s.as_str() == service)
            && h.path().is_some_and(|p| p.as_str() == path.as_str())
            && h.interface().is_some_and(|i| i.as_str() == iface)
            && h.member().is_some_and(|m| m.as_str() == member)
        {
            return Ok(msg);
        }
    }
    anyhow::bail!("desktop portal disconnected")
}

pub(super) async fn response(
    stream: &mut MessageStream,
    service: &str,
    reply: zbus::Message,
) -> Result<Response> {
    let path: Path = reply.body().deserialize()?;
    Ok(signal(stream, service, &path, REQUEST, "Response")
        .await?
        .body()
        .deserialize()?)
}

struct Reservation {
    permit: Grant,
    stop: mpmc::Sender<()>,
    rx: mpmc::Receiver<()>,
    started: Arc<AtomicBool>,
}

async fn create(
    client: Connection,
    who: String,
    path: Path,
    reservation: Reservation,
    connect: Desktop,
) -> Result<Response> {
    let Reservation {
        permit,
        stop,
        rx,
        started,
    } = reservation;
    let desktop = connect()?
        .method_timeout(Duration::from_secs(25))
        .build()
        .await?;
    let mut messages = MessageStream::from(&desktop);
    let opts = Options::from([("session_handle_token".into(), Str::from("mesh").into())]);
    let reply = desktop
        .call_method(Some(NAME), ROOT, Some(CAST), "CreateSession", &(opts,))
        .await?;
    let service = reply
        .header()
        .sender()
        .context("missing owner")?
        .to_string();
    let (code, results) = response(&mut messages, &service, reply).await?;
    if code != 0 {
        return Ok((code, Options::new()));
    }
    let remote = Path::try_from(
        <&str>::try_from(results.get("session_handle").context("missing session")?)?.to_owned(),
    )?;
    let session = Session {
        who: who.clone(),
        desktop: desktop.clone(),
        service: service.clone(),
        remote: remote.clone(),
        stop,
        pending: Arc::default(),
        started,
    };
    ensure!(
        client.object_server().at(&path, session).await?.is_none(),
        "duplicate session"
    );
    let results = Options::from([("session_handle".into(), Str::from(path.as_str()).into())]);
    zruntime::spawn(async move {
        let _permit = permit;
        {
            let local = select(Box::pin(rx.recv()), Box::pin(disconnected(&client, &who)));
            let closed = signal(&mut messages, &service, &remote, SESSION, "Closed");
            let lost = disconnected(&desktop, &service);
            let _ = select(
                Box::pin(local),
                Box::pin(select(Box::pin(closed), Box::pin(lost))),
            )
            .await;
        }
        let _ = client.object_server().remove::<Session, _>(&path).await;
        // Closing the dedicated connection also revokes outstanding requests.
        let _ = desktop.close().await;
        let _ = client
            .emit_signal(
                Some(who.as_str()),
                &path,
                SESSION,
                "Closed",
                &(Options::new(),),
            )
            .await;
    })
    .detach();
    Ok((0, results))
}

// A cancelled or ambiguous operation must tear down its entire session.
struct StopOnDrop(Option<mpmc::Sender<()>>);
impl Drop for StopOnDrop {
    fn drop(&mut self) {
        if let Some(tx) = self.0.take() {
            let _ = tx.try_send(());
        }
    }
}

async fn step(
    client: &Connection,
    h: Header<'_>,
    path: Path,
    mut options: Options,
    start: bool,
) -> fdo::Result<Path> {
    let session = Session::lookup(client, &path, &h).await?;
    let permit = session.pending.acquire()?;
    let id = handle(&session.who, "request", &options, "handle_token")?;
    // No restore token, persistence, parent window or application identity crosses UIDs.
    if !start
        && options
            .get("types")
            .is_some_and(|v| !matches!(u32::try_from(v), Ok(n) if n & 1 != 0))
    {
        return Err(fdo::Error::InvalidArgs(
            "only monitor capture is available".into(),
        ));
    }
    options.retain(|key, value| {
        !start
            && match key.as_str() {
                "cursor_mode" => matches!(u32::try_from(&*value), Ok(1 | 2)),
                _ => false,
            }
    });
    if !start {
        options.insert("types".into(), 1u32.into());
    }
    request(client, session.who, id, async move {
        let _permit = permit;
        let mut guard = StopOnDrop(Some(session.stop));
        let mut messages = MessageStream::from(&session.desktop);
        let dest = Some(session.service.as_str());
        let reply = if start {
            session
                .desktop
                .call_method(
                    dest,
                    ROOT,
                    Some(CAST),
                    "Start",
                    &(session.remote, "", options),
                )
                .await?
        } else {
            session
                .desktop
                .call_method(
                    dest,
                    ROOT,
                    Some(CAST),
                    "SelectSources",
                    &(session.remote, options),
                )
                .await?
        };
        let (code, mut results) = response(&mut messages, &session.service, reply).await?;
        results.retain(|k, _| start && k == "streams");
        if code == 0 {
            if start {
                session.started.store(true, Ordering::Release);
            }
            guard.0 = None;
        }
        Ok((code, results))
    })
    .await
}

#[zbus::interface(name = "org.freedesktop.portal.ScreenCast")]
impl ScreenCast {
    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        2
    }
    #[zbus(property)]
    fn available_source_types(&self) -> u32 {
        1
    }
    #[zbus(property)]
    fn available_cursor_modes(&self) -> u32 {
        3
    }
    async fn create_session(
        &self,
        options: Options,
        #[zbus(header)] h: Header<'_>,
        #[zbus(connection)] conn: &Connection,
    ) -> fdo::Result<Path> {
        let who = sender(&h)?;
        let id = handle(&who, "request", &options, "handle_token")?;
        let path = handle(&who, "session", &options, "session_handle_token")?;
        let (stop, rx) = mpmc::bounded(1.try_into().unwrap());
        let started = Arc::new(AtomicBool::new(false));
        let permit = self.1.reserve(self.0, stop.clone(), started.clone())?;
        let reservation = Reservation {
            permit,
            stop,
            rx,
            started,
        };
        request(
            conn,
            who.clone(),
            id,
            create(conn.clone(), who, path, reservation, self.2.clone()),
        )
        .await
    }
    async fn select_sources(
        &self,
        session: Path,
        options: Options,
        #[zbus(header)] h: Header<'_>,
        #[zbus(connection)] conn: &Connection,
    ) -> fdo::Result<Path> {
        step(conn, h, session, options, false).await
    }
    async fn start(
        &self,
        session: Path,
        _parent: String,
        options: Options,
        #[zbus(header)] h: Header<'_>,
        #[zbus(connection)] conn: &Connection,
    ) -> fdo::Result<Path> {
        step(conn, h, session, options, true).await
    }
    #[zbus(name = "OpenPipeWireRemote")]
    async fn open_pipe_wire_remote(
        &self,
        session: Path,
        _options: Options,
        #[zbus(header)] h: Header<'_>,
        #[zbus(connection)] conn: &Connection,
    ) -> fdo::Result<OwnedFd> {
        let s = Session::lookup(conn, &session, &h).await?;
        let _permit = s.pending.acquire()?;
        if !s.started.load(Ordering::Acquire) {
            return Err(fdo::Error::AccessDenied("capture not started".into()));
        }
        let reply = s
            .desktop
            .call_method(
                Some(s.service.as_str()),
                ROOT,
                Some(CAST),
                "OpenPipeWireRemote",
                &(s.remote, Options::new()),
            )
            .await
            .map_err(failed)?;
        reply.body().deserialize().map_err(failed)
    }
}

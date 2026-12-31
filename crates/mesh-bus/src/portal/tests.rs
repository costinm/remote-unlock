use super::*;
use std::sync::atomic::{AtomicU32, Ordering};
use zbus::wire::Str;

async fn bus(dir: &tempfile::TempDir, name: &str) -> (Bus, std::path::PathBuf) {
    let path = dir.path().join(name);
    let bus = Bus::for_address(Some(&format!("unix:path={}", path.display())))
        .await
        .unwrap();
    (bus, path)
}

fn connect(path: &std::path::Path) -> Builder<'static> {
    Builder::unix_stream(UnixStream::connect(path).unwrap()).method_timeout(Duration::from_secs(2))
}

async fn response(stream: &mut MessageStream, path: &Path) -> Response {
    SharedRuntime::current()
        .unwrap()
        .timeout(Duration::from_secs(3), async {
            while let Some(Ok(msg)) = stream.next().await {
                let h = msg.header();
                if h.member().is_some_and(|m| m.as_str() == "Response")
                    && h.path().is_some_and(|p| p.as_str() == path.as_str())
                {
                    return msg.body().deserialize().unwrap();
                }
            }
            panic!("lost portal")
        })
        .await
        .unwrap()
}

struct Gtk;
fn gtk(launch: Launch) -> (Chooser, Launch) {
    (Chooser::configured("gtk").unwrap(), launch)
}

#[test]
fn only_configured_backend_pairs() {
    for backend in ["gtk4", "cosmic", "gpui"] {
        let chooser = Chooser::configured(backend).unwrap();
        assert_eq!(chooser.program, format!("xdg-desktop-portal-{backend}"));
        assert_eq!(
            chooser.name,
            format!("org.freedesktop.impl.portal.desktop.{backend}")
        );
    }
    assert!(Chooser::configured("/bin/sh").is_err());
}
#[zbus::interface(name = "org.freedesktop.impl.portal.FileChooser")]
impl Gtk {
    fn open_file(
        &self,
        id: Path,
        app: String,
        parent: String,
        title: String,
        options: Options,
    ) -> Response {
        assert!(id.ends_with("/test"));
        assert_eq!(
            (app, parent, title, options.len()),
            ("".into(), "".into(), "Choose".into(), 0)
        );
        (1, Options::new())
    }
}

#[test]
#[ignore = "requires a Wayland display and xdg-desktop-portal-gpui on PATH"]
fn real_gpui_chooser() {
    use std::sync::{Mutex, OnceLock};
    static BUS: OnceLock<std::path::PathBuf> = OnceLock::new();
    static CHILD: Mutex<Option<std::process::Child>> = Mutex::new(None);
    struct Cleanup;
    impl Drop for Cleanup {
        fn drop(&mut self) {
            if let Some(mut child) = CHILD.lock().unwrap().take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }
    let _cleanup = Cleanup;
    zruntime::block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let (mut bus, socket) = bus(&dir, "private").await;
        BUS.set(socket.clone()).unwrap();
        let chooser = Chooser::configured("gpui").unwrap();
        let _lease = attach(
            unsafe { libc::geteuid() },
            &bus,
            (chooser, |uid, program| {
                ensure!(uid == unsafe { libc::geteuid() }, "wrong UID");
                *CHILD.lock().unwrap() = Some(
                    std::process::Command::new(program)
                        .env(
                            "DBUS_SESSION_BUS_ADDRESS",
                            format!("unix:path={}", BUS.get().unwrap().display()),
                        )
                        .spawn()?,
                );
                Ok(())
            }),
            None,
        )
        .await
        .unwrap();
        let _server = zruntime::spawn(async move { bus.run().await });
        let app = connect(&socket).build().await.unwrap();
        let path: Path = app
            .call_method(
                Some(NAME),
                ROOT,
                Some("org.freedesktop.portal.FileChooser"),
                "OpenFile",
                &("", "Test", Options::new()),
            )
            .await
            .unwrap()
            .body()
            .deserialize()
            .unwrap();
        let rt = SharedRuntime::current().unwrap();
        let exported = || async {
            let Ok(reply) = app
                .call_method(
                    Some(chooser.name),
                    &path,
                    Some("org.freedesktop.DBus.Introspectable"),
                    "Introspect",
                    &(),
                )
                .await
            else {
                return false;
            };
            reply
                .body()
                .deserialize::<String>()
                .unwrap()
                .contains("org.freedesktop.impl.portal.Request")
        };
        rt.timeout(Duration::from_secs(7), async {
            while !exported().await {
                rt.sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("GPUI did not export the chooser request");
        app.call_method(Some(NAME), &path, Some(REQUEST), "Close", &())
            .await
            .unwrap();
        rt.timeout(Duration::from_secs(2), async {
            while exported().await {
                rt.sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("GPUI request stayed open");
    });
}

#[test]
fn chooser_is_lazy_and_failure_does_not_fall_back() {
    static LAUNCHED: AtomicU32 = AtomicU32::new(0);
    zruntime::block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let (mut bus, socket) = bus(&dir, "private").await;
        let _lease = attach(
            10123,
            &bus,
            gtk(|uid, program| {
                assert_eq!(program, "xdg-desktop-portal-gtk");
                LAUNCHED.store(uid, Ordering::SeqCst);
                anyhow::bail!("unavailable")
            }),
            None,
        )
        .await
        .unwrap();
        let _server = zruntime::spawn(async move { bus.run().await });
        let app = connect(&socket).build().await.unwrap();
        let mut events = MessageStream::from(&app);
        let iface = "org.freedesktop.portal.FileChooser";
        let choose = |token: &'static str| {
            let app = app.clone();
            async move {
                let opts = Options::from([("handle_token".into(), Str::from(token).into())]);
                app.call_method(
                    Some(NAME),
                    ROOT,
                    Some(iface),
                    "OpenFile",
                    &("", "Choose", opts),
                )
                .await?
                .body()
                .deserialize::<Path>()
            }
        };
        assert!(choose("../test").await.is_err());
        assert!(app
            .call_method(
                Some(NAME),
                ROOT,
                Some("org.freedesktop.portal.ScreenCast"),
                "CreateSession",
                &(Options::new(),)
            )
            .await
            .is_err());
        assert_eq!(LAUNCHED.load(Ordering::SeqCst), 0);
        let path = choose("test").await.unwrap();
        assert_eq!(response(&mut events, &path).await.0, 2);
        assert_eq!(LAUNCHED.swap(0, Ordering::SeqCst), 10123);
        let _gtk = connect(&socket)
            .serve_at(ROOT, Gtk)
            .name(GTK)
            .build()
            .await
            .unwrap();
        let path = choose("test").await.unwrap();
        assert_eq!(response(&mut events, &path).await.0, 1);
        assert_eq!(LAUNCHED.load(Ordering::SeqCst), 0);
    });
}

struct Cast;
#[zbus::interface(name = "org.freedesktop.portal.ScreenCast")]
impl Cast {
    async fn select_sources(
        &self,
        session: Path,
        opts: Options,
        #[zbus(header)] h: Header<'_>,
        #[zbus(connection)] conn: &Connection,
    ) -> Path {
        assert_eq!(session.as_str(), "/desktop_session");
        assert_eq!(opts.len(), 1);
        assert_eq!(u32::try_from(&opts["types"]).unwrap(), 1);
        conn.emit_signal(
            h.sender(),
            "/select",
            REQUEST,
            "Response",
            &(0u32, Options::new()),
        )
        .await
        .unwrap();
        Path::try_from("/select").unwrap()
    }
    async fn start(
        &self,
        session: Path,
        parent: String,
        opts: Options,
        #[zbus(header)] h: Header<'_>,
        #[zbus(connection)] conn: &Connection,
    ) -> Path {
        assert_eq!(session.as_str(), "/desktop_session");
        assert!(opts.is_empty() && parent.is_empty());
        conn.emit_signal(
            h.sender(),
            "/start",
            REQUEST,
            "Response",
            &(0u32, Options::new()),
        )
        .await
        .unwrap();
        Path::try_from("/start").unwrap()
    }
    async fn create_session(
        &self,
        opts: Options,
        #[zbus(header)] h: Header<'_>,
        #[zbus(connection)] conn: &Connection,
    ) -> Path {
        assert_eq!(opts.len(), 1);
        let results = Options::from([(
            "session_handle".into(),
            Str::from("/desktop_session").into(),
        )]);
        conn.emit_signal(
            h.sender(),
            "/desktop_request",
            REQUEST,
            "Response",
            &(0u32, results),
        )
        .await
        .unwrap();
        Path::try_from("/desktop_request").unwrap()
    }
    #[zbus(name = "OpenPipeWireRemote")]
    fn open_pipe_wire_remote(&self, session: Path, opts: Options) -> zbus::wire::OwnedFd {
        assert_eq!(session.as_str(), "/desktop_session");
        assert!(opts.is_empty());
        std::os::fd::OwnedFd::from(std::fs::File::open("/dev/null").unwrap()).into()
    }
}

#[test]
#[ignore = "requires an isolated desktop session bus, PipeWire and a Wayland compositor"]
fn real_desktop_session() {
    zruntime::block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let (mut private, socket) = bus(&dir, "private").await;
        let video = video::ScreenCast::new(
            10123,
            Capture::default(),
            crate::notifications::session_builder,
        );
        let _lease = attach(10123, &private, gtk(|_, _| panic!()), Some(video))
            .await
            .unwrap();
        let _server = zruntime::spawn(async move { private.run().await });
        let app = connect(&socket).build().await.unwrap();
        let mut events = MessageStream::from(&app);
        let path = app
            .call_method(
                Some(NAME),
                ROOT,
                Some("org.freedesktop.portal.ScreenCast"),
                "CreateSession",
                &(Options::new(),),
            )
            .await
            .unwrap()
            .body()
            .deserialize()
            .unwrap();
        let (code, results) = response(&mut events, &path).await;
        assert_eq!(code, 0);
        let session = <&str>::try_from(&results["session_handle"]).unwrap();
        app.call_method(
            Some(NAME),
            session,
            Some("org.freedesktop.portal.Session"),
            "Close",
            &(),
        )
        .await
        .unwrap();
    });
}

#[test]
fn video_uses_separate_bus_and_binds_handle_to_sender() {
    zruntime::block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let (mut desktop, system) = bus(&dir, "desktop").await;
        let (mut private, socket) = bus(&dir, "private").await;
        let _host = zruntime::spawn(async move { desktop.run().await });
        let _cast = connect(&system)
            .name(NAME)
            .serve_at(ROOT, Cast)
            .build()
            .await
            .unwrap();
        let capture = Capture::default();
        let video = video::ScreenCast::new(10123, capture.clone(), move || Ok(connect(&system)));
        let _lease = attach(10123, &private, gtk(|_, _| panic!()), Some(video))
            .await
            .unwrap();
        let _server = zruntime::spawn(async move { private.run().await });
        let app = connect(&socket).build().await.unwrap();
        let other = connect(&socket).build().await.unwrap();
        let mut events = MessageStream::from(&app);
        let iface = "org.freedesktop.portal.ScreenCast";
        let path: Path = app
            .call_method(
                Some(NAME),
                ROOT,
                Some(iface),
                "CreateSession",
                &(Options::new(),),
            )
            .await
            .unwrap()
            .body()
            .deserialize()
            .unwrap();
        let (code, results) = response(&mut events, &path).await;
        assert_eq!(code, 0);
        let session =
            Path::try_from(<&str>::try_from(&results["session_handle"]).unwrap()).unwrap();
        assert_ne!(session.as_str(), "/desktop_session");
        let args = (&session, Options::new());
        assert!(app
            .call_method(Some(NAME), ROOT, Some(iface), "OpenPipeWireRemote", &args)
            .await
            .is_err());
        let opts = Options::from([("restore_token".into(), Str::from("ignored").into())]);
        let path = app
            .call_method(
                Some(NAME),
                ROOT,
                Some(iface),
                "SelectSources",
                &(&session, opts),
            )
            .await
            .unwrap()
            .body()
            .deserialize()
            .unwrap();
        assert_eq!(response(&mut events, &path).await.0, 0);
        let path = app
            .call_method(
                Some(NAME),
                ROOT,
                Some(iface),
                "Start",
                &(&session, "untrusted", Options::new()),
            )
            .await
            .unwrap()
            .body()
            .deserialize()
            .unwrap();
        assert_eq!(response(&mut events, &path).await.0, 0);
        assert_eq!(capture.update(false), Some(10123));
        assert!(other
            .call_method(Some(NAME), ROOT, Some(iface), "OpenPipeWireRemote", &args)
            .await
            .is_err());
        let _: zbus::wire::OwnedFd = app
            .call_method(Some(NAME), ROOT, Some(iface), "OpenPipeWireRemote", &args)
            .await
            .unwrap()
            .body()
            .deserialize()
            .unwrap();
        capture.update(true);
        SharedRuntime::current()
            .unwrap()
            .timeout(Duration::from_secs(2), async {
                while let Some(Ok(msg)) = events.next().await {
                    if msg
                        .header()
                        .member()
                        .is_some_and(|m| m.as_str() == "Closed")
                    {
                        return;
                    }
                }
                panic!("session did not close")
            })
            .await
            .unwrap();
        assert!(app
            .call_method(
                Some(NAME),
                ROOT,
                Some(iface),
                "CreateSession",
                &(Options::new(),)
            )
            .await
            .is_err());
    });
}

//! The supervisor's connected socket carries one standard impl.FileChooser
//! call. Neither the bar nor the app connects to a socket in USER's home.
use super::*;
use zbus::wire::Variant;

pub(super) async fn import(
    uid: u32,
    id: Path,
    start: Documents,
    permit: Permit,
) -> Result<Response> {
    let (tx, rx) = mpmc::bounded(1.try_into().unwrap());
    std::thread::Builder::new()
        .name("document-launch".into())
        .spawn(move || {
            let _ = tx.try_send(start().map(|s| (s, permit)));
        })?;
    let (socket, _permit) = rx.recv().await.context("document launch failed")??;
    let peer = Builder::unix_stream(socket).p2p().build().await?;
    let reply = peer
        .call_method(
            None::<&str>,
            ROOT,
            Some("org.freedesktop.impl.portal.FileChooser"),
            "OpenFile",
            &(id, format!("org.mesh.uid{uid}"), "", "", Options::new()),
        )
        .await?;
    Ok(reply.body().deserialize()?)
}

type Export = fn(u32, &str) -> Result<String>;
struct Importer {
    export: Export,
    local: std::sync::Mutex<Option<Builder<'static>>>,
}

#[zbus::interface(name = "org.freedesktop.impl.portal.FileChooser")]
impl Importer {
    async fn open_file(
        &self,
        _id: Path,
        app: String,
        _parent: String,
        _title: String,
        _options: Options,
    ) -> fdo::Result<Response> {
        let uid = app
            .strip_prefix("org.mesh.uid")
            .and_then(|n| n.parse::<u32>().ok())
            .filter(|uid| (10000..=19999).contains(uid))
            .ok_or_else(|| fdo::Error::AccessDenied("expected numeric compartment".into()))?;
        let local = self
            .local
            .lock()
            .unwrap()
            .take()
            .ok_or_else(|| fdo::Error::AccessDenied("already used".into()))?;
        choose(uid, self.export, local).await.map_err(failed)
    }
}

// Make a fresh call as USER. No app-supplied filenames, titles, paths,
// filters or window handles enter the shared chooser.
async fn choose(uid: u32, export: Export, local: Builder<'static>) -> Result<Response> {
    let local = local.build().await?;
    let mut stream = MessageStream::from(&local);
    let opts = Options::from([(
        "current_folder".into(),
        Variant::from(b"/home/user/Documents\0".to_vec()).try_into()?,
    )]);
    let reply = local
        .call_method(
            Some(NAME),
            ROOT,
            Some("org.freedesktop.portal.FileChooser"),
            "OpenFile",
            &("", format!("Share one read-only copy with UID {uid}"), opts),
        )
        .await?;
    let service = reply
        .header()
        .sender()
        .context("missing service")?
        .to_string();
    let (code, mut results) = video::response(&mut stream, &service, reply).await?;
    if code != 0 {
        return Ok((code, Options::new()));
    }
    let uris = Vec::<String>::try_from(results.remove("uris").context("missing URI")?)?;
    ensure!(uris.len() == 1, "expected one selection");
    let uri = export(uid, &uris[0])?;
    Ok((
        0,
        Options::from([("uris".into(), Variant::from(vec![uri]).try_into()?)]),
    ))
}

/// Runs in the fixed USER template. Closing the activation socket ends
/// the helper and its private chooser connection, including on cancellation.
pub fn serve(socket: UnixStream, export: Export) -> Result<()> {
    serve_on(socket, export, crate::notifications::session_builder()?)
}

fn serve_on(socket: UnixStream, export: Export, local: Builder<'static>) -> Result<()> {
    zruntime::block_on(async move {
        let rt = SharedRuntime::current()?;
        let peer = rt
            .timeout(
                Duration::from_secs(5),
                Builder::unix_stream(socket)
                    .server(zbus::Guid::generate())
                    .p2p()
                    .serve_at(
                        ROOT,
                        Importer {
                            export,
                            local: std::sync::Mutex::new(Some(local)),
                        },
                    )
                    .build(),
            )
            .await??;
        let _ = rt.timeout(WAIT, peer.closed()).await;
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    struct User;
    #[zbus::interface(name = "org.freedesktop.portal.FileChooser")]
    impl User {
        async fn open_file(
            &self,
            parent: String,
            title: String,
            opts: Options,
            #[zbus(header)] h: Header<'_>,
            #[zbus(connection)] conn: &Connection,
        ) -> Path {
            assert!(parent.is_empty());
            assert_eq!(title, "Share one read-only copy with UID 10007");
            assert_eq!(opts.len(), 1);
            assert_eq!(
                Vec::<u8>::try_from(opts["current_folder"].clone()).unwrap(),
                b"/home/user/Documents\0"
            );
            let reply = Options::from([(
                "uris".into(),
                Variant::from(vec!["file:///home/user/Documents/one"])
                    .try_into()
                    .unwrap(),
            )]);
            conn.emit_signal(h.sender(), "/pick", REQUEST, "Response", &(0u32, reply))
                .await
                .unwrap();
            Path::try_from("/pick").unwrap()
        }
    }

    #[test]
    fn one_shot_import_sends_only_the_export_uri() {
        static SOCKET: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
        zruntime::block_on(async {
            let tmp = tempfile::tempdir().unwrap();
            let socket = tmp.path().join("user");
            SOCKET.set(socket.clone()).unwrap();
            let mut bus = Bus::for_address(Some(&format!("unix:path={}", socket.display())))
                .await
                .unwrap();
            let _task = zruntime::spawn(async move { bus.run().await });
            let _user = Builder::unix_stream(UnixStream::connect(&socket).unwrap())
                .name(NAME)
                .serve_at(ROOT, User)
                .build()
                .await
                .unwrap();
            let permit = Arc::new(Busy::default()).acquire().unwrap();
            let work = import(
                10007,
                Path::try_from("/request").unwrap(),
                || {
                    let (server, client) = UnixStream::pair()?;
                    std::thread::spawn(move || {
                        serve_on(
                            server,
                            |uid, uri| {
                                ensure!(uid == 10007 && uri == "file:///home/user/Documents/one");
                                Ok("file:///run/mesh-documents/doc-test/one".into())
                            },
                            Builder::unix_stream(
                                UnixStream::connect(SOCKET.get().unwrap()).unwrap(),
                            ),
                        )
                        .unwrap();
                    });
                    Ok(client)
                },
                permit,
            );
            let (code, mut reply) = SharedRuntime::current()
                .unwrap()
                .timeout(Duration::from_secs(4), work)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(code, 0);
            assert_eq!(
                Vec::<String>::try_from(reply.remove("uris").unwrap()).unwrap(),
                ["file:///run/mesh-documents/doc-test/one"]
            );
        });
    }
}

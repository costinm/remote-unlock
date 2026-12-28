use super::*;

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("windows-{}", getrandom::u64().unwrap()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn service(&self) -> Service {
        Service::bind_dir(File::open(&self.0).unwrap()).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn read_list(socket: &mut UnixStream) -> Vec<Window> {
    let mut buf = [0; 2048];
    let n = socket.read(&mut buf).unwrap();
    wire::parse_list(&fval_rpc::decode_reply(&buf[..n]).unwrap()).unwrap()
}

#[test]
fn lock_redacts_stream_and_blocks_activation() {
    let dir = Fixture::new();
    let mut service = dir.service();
    let window = Window::new("Editor", "private", true);
    service.set_local(vec![window.clone()]);
    let mut socket = UnixStream::connect(&service.path).unwrap();
    socket.set_nonblocking(true).unwrap();
    // Numeric watch method, fragmented envelope.
    socket.write_all(&[fval::wire::op::TAGGED, 2, 1]).unwrap();
    service.dispatch(false);
    assert_eq!(
        socket.read(&mut [0]).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    socket.write_all(&[3, 7, fval::wire::op::BREAK]).unwrap();
    service.dispatch(false);
    assert_eq!(read_list(&mut socket), std::slice::from_ref(&window));
    let activate = fval_rpc::encode_message(
        "window",
        "activate",
        &json::obj(vec![("id", Value::Int(window.id as i64))]),
    )
    .unwrap();
    socket.write_all(&activate).unwrap();
    assert_eq!(service.dispatch(false).1, [window.id]);
    assert_eq!(
        socket.read(&mut [0]).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    socket.write_all(&activate).unwrap();
    assert!(service.dispatch(true).1.is_empty());
    assert!(read_list(&mut socket).is_empty());
    assert!(service.entries().is_empty());
    service.dispatch(false);
    assert_eq!(read_list(&mut socket), [window]);
    service.set_local(vec![]);
    socket.write_all(&activate).unwrap();
    assert!(service.dispatch(false).1.is_empty());
}

#[test]
fn peer_activation_and_input_are_independent() {
    let a = Fixture::new();
    let b = Fixture::new();
    let mut source = a.service();
    let mut peer = b.service();
    let editor = Window::new("Editor", "", true);
    peer.set_local(vec![editor.clone()]);
    source.peers.insert(
        "peer".into(),
        Peer {
            path: peer.path.clone(),
            link: None,
            windows: vec![],
            retry: Instant::now(),
        },
    );
    source.dispatch(false);
    peer.dispatch(false);
    source.dispatch(false);
    let target = WindowRef {
        host: "peer".into(),
        id: editor.id,
    };
    assert!(!source.entries()[0].keyboard);
    assert!(source.activate(&target).is_none());
    source.dispatch(false);
    assert_eq!(peer.dispatch(false).1, [editor.id]);
    assert!(!source.entries()[0].keyboard);
    let mut publisher = UnixStream::connect(&source.path).unwrap();
    let input = InputRoute {
        keyboard: Some(target),
        mouse: None,
    };
    publisher
        .write_all(
            &fval_rpc::encode_message("window", "publish_input", &wire::route(&input)).unwrap(),
        )
        .unwrap();
    source.dispatch(false);
    assert!(source.entries()[0].keyboard);
    assert!(!source.entries()[0].mouse);
    source.dispatch(true);
    source.dispatch(false);
    assert!(!source.entries()[0].keyboard);
    drop(peer);
    source.dispatch(false);
    assert!(source.entries().is_empty());
}

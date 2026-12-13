//! Integration check proving `busd 0.8.0` supports `org.bluez` ownership and `SCM_RIGHTS` FD passing.

use busd::bus::Bus;
use busd::config::Config;
use busd::policy::{Ids, Policy};
use futures_util::future::{select, Either};
use remote_audio::bus_policy::build_bus_policy_xml;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::pin::pin;
use std::sync::Arc;
use zbus::{connection, interface, proxy, OwnedFd};

struct FdService {
    send_fd: std::sync::Mutex<Option<std::os::fd::OwnedFd>>,
}

#[interface(name = "org.bluez.TestTransport1")]
impl FdService {
    fn acquire(&self) -> zbus::fdo::Result<OwnedFd> {
        let fd = self
            .send_fd
            .lock()
            .unwrap()
            .take()
            .ok_or_else(|| zbus::fdo::Error::Failed("already acquired".into()))?;
        Ok(OwnedFd::from(fd))
    }
}

#[proxy(
    interface = "org.bluez.TestTransport1",
    default_service = "org.bluez.Test",
    default_path = "/org/bluez/Test"
)]
trait TestTransport {
    fn acquire(&self) -> zbus::Result<OwnedFd>;
}

#[test]
fn busd_passes_unix_fd_between_clients() {
    let dir = std::env::temp_dir().join(format!("bt-bus-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let sock_path = dir.join("bus.sock");
    let addr = format!("unix:path={}", sock_path.display());

    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<String>();
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();

    let uid = unsafe { libc::geteuid() } as u32;
    let xml = build_bus_policy_xml(uid, &[], &[], &[]);
    let cfg = Config::parse(&xml).unwrap();
    let policy = Arc::new(Policy::new(&cfg, &Ids::read(), uid));

    let bus_thread = std::thread::spawn(move || {
        zruntime::block_on(async move {
            let mut bus = Bus::for_address(Some(&addr)).await.unwrap();
            bus.set_policy(policy).await;
            ready_tx.send(bus.address().to_string()).unwrap();

            {
                let running = pin!(bus.run());
                let stop = pin!(stop_rx);
                match select(running, stop).await {
                    Either::Left((res, _)) => res.unwrap(),
                    Either::Right((_, _)) => {}
                }
            }
            let _ = bus.cleanup().await;
        });
    });

    let bus_addr = ready_rx.recv().unwrap();

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    rt.block_on(async move {
        let (local_end, peer_end) = UnixStream::pair().unwrap();

        let service_conn = connection::Builder::address(bus_addr.as_str())
            .name("org.bluez.Test")
            .serve_at(
                "/org/bluez/Test",
                FdService {
                    send_fd: std::sync::Mutex::new(Some(peer_end.into())),
                },
            )
            .build()
            .await
            .unwrap();

        let client_conn = connection::Builder::address(bus_addr.as_str())
            .build()
            .await
            .unwrap();

        let proxy = TestTransportProxy::new(&client_conn).await.unwrap();
        let passed_fd = proxy.acquire().await.unwrap();
        let std_fd: std::os::fd::OwnedFd = passed_fd.into();
        let mut received_stream = UnixStream::from(std_fd);

        let mut writer = local_end;
        writer.write_all(b"a2dp-fd-ok").unwrap();
        let mut buf = [0u8; 10];
        received_stream.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"a2dp-fd-ok");

        drop(proxy);
        drop(client_conn);
        drop(service_conn);
    });

    let _ = stop_tx.send(());
    bus_thread.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

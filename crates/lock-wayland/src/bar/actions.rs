//! Delivers user-selected, locally configured calls to a trusted mesh gateway.

use super::{
    config::{self, Action, Gateway},
    desktop::{
        self,
        open::{Open, Reply},
        Desktop,
    },
};
use anyhow::{ensure, Context, Result};
use lock_common::{
    fval_rpc, ipc,
    json::{self, JsonValue},
    launcher::{Instance, Lifecycle},
};
use smithay_client_toolkit::reexports::calloop::channel;
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::Shutdown,
    sync::mpsc::{self, SyncSender},
    thread,
};

pub(super) enum Request {
    Open(String, Reply),
    Discover(u64, bool),
    Control(Instance, Lifecycle),
    Desktop(Desktop, desktop::Identity, Option<Open>),
    Action(Action),
    Launch(lock_common::launcher::App),
}

pub(super) enum Event {
    Profile(String, String),
    Child(std::process::Child),
    Handlers(Open, Vec<Desktop>),
    Apps(u64, Vec<Desktop>, Vec<Instance>),
    Failed(&'static str),
}

pub(super) fn start(
    gateway: Option<Gateway>,
    app_dirs: Vec<std::path::PathBuf>,
    events: channel::Sender<Event>,
) -> Result<SyncSender<Request>> {
    let (tx, rx) = mpsc::sync_channel(4);
    thread::Builder::new()
        .name("bar-actions".into())
        .spawn(move || {
            // Serialize initial creation with requests without blocking Wayland.
            let _ = std::panic::catch_unwind(|| {
                if let Err(err) = desktop::ensure_cache() {
                    lock_common::log_error!("lock-wayland: initial desktop cache: {err:#}");
                }
            });
            for action in rx {
                // Contain one failed operation; never replay a launch or RPC.
                let result =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match action {
                        Request::Open(target, reply) => {
                            if let Some((open, handlers)) = Open::resolve(target, reply, &app_dirs)
                            {
                                let _ = events.send(Event::Handlers(open, handlers));
                            }
                            Ok(())
                        }
                        Request::Discover(id, include_instances) => {
                            let instances = if include_instances {
                                desktop::activation::instances().unwrap_or_default()
                            } else {
                                Vec::new()
                            };
                            let _ = events.send(Event::Apps(
                                id,
                                desktop::apps(None, &app_dirs),
                                instances,
                            ));
                            Ok(())
                        }
                        Request::Control(instance, action) => {
                            desktop::activation::apply(&instance, action)
                        }
                        Request::Desktop(app, identity, open) => {
                            let profile = match &identity {
                                desktop::Identity::Compartment(name) => {
                                    Some((app.id.clone(), name.clone()))
                                }
                                _ => None,
                            };
                            // Local-route choices feed the launch cache; the
                            // picker stays available to change them later.
                            let cached = config::cache_key(&app.id, &identity)
                                .filter(|_| app.route == desktop::Route::Local)
                                .map(|name| (app.id.clone(), name));
                            let child = match open {
                                Some(open) => open.launch(app, identity)?,
                                None => app.launch_with(None, identity)?,
                            };
                            if let Some((id, name)) = profile {
                                let _ = events.send(Event::Profile(id, name));
                            }
                            if let Some((id, name)) = cached {
                                if let Err(err) = super::config::remember_choice(&id, &name) {
                                    lock_common::log_error!(
                                        "lock-wayland: launch cache: {err:#}"
                                    );
                                }
                            }
                            track(&events, child)
                        }
                        Request::Action(call) => gateway
                            .as_ref()
                            .context("no gateway")
                            .and_then(|g| invoke(g, call)),
                        Request::Launch(app) => gateway
                            .as_ref()
                            .context("no gateway")
                            .and_then(|g| launch(g, app)),
                    }))
                    .unwrap_or_else(|_| Err(anyhow::anyhow!("action panicked")));
                if let Err(err) = result {
                    lock_common::log_error!("lock-wayland bar action: {err:#}");
                    let reason = err
                        .downcast_ref::<desktop::activation::Refused>()
                        .map_or("Check the session log", |e| e.0);
                    let _ = events.send(Event::Failed(reason));
                }
            }
        })?;
    Ok(tx)
}

/// Cache the last identity used for a Local app so the next launch reuses it.
/// The picker stays available; a new choice overwrites the entry.

fn track(events: &channel::Sender<Event>, child: Option<std::process::Child>) -> Result<()> {
    if let Some(child) = child {
        let _ = events.send(Event::Child(child));
    }
    Ok(())
}

fn launch(gateway: &Gateway, app: lock_common::launcher::App) -> Result<()> {
    call(gateway, &app.start_message()?)
}

const MAX_REPLY: u64 = 64 * 1024;

fn invoke(gateway: &Gateway, action: Action) -> Result<()> {
    if gateway.json_rpc {
        ensure!(
            action.host.is_none(),
            "direct JSON-RPC actions cannot name a remote host"
        );
        let method = format!("{}.{}", action.component, action.method);
        let request = json::rpc_request_line(&JsonValue::Int(1), &method, &action.params);
        let mut stream = ipc::connect(&gateway.socket, gateway.uid)?;
        stream.write_all(request.as_bytes())?;
        let mut reply = String::new();
        BufReader::new(stream.take(MAX_REPLY + 1)).read_line(&mut reply)?;
        ensure!(
            reply.ends_with('\n') && reply.len() as u64 <= MAX_REPLY,
            "invalid gateway reply size"
        );
        json::extract_rpc_result(&reply)?;
        return Ok(());
    }
    let request = fval_rpc::encode_request(
        &action.component,
        &action.method,
        Some(&JsonValue::Int(1)),
        &action.params,
        action.host.as_deref(),
    )?;
    call(gateway, &request)
}

fn call(gateway: &Gateway, request: &[u8]) -> Result<()> {
    let mut stream = ipc::connect(&gateway.socket, gateway.uid)?;
    stream.write_all(request)?;
    stream.shutdown(Shutdown::Write)?;
    let reply = crate::idle_rpc::read_fval_reply_blocking(&mut stream, false)?
        .context("gateway closed before replying")?;
    fval_rpc::decode_reply(&reply)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gateway_start_reports_refusal() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let gateway = Gateway {
            socket: dir.path().join("gateway"),
            uid: unsafe { libc::geteuid() },
            json_rpc: false,
        };
        let listener = std::os::unix::net::UnixListener::bind(&gateway.socket)?;
        let server = thread::spawn(move || -> Result<()> {
            let (mut socket, _) = listener.accept()?;
            let mut message = Vec::new();
            socket.read_to_end(&mut message)?;
            assert!(message.starts_with(&[0xf4, 2, 2, 3, 1]) && message.ends_with(&[13, 3, 0xff]));
            socket.write_all(&[0xf4, 3, 1, 7, 1, 0xff])?;
            Ok(())
        });
        let result = launch(
            &gateway,
            lock_common::launcher::App {
                name: "Demo".into(),
                unit: "demo".into(),
                host: None,
                identity: None,
            },
        );
        server.join().unwrap()?;
        assert!(result.unwrap_err().to_string().contains("remote error"));
        Ok(())
    }
}

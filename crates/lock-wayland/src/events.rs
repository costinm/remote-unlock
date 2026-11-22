use std::{os::unix::net::UnixDatagram, path::PathBuf};

/// No receiver, acknowledgement, credentials, or authority. Dropped on error.
pub struct Events {
    sink: Option<(UnixDatagram, PathBuf)>,
}
impl Events {
    pub fn new(path: Option<PathBuf>) -> Self {
        let sink = path.and_then(|p| {
            let socket = UnixDatagram::unbound().ok()?;
            socket.set_nonblocking(true).ok()?;
            Some((socket, p))
        });
        Self { sink }
    }
    pub fn send(&self, event: &'static str) {
        if let Some((socket, path)) = &self.sink {
            let _ = socket.send_to(event.as_bytes(), path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn missing_sink_is_harmless() {
        Events::new(None).send("locked");
        Events::new(Some("/nonexistent/lock-wayland-event.sock".into())).send("locked");
    }
}

//! Renderer boundary for notification frontends.
use super::{config::PopupPosition, Urgency};
use std::{
    sync::mpsc,
    thread::{self, JoinHandle},
    time::Instant,
};
pub type Renderer = fn(PopupConfig, mpsc::Receiver<PopupCmd>, mpsc::Sender<PopupEvent>);
/// Single toast card shown by the Wayland popup surface.
#[derive(Clone, Debug)]
pub struct PopupCard {
    pub id: u32,
    pub app_name: String,
    pub summary: String,
    pub body: String,
    pub urgency: Urgency,
    pub unread_count: usize,
    pub action_label: Option<String>,
    pub timeout_ms: u32,
    pub expires_at: Option<Instant>,
}

/// Commands from the daemon coordinator to the Wayland popup thread.
pub enum PopupCmd {
    Show(PopupCard),
    Close(u32),
    ClearAll,
    Shutdown,
}

/// Events emitted from the Wayland popup thread back to the daemon coordinator.
#[derive(Clone, Debug)]
pub enum PopupEvent {
    Clicked { id: u32, button: u32 },
    Expired { id: u32 },
    StatusChanged { connected: bool },
}

#[derive(Clone, Debug)]
pub struct PopupConfig {
    pub position: PopupPosition,
    pub width: u32,
    pub scale: u32,
    pub max_popups: usize,
}

pub struct PopupHandle {
    tx: mpsc::Sender<PopupCmd>,
    join: Option<JoinHandle<()>>,
}

impl PopupHandle {
    pub fn spawn(render: Renderer, cfg: PopupConfig, events: mpsc::Sender<PopupEvent>) -> Self {
        let (tx, rx) = mpsc::channel();
        let join = thread::spawn(move || render(cfg, rx, events));
        Self {
            tx,
            join: Some(join),
        }
    }
    pub fn show(&self, card: PopupCard) {
        let _ = self.tx.send(PopupCmd::Show(card));
    }

    pub fn close(&self, id: u32) {
        let _ = self.tx.send(PopupCmd::Close(id));
    }

    pub fn clear_all(&self) {
        let _ = self.tx.send(PopupCmd::ClearAll);
    }

    pub fn shutdown(&mut self) {
        let _ = self.tx.send(PopupCmd::Shutdown);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for PopupHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

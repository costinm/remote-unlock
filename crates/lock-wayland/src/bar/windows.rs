use super::Bar;
use handle::ZwlrForeignToplevelHandleV1 as Handle;
use lock_common::window::{Entry, Service, Window, WindowRef};
use manager::ZwlrForeignToplevelManagerV1 as Manager;
use smithay_client_toolkit::reexports::protocols_wlr::foreign_toplevel::v1::client::{
    zwlr_foreign_toplevel_handle_v1 as handle, zwlr_foreign_toplevel_manager_v1 as manager,
};
use wayland_client::{
    globals::GlobalList, protocol::wl_seat::WlSeat, Connection, Dispatch, QueueHandle,
};

struct Toplevel {
    handle: Handle,
    pending: Window,
    committed: Option<Window>,
}

pub(super) struct Windows {
    pub recent: super::search::Recent,
    service: Option<Service>,
    handles: Vec<Toplevel>,
    dirty: bool,
    pub entries: Vec<Entry>,
}

impl Windows {
    pub fn new(globals: &GlobalList, qh: &QueueHandle<Bar>) -> Self {
        let service = Service::bind()
            .map_err(|e| lock_common::log_error!("window service: {e:#}"))
            .ok();
        if service.is_some() {
            let _ = globals.bind::<Manager, _, _>(qh, 1..=3, ());
        }
        Self {
            recent: Default::default(),
            service,
            handles: vec![],
            dirty: false,
            entries: vec![],
        }
    }

    pub fn dispatch(&mut self, locked: bool, seat: Option<WlSeat>) -> bool {
        let Some(service) = &mut self.service else {
            return false;
        };
        if std::mem::take(&mut self.dirty) {
            service.set_local(
                self.handles
                    .iter()
                    .filter_map(|h| h.committed.clone())
                    .collect(),
            );
        }
        let (changed, requests) = service.dispatch(locked);
        if changed {
            let entries = service.entries();
            self.recent.focus_changes(&self.entries, &entries);
            self.entries = entries;
        }
        for id in requests {
            self.activate(id, seat.as_ref());
        }
        changed
    }

    fn activate(&self, id: u64, seat: Option<&WlSeat>) {
        if let Some(seat) = seat {
            if let Some(h) = self.handles.iter().find(|h| h.pending.id == id) {
                h.handle.activate(seat);
            }
        }
    }

    pub(super) fn select(&mut self, target: &WindowRef, seat: Option<WlSeat>) {
        if let Some(id) = self.service.as_mut().and_then(|s| s.activate(target)) {
            self.activate(id, seat.as_ref());
        }
    }
}

impl Dispatch<Manager, ()> for Bar {
    wayland_client::event_created_child!(Bar,Manager,[
        manager::EVT_TOPLEVEL_OPCODE => (Handle,())
    ]);
    fn event(
        app: &mut Self,
        _: &Manager,
        event: manager::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let windows = &mut app.windows;
        match event {
            manager::Event::Toplevel { toplevel } => windows.handles.push(Toplevel {
                handle: toplevel,
                pending: Window::new("", "", false),
                committed: None,
            }),
            manager::Event::Finished => {
                for h in windows.handles.drain(..) {
                    h.handle.destroy();
                }
                windows.dirty = true;
            }
            _ => {}
        }
    }
}

impl Dispatch<Handle, ()> for Bar {
    fn event(
        app: &mut Self,
        handle: &Handle,
        event: handle::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let windows = &mut app.windows;
        let Some(i) = windows.handles.iter().position(|h| h.handle == *handle) else {
            return;
        };
        let h = &mut windows.handles[i];
        match event {
            handle::Event::Title { title } => h.pending.title = title,
            handle::Event::AppId { app_id } => h.pending.app = app_id,
            handle::Event::State { state } => {
                h.pending.active = state
                    .chunks_exact(4)
                    .any(|s| s == (handle::State::Activated as u32).to_ne_bytes())
            }
            handle::Event::Done => {
                h.committed = Some(h.pending.clone());
                windows.dirty = true;
            }
            handle::Event::Closed => {
                windows.handles.remove(i);
                handle.destroy();
                windows.dirty = true;
            }
            _ => {}
        }
    }
}

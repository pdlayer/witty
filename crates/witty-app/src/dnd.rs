//! File drag-and-drop over the Wayland data-device protocol.
//!
//! winit 0.30 implements XDND on X11, but its Wayland backend has no
//! `wl_data_device` handling, so `WindowEvent::DroppedFile` never fires
//! there. This adapter runs on winit's existing Wayland connection (a guest
//! backend, so the display is never closed by us) and reports drops through
//! [`UserEvent`].

use std::collections::HashMap;
use std::ffi::c_void;
use std::fs::File;
use std::io::Read;
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStringExt as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fd::BorrowedFd;
use rustix::io::Errno;
use rustix::pipe::{PipeFlags, pipe_with};
use tracing::{debug, warn};
use wayland_backend::sys::client::Backend;
use wayland_client::backend::ObjectId;
use wayland_client::protocol::{
    wl_data_device::{self, WlDataDevice},
    wl_data_device_manager::{self, DndAction, WlDataDeviceManager},
    wl_data_offer::{self, WlDataOffer},
    wl_registry::{self, WlRegistry},
    wl_seat::{self, WlSeat},
};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum};
use winit::event_loop::EventLoopProxy;

use crate::UserEvent;

const MIME_URI_LIST: &str = "text/uri-list";
/// Poll timeout right after a batch; winit may read events into our queue
/// between our dispatch and the next poll.
const SHORT_TIMEOUT: Timespec = Timespec {
    tv_sec: 0,
    tv_nsec: 50_000_000,
};
/// Idle timeout; a no-op wake five times a second costs nothing and keeps
/// shutdown responsive.
const LONG_TIMEOUT: Timespec = Timespec {
    tv_sec: 0,
    tv_nsec: 200_000_000,
};

/// A drag-and-drop source on winit's Wayland connection.
pub struct WaylandDnd {
    shutdown: Arc<AtomicBool>,
    /// Keeps the guest backend alive after the worker thread exits.
    _connection: Connection,
    thread: Option<JoinHandle<()>>,
    /// Kept alive so the registry keeps delivering hot-plug events.
    _registry: WlRegistry,
}

struct DndState {
    proxy: EventLoopProxy<UserEvent>,
    /// Raw `wl_surface` pointer of witty's window.
    surface: usize,
    seat: Option<WlSeat>,
    seat_name: u32,
    manager: Option<WlDataDeviceManager>,
    manager_name: u32,
    device: Option<WlDataDevice>,
    /// Mime types advertised for each live offer.
    offers: HashMap<ObjectId, Vec<String>>,
    drag: Option<WlDataOffer>,
    /// Whether the compositor selected a non-empty drag action for the
    /// current offer; `wl_data_offer.finish` is only valid in that case.
    action_received: bool,
}

impl WaylandDnd {
    /// Create the adapter from winit's raw Wayland pointers.
    ///
    /// Returns `None` when the session is not Wayland.
    pub fn new(
        display: *mut c_void,
        surface: *mut c_void,
        proxy: EventLoopProxy<UserEvent>,
    ) -> Option<Self> {
        if display.is_null() || surface.is_null() {
            return None;
        }
        // SAFETY: winit owns the display for the lifetime of the event loop,
        // which outlives this adapter. `from_foreign_display` creates a guest
        // backend that never closes the connection.
        let backend = unsafe { Backend::from_foreign_display(display.cast()) };
        let connection = Connection::from_backend(backend);
        let queue: EventQueue<DndState> = connection.new_event_queue();
        let qh = queue.handle();
        let registry = connection.display().get_registry(&qh, ());
        let state = DndState {
            proxy,
            surface: surface as usize,
            seat: None,
            seat_name: 0,
            manager: None,
            manager_name: 0,
            device: None,
            offers: HashMap::new(),
            drag: None,
            action_received: false,
        };
        let shutdown = Arc::new(AtomicBool::new(false));
        let thread = spawn(display, connection.clone(), queue, state, shutdown.clone())?;
        Some(Self {
            shutdown,
            _connection: connection,
            thread: Some(thread),
            _registry: registry,
        })
    }
}

impl Drop for WaylandDnd {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Drive the data-device queue on its own thread.
///
/// winit's calloop source reads every message from the shared socket but
/// only dispatches its own queue, and `AboutToWait` is skipped when none of
/// its events fired. Dispatching our queue here means a drop is handled even
/// if the main loop is completely idle.
fn spawn(
    display: *mut c_void,
    connection: Connection,
    mut queue: EventQueue<DndState>,
    mut state: DndState,
    shutdown: Arc<AtomicBool>,
) -> Option<JoinHandle<()>> {
    // SAFETY: winit owns the display for as long as the event loop runs,
    // which outlives this worker thread.
    let fd = unsafe {
        wayland_sys::ffi_dispatch!(
            wayland_sys::client::wayland_client_handle(),
            wl_display_get_fd,
            display.cast()
        )
    };
    if fd < 0 {
        debug!("drag-and-drop: could not get the Wayland fd");
        return None;
    }
    let spawned = std::thread::Builder::new()
        .name("witty-dnd".into())
        .spawn(move || {
            // SAFETY: the fd is owned by the Wayland display; this thread
            // only polls it and never closes it.
            let fd = unsafe { BorrowedFd::borrow_raw(fd) };
            let mut timeout = Timespec::default();
            loop {
                if shutdown.load(Ordering::Relaxed) {
                    break;
                }
                if connection.flush().is_err() {
                    break;
                }
                match queue.dispatch_pending(&mut state) {
                    Ok(count) if count > 0 => timeout = SHORT_TIMEOUT,
                    Ok(_) => {}
                    Err(error) => {
                        warn!("drag-and-drop dispatch failed: {error}");
                        break;
                    }
                }
                let mut poll_fd = PollFd::new(&fd, PollFlags::IN);
                match poll(std::slice::from_mut(&mut poll_fd), Some(&timeout)) {
                    Ok(0) => {
                        timeout = LONG_TIMEOUT;
                        continue;
                    }
                    Ok(_) => {}
                    Err(Errno::INTR) => continue,
                    Err(_) => break,
                }
                if poll_fd
                    .revents()
                    .intersects(PollFlags::NVAL | PollFlags::HUP | PollFlags::ERR)
                {
                    break;
                }
                // Let winit's source read the batch into our queue first.
                for _ in 0..50 {
                    if shutdown.load(Ordering::Relaxed) {
                        break;
                    }
                    let mut poll_fd = PollFd::new(&fd, PollFlags::IN);
                    match poll(
                        std::slice::from_mut(&mut poll_fd),
                        Some(&Timespec::default()),
                    ) {
                        Ok(0) => break,
                        Ok(_) => {}
                        Err(Errno::INTR) => {}
                        Err(_) => return,
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
                timeout = SHORT_TIMEOUT;
            }
            state.reset_device();
            let _ = connection.flush();
        });
    match spawned {
        Ok(thread) => Some(thread),
        Err(error) => {
            debug!("drag-and-drop: failed to start the worker: {error}");
            None
        }
    }
}

impl DndState {
    fn maybe_create_device(&mut self, qh: &QueueHandle<Self>) {
        if self.device.is_some() {
            return;
        }
        let (Some(manager), Some(seat)) = (self.manager.clone(), self.seat.clone()) else {
            return;
        };
        self.device = Some(manager.get_data_device(&seat, qh, ()));
        debug!("drag-and-drop ready");
    }

    fn reset_device(&mut self) {
        if let Some(offer) = self.drag.take() {
            self.offers.remove(&offer.id());
            offer.destroy();
        }
        self.offers.clear();
        self.action_received = false;
        if let Some(device) = self.device.take()
            && device.version() >= 3
        {
            device.release();
        }
    }

    fn offer_supports_uri_list(&self, offer: &WlDataOffer) -> bool {
        self.offers.get(&offer.id()).is_some_and(|types| {
            types
                .iter()
                .any(|mime| mime.eq_ignore_ascii_case(MIME_URI_LIST))
        })
    }
}

impl Dispatch<WlRegistry, ()> for DndState {
    fn event(
        state: &mut Self,
        registry: &WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => match interface.as_str() {
                "wl_seat" if state.seat.is_none() => {
                    state.seat = Some(registry.bind(name, version.min(1), qh, ()));
                    state.seat_name = name;
                    state.maybe_create_device(qh);
                }
                "wl_data_device_manager" if state.manager.is_none() => {
                    state.manager = Some(registry.bind(name, version.min(3), qh, ()));
                    state.manager_name = name;
                    state.maybe_create_device(qh);
                }
                _ => {}
            },
            wl_registry::Event::GlobalRemove { name } => {
                if name == state.seat_name {
                    state.seat = None;
                    state.seat_name = 0;
                    state.reset_device();
                } else if name == state.manager_name {
                    state.manager = None;
                    state.manager_name = 0;
                    state.reset_device();
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<WlSeat, ()> for DndState {
    fn event(
        _: &mut Self,
        _: &WlSeat,
        _: wl_seat::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlDataDeviceManager, ()> for DndState {
    fn event(
        _: &mut Self,
        _: &WlDataDeviceManager,
        _: wl_data_device_manager::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlDataDevice, ()> for DndState {
    wayland_client::event_created_child!(DndState, WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (WlDataOffer, ()),
    ]);

    fn event(
        state: &mut Self,
        _: &WlDataDevice,
        event: wl_data_device::Event,
        _: &(),
        conn: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_device::Event::DataOffer { id } => {
                state.offers.insert(id.id(), Vec::new());
            }
            wl_data_device::Event::Enter {
                serial,
                surface,
                id,
                ..
            } => {
                // The compositor broadcasts drags for every surface of the
                // client; only react to witty's own window.
                if surface.id().as_ptr() as usize != state.surface {
                    return;
                }
                if let Some(offer) = state.drag.take() {
                    state.offers.remove(&offer.id());
                    offer.destroy();
                }
                let Some(offer) = id else {
                    let _ = state.proxy.send_event(UserEvent::DragHover(false));
                    return;
                };
                state.action_received = false;
                let supported = state.offer_supports_uri_list(&offer);
                if supported {
                    if offer.version() >= 3 {
                        offer.set_actions(DndAction::Copy, DndAction::Copy);
                    }
                    offer.accept(serial, Some(MIME_URI_LIST.to_string()));
                } else {
                    offer.accept(serial, None);
                }
                // The drop is often only milliseconds away; make sure the
                // compositor sees the acceptance before it decides.
                let _ = conn.flush();
                state.drag = Some(offer);
                let _ = state.proxy.send_event(UserEvent::DragHover(supported));
            }
            wl_data_device::Event::Leave => {
                if let Some(offer) = state.drag.take() {
                    state.offers.remove(&offer.id());
                    offer.destroy();
                }
                state.action_received = false;
                let _ = state.proxy.send_event(UserEvent::DragHover(false));
            }
            wl_data_device::Event::Motion { .. } => {}
            wl_data_device::Event::Drop => {
                let Some(offer) = state.drag.take() else {
                    return;
                };
                let supported = state.offer_supports_uri_list(&offer);
                state.offers.remove(&offer.id());
                let _ = state.proxy.send_event(UserEvent::DragHover(false));
                if !supported {
                    offer.destroy();
                    return;
                }
                let (read_fd, write_fd) = match pipe_with(PipeFlags::CLOEXEC) {
                    Ok(pipe) => pipe,
                    Err(error) => {
                        warn!("failed to create a pipe for dropped data: {error}");
                        offer.destroy();
                        return;
                    }
                };
                offer.receive(MIME_URI_LIST.to_string(), write_fd.as_fd());
                drop(write_fd);
                let _ = conn.flush();

                // The worker thread is not the UI thread, so reading the
                // pipe here is fine and keeps the offer on one thread.
                let finish = offer.version() >= 3 && state.action_received;
                let mut data = Vec::new();
                if let Err(error) = File::from(read_fd).read_to_end(&mut data) {
                    debug!("failed to read dropped data: {error}");
                }
                let paths = parse_uri_list(&data);
                if !paths.is_empty() {
                    let _ = state.proxy.send_event(UserEvent::DroppedFiles(paths));
                }
                // `finish` is only valid once the compositor has selected
                // an action; otherwise destroying is the correct cleanup.
                if finish {
                    offer.finish();
                }
                offer.destroy();
                let _ = conn.flush();
            }
            wl_data_device::Event::Selection { id: Some(offer) } => {
                // Clipboard offers belong to arboard's data-control
                // connection; just release ours.
                state.offers.remove(&offer.id());
                offer.destroy();
            }
            wl_data_device::Event::Selection { id: None } => {}
            _ => {}
        }
    }
}

impl Dispatch<WlDataOffer, ()> for DndState {
    fn event(
        state: &mut Self,
        offer: &WlDataOffer,
        event: wl_data_offer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_offer::Event::Offer { mime_type } => {
                state.offers.entry(offer.id()).or_default().push(mime_type);
            }
            wl_data_offer::Event::Action { dnd_action } => {
                state.action_received =
                    matches!(dnd_action, WEnum::Value(action) if !action.is_empty());
            }
            _ => {}
        }
    }
}

fn parse_uri_list(data: &[u8]) -> Vec<PathBuf> {
    let text = String::from_utf8_lossy(data);
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .filter_map(uri_to_path)
        .collect()
}

fn uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let path = rest.strip_prefix("localhost").unwrap_or(rest);
    if !path.starts_with('/') {
        return None;
    }
    let decoded = percent_decode(path)?;
    Some(PathBuf::from(std::ffi::OsString::from_vec(decoded)))
}

fn percent_decode(input: &str) -> Option<Vec<u8>> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let high = hex_digit(*bytes.get(index + 1)?)?;
            let low = hex_digit(*bytes.get(index + 2)?)?;
            out.push((high << 4) | low);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    Some(out)
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_file_uris() {
        let list = b"file:///tmp/one.txt\r\nfile:///tmp/two%20words.txt\r\n";
        assert_eq!(
            parse_uri_list(list),
            vec![
                PathBuf::from("/tmp/one.txt"),
                PathBuf::from("/tmp/two words.txt")
            ]
        );
    }

    #[test]
    fn ignores_comments_and_non_file_uris() {
        let list = b"# comment\r\nhttps://example.com/\r\n\r\nfile:///tmp/a\r\n";
        assert_eq!(parse_uri_list(list), vec![PathBuf::from("/tmp/a")]);
    }

    #[test]
    fn decodes_utf8_paths() {
        let list = "file:///tmp/%D0%BF%D1%80%D0%B8%D0%B2%D0%B5%D1%82.txt".as_bytes();
        assert_eq!(parse_uri_list(list), vec![PathBuf::from("/tmp/привет.txt")]);
    }

    #[test]
    fn accepts_localhost_authority() {
        assert_eq!(
            parse_uri_list(b"file://localhost/tmp/a\r\n"),
            vec![PathBuf::from("/tmp/a")]
        );
    }

    #[test]
    fn rejects_remote_authorities() {
        assert!(parse_uri_list(b"file://server/tmp/a\r\n").is_empty());
    }
}

//! The clipboard and primary selections, served by the input thread on the
//! app's own Wayland connection.

use std::collections::VecDeque;
use std::io::{ErrorKind, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::Poll;

use nix::fcntl::{FcntlArg, OFlag, fcntl};
use parking_lot::Mutex;
use tokio::io::Interest;
use tokio::io::unix::AsyncFd;
use tokio::sync::Notify;

use smithay_client_toolkit::data_device_manager::DataDeviceManagerState;
use smithay_client_toolkit::data_device_manager::WritePipe;
use smithay_client_toolkit::data_device_manager::data_device::{DataDevice, DataDeviceHandler};
use smithay_client_toolkit::data_device_manager::data_offer::{
    DataOfferError, DataOfferHandler, DragOffer,
};
use smithay_client_toolkit::data_device_manager::data_source::{
    CopyPasteSource, DataSourceHandler,
};
use smithay_client_toolkit::primary_selection::PrimarySelectionManagerState;
use smithay_client_toolkit::primary_selection::device::{
    PrimarySelectionDevice, PrimarySelectionDeviceHandler,
};
use smithay_client_toolkit::primary_selection::selection::{
    PrimarySelectionSource, PrimarySelectionSourceHandler,
};
use wayland_client::globals::GlobalList;
use wayland_client::protocol::wl_data_device::WlDataDevice;
use wayland_client::protocol::wl_data_source::WlDataSource;
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::{Connection, QueueHandle};
use wayland_protocols::wp::primary_selection::zv1::client::zwp_primary_selection_device_v1::ZwpPrimarySelectionDeviceV1;
use wayland_protocols::wp::primary_selection::zv1::client::zwp_primary_selection_source_v1::ZwpPrimarySelectionSourceV1;

use jfn_platform_abi::{OnText, PlatformError};

use crate::client::ClientState;
use crate::overlays::{InitError, advertised};

#[derive(Debug, thiserror::Error)]
pub enum SelectionError {
    #[error("the compositor advertises no manager for the {0:?} selection")]
    NoManager(Kind),
    #[error("clipboard receive: {0}")]
    Receive(#[from] DataOfferError),
    #[error("pipe: {0}")]
    Pipe(#[from] std::io::Error),
    #[error("the selection offered as text is not UTF-8: {0}")]
    NotUtf8(#[from] std::str::Utf8Error),
    #[error("the input thread no longer serves selections")]
    Closed,
}

/// The mime types the source offers, in the order a read prefers them.
const TEXT_MIMES: [&str; 5] = [
    "text/plain;charset=utf-8",
    "text/plain",
    "UTF8_STRING",
    "STRING",
    "TEXT",
];

/// The globals whose presence means another client can read this seat's
/// selections without holding focus.
const DATA_CONTROL_GLOBALS: [&str; 2] = [
    "zwlr_data_control_manager_v1",
    "ext_data_control_manager_v1",
];

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum Kind {
    Clipboard,
    Primary,
}

enum Job {
    Read { kind: Kind, on_done: OnText },
    Write { kind: Kind, text: String },
}

/// The seat's `wl_data_device` and, where the compositor advertises the
/// manager, its `zwp_primary_selection_device_v1`.
pub struct Selections {
    jobs: Mutex<VecDeque<Job>>,
    /// Holds one permit while jobs wait, so a wake sent before the input
    /// thread's loop is listening is not lost.
    wake: Notify,
    primary_available: AtomicBool,
    data_control: AtomicBool,
    closed: AtomicBool,
}

impl Selections {
    pub(crate) fn new() -> Self {
        Self {
            jobs: Mutex::new(VecDeque::new()),
            wake: Notify::new(),
            primary_available: AtomicBool::new(false),
            data_control: AtomicBool::new(false),
            closed: AtomicBool::new(false),
        }
    }

    /// Resolves once jobs have been queued. Awaited by the input thread,
    /// which serves the queue from its loop.
    pub(crate) async fn woken(&self) {
        self.wake.notified().await;
    }

    /// Queued to the input thread; `on_done` fires there, with `None` for a
    /// selection that holds no text.
    pub(crate) fn read_text_async(
        &self,
        kind: Kind,
        on_done: OnText,
    ) -> Result<(), SelectionError> {
        self.queue(Job::Read { kind, on_done })
    }

    /// Queued to the input thread, which offers
    /// `text/plain;charset=utf-8`, `text/plain`, `UTF8_STRING`, `STRING` and
    /// `TEXT`, citing the seat's last input serial.
    pub(crate) fn write_text(&self, kind: Kind, text: &str) -> Result<(), SelectionError> {
        self.queue(Job::Write {
            kind,
            text: text.to_owned(),
        })
    }

    /// Whether the compositor advertised
    /// `zwp_primary_selection_device_manager_v1`.
    pub(crate) fn primary_available(&self) -> bool {
        self.primary_available.load(Ordering::Acquire)
    }

    /// Whether the compositor advertised `wlr-data-control-unstable-v1` or
    /// `ext-data-control-v1`, read off the app's own registry.
    pub(crate) fn data_control_advertised(&self) -> bool {
        self.data_control.load(Ordering::Acquire)
    }

    /// Resolves every queued read with no text.
    pub(crate) fn cleanup(&self) {
        self.closed.store(true, Ordering::Release);
        let jobs: Vec<Job> = self.jobs.lock().drain(..).collect();
        for job in jobs {
            if let Job::Read { on_done, .. } = job {
                on_done(None);
            }
        }
    }

    fn queue(&self, job: Job) -> Result<(), SelectionError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(SelectionError::Closed);
        }
        self.jobs.lock().push_back(job);
        self.wake.notify_one();
        Ok(())
    }

    fn take_jobs(&self) -> Vec<Job> {
        self.jobs.lock().drain(..).collect()
    }

    fn note_globals(&self, globals: &GlobalList) {
        let data_control = globals.contents().with_list(|list| {
            list.iter()
                .any(|global| DATA_CONTROL_GLOBALS.contains(&global.interface.as_str()))
        });
        self.data_control.store(data_control, Ordering::Release);
    }
}

/// The input thread's half: the devices, the sources this client owns, and the
/// reads still draining their pipes.
pub struct SelectionState {
    manager: Option<DataDeviceManagerState>,
    device: Option<DataDevice>,
    primary_manager: Option<PrimarySelectionManagerState>,
    primary_device: Option<PrimarySelectionDevice>,
    clipboard_source: Option<CopyPasteSource>,
    clipboard_text: String,
    primary_source: Option<PrimarySelectionSource>,
    primary_text: String,
    reads: Vec<Read_>,
    next_read: u64,
    writes: Vec<Write_>,
    next_write: u64,
}

struct Read_ {
    token: u64,
    pipe: AsyncFd<OwnedFd>,
    on_done: Option<OnText>,
    buffer: Vec<u8>,
}

/// One selection value still draining into a requestor's pipe.
struct Write_ {
    token: u64,
    pipe: AsyncFd<OwnedFd>,
    data: Vec<u8>,
    written: usize,
}

/// The pipe the input thread's loop found ready, by its token.
#[derive(Clone, Copy)]
pub enum PipeReady {
    Read(u64),
    Write(u64),
}

impl SelectionState {
    /// Binds both managers on the registry the input thread already opened and
    /// gets this seat's devices.
    pub(crate) fn bind(
        selections: &'static Selections,
        globals: &GlobalList,
        qh: &QueueHandle<ClientState>,
        seat: Option<&WlSeat>,
    ) -> Result<Self, InitError> {
        selections.note_globals(globals);
        let manager = advertised(
            DataDeviceManagerState::bind(globals, qh),
            "wl_data_device_manager",
        )?;
        let device = seat.and_then(|seat| manager.as_ref().map(|m| m.get_data_device(qh, seat)));
        let primary_manager = advertised(
            PrimarySelectionManagerState::bind(globals, qh),
            "zwp_primary_selection_device_manager_v1",
        )?;
        selections
            .primary_available
            .store(primary_manager.is_some(), Ordering::Release);
        let primary_device = seat.and_then(|seat| {
            primary_manager
                .as_ref()
                .map(|m| m.get_selection_device(qh, seat))
        });
        Ok(Self {
            manager,
            device,
            primary_manager,
            primary_device,
            clipboard_source: None,
            clipboard_text: String::new(),
            primary_source: None,
            primary_text: String::new(),
            reads: Vec::new(),
            next_read: 0,
            writes: Vec::new(),
            next_write: 0,
        })
    }

    pub(crate) fn attach_seat(&mut self, qh: &QueueHandle<ClientState>, seat: &WlSeat) {
        if self.device.is_none()
            && let Some(manager) = self.manager.as_ref()
        {
            self.device = Some(manager.get_data_device(qh, seat));
        }
        if self.primary_device.is_none()
            && let Some(manager) = self.primary_manager.as_ref()
        {
            self.primary_device = Some(manager.get_selection_device(qh, seat));
        }
    }

    fn offered(&self, source: &WlDataSource) -> Option<&str> {
        let owned = self.clipboard_source.as_ref()?;
        (owned.inner() == source).then_some(self.clipboard_text.as_str())
    }

    fn primary_offered(&self, source: &ZwpPrimarySelectionSourceV1) -> Option<&str> {
        let owned = self.primary_source.as_ref()?;
        (owned.inner() == source).then_some(self.primary_text.as_str())
    }

    /// Resolves with an open pipe that is ready for I/O; pending while there is
    /// none.
    pub(crate) async fn pipe_ready(&self) -> PipeReady {
        std::future::poll_fn(|cx| {
            for read in &self.reads {
                if read.pipe.poll_read_ready(cx).is_ready() {
                    return Poll::Ready(PipeReady::Read(read.token));
                }
            }
            for write in &self.writes {
                if write.pipe.poll_write_ready(cx).is_ready() {
                    return Poll::Ready(PipeReady::Write(write.token));
                }
            }
            Poll::Pending
        })
        .await
    }
}

impl ClientState {
    /// Serves the pipe [`SelectionState::pipe_ready`] reported. Runs on the
    /// input thread.
    pub(crate) fn serve_pipe(&mut self, ready: PipeReady) -> Result<(), SelectionError> {
        match ready {
            PipeReady::Read(token) => self.read_ready(token),
            PipeReady::Write(token) => self.write_ready(token),
        }
    }

    /// Serves every job the other threads queued. Runs on the input thread.
    pub(crate) fn serve_selections(
        &mut self,
        qh: &QueueHandle<Self>,
    ) -> Result<(), SelectionError> {
        for job in self.rt.selections().take_jobs() {
            match job {
                Job::Read { kind, on_done } => self.start_read(kind, on_done)?,
                Job::Write { kind, text } => self.take_selection(qh, kind, &text)?,
            }
        }
        Ok(())
    }

    fn take_selection(
        &mut self,
        qh: &QueueHandle<Self>,
        kind: Kind,
        text: &str,
    ) -> Result<(), SelectionError> {
        let serial = self.rt.client().last_input_serial();
        match kind {
            Kind::Clipboard => {
                let (Some(manager), Some(device)) = (
                    self.selection.manager.as_ref(),
                    self.selection.device.as_ref(),
                ) else {
                    return Err(SelectionError::NoManager(kind));
                };
                let source = manager.create_copy_paste_source(qh, TEXT_MIMES);
                source.set_selection(device, serial);
                text.clone_into(&mut self.selection.clipboard_text);
                self.selection.clipboard_source = Some(source);
            }
            Kind::Primary => {
                let (Some(manager), Some(device)) = (
                    self.selection.primary_manager.as_ref(),
                    self.selection.primary_device.as_ref(),
                ) else {
                    return Err(SelectionError::NoManager(kind));
                };
                let source = manager.create_selection_source(qh, TEXT_MIMES);
                source.set_selection(device, serial);
                text.clone_into(&mut self.selection.primary_text);
                self.selection.primary_source = Some(source);
            }
        }
        Ok(())
    }

    fn start_read(&mut self, kind: Kind, on_done: OnText) -> Result<(), SelectionError> {
        let pipe = match kind {
            Kind::Clipboard => self
                .selection
                .device
                .as_ref()
                .and_then(|device| device.data().selection_offer())
                .and_then(|offer| {
                    let mime = offer.with_mime_types(preferred_mime)?;
                    Some(offer.receive(mime))
                })
                .transpose()?
                .map(OwnedFd::from),
            Kind::Primary => self
                .selection
                .primary_device
                .as_ref()
                .and_then(|device| device.data().selection_offer())
                .and_then(|offer| {
                    let mime = offer.with_mime_types(preferred_mime)?;
                    Some(offer.receive(mime))
                })
                .transpose()?
                .map(OwnedFd::from),
        };
        let Some(fd) = pipe else {
            on_done(None);
            return Ok(());
        };
        fcntl(&fd, FcntlArg::F_SETFL(OFlag::O_NONBLOCK)).map_err(std::io::Error::from)?;
        // SAFETY: the registration owns the pipe's read end, so the fd stays
        // open, and the same one, until the registration drops.
        let pipe = unsafe { AsyncFd::register_with_interest(fd, Interest::READABLE) }
            .map_err(std::io::Error::from)?;
        let token = self.selection.next_read;
        self.selection.next_read += 1;
        self.selection.reads.push(Read_ {
            token,
            pipe,
            on_done: Some(on_done),
            buffer: Vec::new(),
        });
        Ok(())
    }

    /// Reads what the pipe holds. The read resolves once the offering client
    /// closed its end; a pipe merely drained stays open, its readiness cleared
    /// until more arrives.
    fn read_ready(&mut self, token: u64) -> Result<(), SelectionError> {
        let Some(index) = self
            .selection
            .reads
            .iter()
            .position(|read| read.token == token)
        else {
            return Ok(());
        };
        let read = &mut self.selection.reads[index];
        let mut chunk = [0u8; 4096];
        let mut file = std::mem::ManuallyDrop::new(unsafe {
            std::fs::File::from_raw_fd(read.pipe.get_ref().as_raw_fd())
        });
        let done = loop {
            match read
                .pipe
                .try_io(Interest::READABLE, |_| file.read(&mut chunk))
            {
                Ok(0) => break true,
                Ok(n) => read.buffer.extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == ErrorKind::WouldBlock => break false,
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => return Err(e.into()),
            }
        };
        if done {
            return resolve(self.selection.reads.remove(index));
        }
        Ok(())
    }

    fn serve_text(&mut self, text: &str, pipe: WritePipe) -> Result<(), SelectionError> {
        let fd = OwnedFd::from(pipe);
        fcntl(&fd, FcntlArg::F_SETFL(OFlag::O_NONBLOCK)).map_err(std::io::Error::from)?;
        // SAFETY: the registration owns the pipe's write end, so the fd stays
        // open until the registration drops.
        let pipe = unsafe { AsyncFd::register_with_interest(fd, Interest::WRITABLE) }
            .map_err(std::io::Error::from)?;
        let token = self.selection.next_write;
        self.selection.next_write += 1;
        self.selection.writes.push(Write_ {
            token,
            pipe,
            data: text.as_bytes().to_vec(),
            written: 0,
        });
        Ok(())
    }

    /// Writes what the pipe will take. The pipe goes away once the value is
    /// delivered or the requestor is gone. Closing it is how the requestor reads
    /// the end of the value.
    fn write_ready(&mut self, token: u64) -> Result<(), SelectionError> {
        let Some(index) = self
            .selection
            .writes
            .iter()
            .position(|write| write.token == token)
        else {
            return Ok(());
        };
        let write = &mut self.selection.writes[index];
        let mut file = std::mem::ManuallyDrop::new(unsafe {
            std::fs::File::from_raw_fd(write.pipe.get_ref().as_raw_fd())
        });
        let done = loop {
            let Some(rest) = write.data.get(write.written..).filter(|r| !r.is_empty()) else {
                break true;
            };
            match write.pipe.try_io(Interest::WRITABLE, |_| file.write(rest)) {
                Ok(0) => return Err(std::io::Error::from(ErrorKind::WriteZero).into()),
                Ok(n) => write.written += n,
                Err(e) if e.kind() == ErrorKind::WouldBlock => break false,
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) if e.kind() == ErrorKind::BrokenPipe => break true,
                Err(e) => return Err(e.into()),
            }
        };
        if done {
            drop(self.selection.writes.remove(index));
        }
        Ok(())
    }

    /// Resolves every read still draining a pipe, for a thread that is
    /// stopping.
    pub(crate) fn drain_selection_reads(&mut self) {
        for read in self.selection.reads.drain(..) {
            if let Some(on_done) = read.on_done {
                on_done(None);
            }
        }
    }
}

fn resolve(mut read: Read_) -> Result<(), SelectionError> {
    let Some(on_done) = read.on_done.take() else {
        return Ok(());
    };
    match std::str::from_utf8(&read.buffer) {
        Ok("") => on_done(None),
        Ok(text) => on_done(Some(text)),
        Err(e) => {
            on_done(None);
            return Err(e.into());
        }
    }
    Ok(())
}

/// The first offered mime type this client understands, in preference order.
fn preferred_mime(offered: &[String]) -> Option<String> {
    TEXT_MIMES
        .into_iter()
        .find(|mime| offered.iter().any(|o| o == mime))
        .map(str::to_owned)
}

impl DataDeviceHandler for ClientState {
    fn enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlDataDevice,
        _: f64,
        _: f64,
        _: &WlSurface,
    ) {
    }

    fn leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataDevice) {}

    fn motion(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataDevice, _: f64, _: f64) {}

    fn selection(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataDevice) {}

    fn drop_performed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataDevice) {}
}

impl DataOfferHandler for ClientState {
    fn source_actions(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &mut DragOffer,
        _: wayland_client::protocol::wl_data_device_manager::DndAction,
    ) {
    }

    fn selected_action(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &mut DragOffer,
        _: wayland_client::protocol::wl_data_device_manager::DndAction,
    ) {
    }
}

impl DataSourceHandler for ClientState {
    fn accept_mime(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlDataSource,
        _: Option<String>,
    ) {
    }

    fn send_request(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        source: &WlDataSource,
        _: String,
        fd: WritePipe,
    ) {
        let Some(text) = self.selection.offered(source).map(str::to_owned) else {
            return;
        };
        if let Err(e) = self.serve_text(&text, fd) {
            tracing::error!("clipboard: {e}");
        }
    }

    fn cancelled(&mut self, _: &Connection, _: &QueueHandle<Self>, source: &WlDataSource) {
        if self.selection.offered(source).is_some() {
            self.selection.clipboard_source = None;
            self.selection.clipboard_text.clear();
        }
    }

    fn dnd_dropped(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataSource) {}

    fn dnd_finished(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataSource) {}

    fn action(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlDataSource,
        _: wayland_client::protocol::wl_data_device_manager::DndAction,
    ) {
    }
}

impl PrimarySelectionDeviceHandler for ClientState {
    fn selection(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &ZwpPrimarySelectionDeviceV1,
    ) {
    }
}

impl PrimarySelectionSourceHandler for ClientState {
    fn send_request(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        source: &ZwpPrimarySelectionSourceV1,
        _: String,
        pipe: WritePipe,
    ) {
        let Some(text) = self.selection.primary_offered(source).map(str::to_owned) else {
            return;
        };
        if let Err(e) = self.serve_text(&text, pipe) {
            tracing::error!("clipboard: {e}");
        }
    }

    fn cancelled(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        source: &ZwpPrimarySelectionSourceV1,
    ) {
        if self.selection.primary_offered(source).is_some() {
            self.selection.primary_source = None;
            self.selection.primary_text.clear();
        }
    }
}

/// The primary selection the platform hands out, `Some` only where the
/// manager is advertised.
pub struct WlPrimary {
    pub(crate) rt: &'static crate::runtime::WlRuntime,
}

impl jfn_platform_abi::PrimarySelection for WlPrimary {
    fn read_text_async(&self, on_done: OnText) -> Result<(), PlatformError> {
        self.rt
            .selections()
            .read_text_async(Kind::Primary, on_done)
            .map_err(|e| PlatformError::new("primary selection read", e))
    }

    fn write_text(&self, text: &str) -> Result<(), PlatformError> {
        self.rt
            .selections()
            .write_text(Kind::Primary, text)
            .map_err(|e| PlatformError::new("primary selection write", e))
    }
}

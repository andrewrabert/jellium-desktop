//! Clipboard and primary selection protocol state on `wl-client`, with pipe
//! data transfer offloaded to the shared tokio runtime.

use std::io::ErrorKind;
use std::os::fd::OwnedFd;
use std::sync::atomic::{AtomicBool, Ordering};

use nix::fcntl::{FcntlArg, OFlag, fcntl};
use parking_lot::Mutex;
use smithay_client_toolkit::data_device_manager::data_device::{DataDevice, DataDeviceHandler};
use smithay_client_toolkit::data_device_manager::data_offer::{
    DataOfferError, DataOfferHandler, DragOffer,
};
use smithay_client_toolkit::data_device_manager::data_source::{
    CopyPasteSource, DataSourceHandler,
};
use smithay_client_toolkit::data_device_manager::{DataDeviceManagerState, WritePipe};
use smithay_client_toolkit::primary_selection::PrimarySelectionManagerState;
use smithay_client_toolkit::primary_selection::device::{
    PrimarySelectionDevice, PrimarySelectionDeviceHandler,
};
use smithay_client_toolkit::primary_selection::selection::{
    PrimarySelectionSource, PrimarySelectionSourceHandler,
};
use tokio::net::unix::pipe;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use wayland_client::globals::GlobalList;
use wayland_client::protocol::wl_data_device::WlDataDevice;
use wayland_client::protocol::wl_data_source::WlDataSource;
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::{Connection, QueueHandle};
use wayland_protocols::wp::primary_selection::zv1::client::zwp_primary_selection_device_v1::ZwpPrimarySelectionDeviceV1;
use wayland_protocols::wp::primary_selection::zv1::client::zwp_primary_selection_source_v1::ZwpPrimarySelectionSourceV1;

use jfn_platform_abi::PlatformError;

use crate::client::ClientState;
use crate::overlays::{InitError, advertised};
use crate::runtime::WlRuntime;

#[derive(Debug, thiserror::Error)]
pub enum SelectionError {
    #[error("the compositor advertises no manager for the {0:?} selection")]
    NoManager(Kind),
    #[error("clipboard receive: {0}")]
    Receive(#[from] DataOfferError),
    #[error("pipe: {0}")]
    Pipe(#[from] std::io::Error),
    #[error("the Wayland client no longer serves selections")]
    Closed,
}

const TEXT_MIMES: [&str; 5] = [
    "text/plain;charset=utf-8",
    "text/plain",
    "UTF8_STRING",
    "STRING",
    "TEXT",
];

const DATA_CONTROL_GLOBALS: [&str; 2] = [
    "zwlr_data_control_manager_v1",
    "ext_data_control_manager_v1",
];

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum Kind {
    Clipboard,
    Primary,
}

pub enum SelectionCommand {
    Read {
        kind: Kind,
        reply: oneshot::Sender<Option<String>>,
    },
    Write {
        kind: Kind,
        text: String,
    },
}

/// Cross-thread selection capability flags and active pipe-transfer tasks.
pub struct Selections {
    primary_available: AtomicBool,
    data_control: AtomicBool,
    closed: AtomicBool,
    tasks: Mutex<Vec<JoinHandle<()>>>,
}

impl Selections {
    pub(crate) const fn new() -> Self {
        Self {
            primary_available: AtomicBool::new(false),
            data_control: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            tasks: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn read_text_async(
        &self,
        rt: &WlRuntime,
        kind: Kind,
    ) -> Result<oneshot::Receiver<Option<String>>, SelectionError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(SelectionError::Closed);
        }
        let (reply, rx) = oneshot::channel();
        rt.client()
            .send_selection(SelectionCommand::Read { kind, reply })
            .map_err(|()| SelectionError::Closed)?;
        Ok(rx)
    }

    pub(crate) fn write_text(
        &self,
        rt: &WlRuntime,
        kind: Kind,
        text: &str,
    ) -> Result<(), SelectionError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(SelectionError::Closed);
        }
        rt.client()
            .send_selection(SelectionCommand::Write {
                kind,
                text: text.to_owned(),
            })
            .map_err(|()| SelectionError::Closed)
    }

    pub(crate) fn primary_available(&self) -> bool {
        self.primary_available.load(Ordering::Acquire)
    }

    pub(crate) fn data_control_advertised(&self) -> bool {
        self.data_control.load(Ordering::Acquire)
    }

    /// Aborts any in-flight pipe tasks (dropping their reply senders so
    /// waiters resolve immediately) and rejects further requests.
    pub(crate) fn cleanup(&self) {
        self.closed.store(true, Ordering::Release);
        let tasks: Vec<JoinHandle<()>> = self.tasks.lock().drain(..).collect();
        for task in tasks {
            task.abort();
        }
    }

    fn track(&self, task: JoinHandle<()>) {
        if self.closed.load(Ordering::Acquire) {
            task.abort();
            return;
        }
        let mut tasks = self.tasks.lock();
        tasks.retain(|t| !t.is_finished());
        tasks.push(task);
    }

    fn note_globals(&self, globals: &GlobalList) {
        let data_control = globals.contents().with_list(|list| {
            list.iter()
                .any(|global| DATA_CONTROL_GLOBALS.contains(&global.interface.as_str()))
        });
        self.data_control.store(data_control, Ordering::Release);
    }
}

/// Wayland selection protocol objects owned by `wl-client`.
pub struct SelectionState {
    manager: Option<DataDeviceManagerState>,
    device: Option<DataDevice>,
    primary_manager: Option<PrimarySelectionManagerState>,
    primary_device: Option<PrimarySelectionDevice>,
    clipboard_source: Option<CopyPasteSource>,
    clipboard_text: String,
    primary_source: Option<PrimarySelectionSource>,
    primary_text: String,
}

impl SelectionState {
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
}

impl ClientState {
    pub(crate) fn apply_selection_command(
        &mut self,
        cmd: SelectionCommand,
    ) -> Result<(), SelectionError> {
        match cmd {
            SelectionCommand::Read { kind, reply } => self.start_read(kind, reply),
            SelectionCommand::Write { kind, text } => self.take_selection(kind, &text),
        }
    }

    fn take_selection(&mut self, kind: Kind, text: &str) -> Result<(), SelectionError> {
        let serial = self.rt.client().last_input_serial();
        let qh = &self.qh;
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

    fn start_read(
        &self,
        kind: Kind,
        reply: oneshot::Sender<Option<String>>,
    ) -> Result<(), SelectionError> {
        let fd = match kind {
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
        let Some(fd) = fd else {
            let _ = reply.send(None);
            return Ok(());
        };
        set_nonblocking(&fd)?;
        let task = self.rt.tokio().spawn(drain_read_pipe(fd, reply));
        self.rt.selections().track(task);
        Ok(())
    }

    fn serve_text(&self, text: &str, pipe: WritePipe) -> Result<(), SelectionError> {
        let fd = OwnedFd::from(pipe);
        set_nonblocking(&fd)?;
        let data = text.as_bytes().to_vec();
        let task = self.rt.tokio().spawn(drain_write_pipe(fd, data));
        self.rt.selections().track(task);
        Ok(())
    }
}

fn set_nonblocking(fd: &OwnedFd) -> Result<(), SelectionError> {
    fcntl(fd, FcntlArg::F_SETFL(OFlag::O_NONBLOCK))
        .map(|_| ())
        .map_err(|e| SelectionError::Pipe(std::io::Error::from(e)))
}

async fn drain_read_pipe(fd: OwnedFd, reply: oneshot::Sender<Option<String>>) {
    let reader = match pipe::Receiver::from_owned_fd(fd) {
        Ok(reader) => reader,
        Err(e) => {
            tracing::error!("clipboard read pipe: {e}");
            return;
        }
    };
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        if let Err(e) = reader.readable().await {
            tracing::error!("clipboard read: {e}");
            return;
        }
        match reader.try_read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => buffer.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::Interrupted => {}
            Err(e) => {
                tracing::error!("clipboard read: {e}");
                return;
            }
        }
    }
    match String::from_utf8(buffer) {
        Ok(text) => {
            let _ = reply.send((!text.is_empty()).then_some(text));
        }
        Err(e) => tracing::error!("clipboard UTF-8: {e}"),
    }
}

async fn drain_write_pipe(fd: OwnedFd, data: Vec<u8>) {
    let writer = match pipe::Sender::from_owned_fd(fd) {
        Ok(writer) => writer,
        Err(e) => {
            tracing::error!("clipboard write pipe: {e}");
            return;
        }
    };
    let mut written = 0;
    while written < data.len() {
        if let Err(e) = writer.writable().await {
            if e.kind() != ErrorKind::BrokenPipe {
                tracing::error!("clipboard write: {e}");
            }
            return;
        }
        match writer.try_write(&data[written..]) {
            Ok(0) => {
                tracing::error!("clipboard write: write zero");
                return;
            }
            Ok(n) => written += n,
            Err(e) if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::Interrupted => {}
            Err(e) if e.kind() == ErrorKind::BrokenPipe => return,
            Err(e) => {
                tracing::error!("clipboard write: {e}");
                return;
            }
        }
    }
}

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

pub struct WlPrimary {
    pub(crate) rt: &'static WlRuntime,
}

impl jfn_platform_abi::PrimarySelection for WlPrimary {
    fn read_text_async(&self) -> Result<oneshot::Receiver<Option<String>>, PlatformError> {
        self.rt
            .selections()
            .read_text_async(self.rt, Kind::Primary)
            .map_err(|e| PlatformError::new("primary selection read", e))
    }

    fn write_text(&self, text: &str) -> Result<(), PlatformError> {
        self.rt
            .selections()
            .write_text(self.rt, Kind::Primary, text)
            .map_err(|e| PlatformError::new("primary selection write", e))
    }
}

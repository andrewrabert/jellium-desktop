//! The `CLIPBOARD` and `PRIMARY` selections this client owns and serves.
//!
//! Both run on the input thread's connection, from a dedicated `InputOnly`
//! window: the selection events an owner receives are delivered without an
//! event mask, and the input thread is the only one polling that connection.

use std::sync::Arc;

use parking_lot::Mutex;
use xcb::{Xid, XidNew, x};

use jfn_platform_abi::{OnText, PlatformError};

use crate::x11_state::{Atoms, HostServices};

#[derive(Debug, thiserror::Error)]
pub enum SelectionError {
    #[error("the host screen is gone")]
    ScreenMissing,
    #[error("the selections are not installed yet")]
    NotInstalled,
    #[error("the server did not honour the selection owner")]
    OwnerRefused,
    #[error("selection request: {0:?}")]
    Request(#[from] xcb::Error),
    #[error("selection request: {0:?}")]
    Refused(#[from] xcb::ProtocolError),
    #[error("selection connection: {0:?}")]
    Connection(#[from] xcb::ConnError),
    #[error("{0} bytes of selected text exceed the server's maximum request")]
    TooLarge(usize),
    #[error("the selection is only offered incrementally")]
    Incremental,
    #[error("the selected text is not UTF-8: {0}")]
    NotUtf8(#[from] std::string::FromUtf8Error),
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum Kind {
    Clipboard,
    Primary,
}

impl Kind {
    fn atom(self, atoms: &Atoms) -> x::Atom {
        let raw = match self {
            Self::Clipboard => atoms.clipboard,
            Self::Primary => atoms.primary,
        };
        x::Atom::new(raw)
    }

    const fn slot(self) -> usize {
        match self {
            Self::Clipboard => 0,
            Self::Primary => 1,
        }
    }
}

struct Pending {
    on_done: OnText,
}

/// The `CLIPBOARD` and `PRIMARY` selections this client owns and serves.
pub struct Selections {
    conn: Arc<xcb::Connection>,
    owner: x::Window,
    atoms: Atoms,
    /// The text this client offers for each selection, indexed by
    /// [`Kind::slot`]; `None` once another client took the selection.
    stored: Mutex<[Option<String>; 2]>,
    pending: Mutex<Option<Pending>>,
}

impl Selections {
    /// Creates the selection-owner window on `conn`.
    pub(crate) fn new(
        conn: &Arc<xcb::Connection>,
        host: &HostServices,
    ) -> Result<Self, SelectionError> {
        let setup = conn.get_setup();
        let screen = setup
            .roots()
            .nth(host.screen.into())
            .ok_or(SelectionError::ScreenMissing)?;
        let owner: x::Window = conn.generate_id();
        let cookie = conn.send_request_checked(&x::CreateWindow {
            depth: x::COPY_FROM_PARENT as u8,
            wid: owner,
            parent: screen.root(),
            x: 0,
            y: 0,
            width: 1,
            height: 1,
            border_width: 0,
            class: x::WindowClass::InputOnly,
            visual: x::COPY_FROM_PARENT,
            value_list: &[],
        });
        conn.check_request(cookie)?;
        Ok(Self {
            conn: Arc::clone(conn),
            owner,
            atoms: host.atoms,
            stored: Mutex::new([None, None]),
            pending: Mutex::new(None),
        })
    }

    /// Stores `text` and takes the selection.
    ///
    /// A `SetSelectionOwner` the server did not honour leaves the previous
    /// owner and the previous contents.
    pub(crate) fn write_text(&self, kind: Kind, text: &str) -> Result<(), SelectionError> {
        let selection = kind.atom(&self.atoms);
        self.conn.send_request(&x::SetSelectionOwner {
            owner: self.owner,
            selection,
            time: x::CURRENT_TIME,
        });
        let cookie = self.conn.send_request(&x::GetSelectionOwner { selection });
        if self.conn.wait_for_reply(cookie)?.owner() != self.owner {
            return Err(SelectionError::OwnerRefused);
        }
        self.stored.lock()[kind.slot()] = Some(text.to_owned());
        Ok(())
    }

    /// Converts the selection to `UTF8_STRING`.
    ///
    /// `on_done` fires with `None` for an unowned selection and a refused
    /// conversion.
    /// A second read supersedes the first, resolving it with `None`.
    pub(crate) fn read_text_async(
        &self,
        kind: Kind,
        on_done: OnText,
    ) -> Result<(), SelectionError> {
        let selection = kind.atom(&self.atoms);
        let cookie = self.conn.send_request(&x::GetSelectionOwner { selection });
        if self.conn.wait_for_reply(cookie)?.owner() == x::Window::none() {
            on_done(None);
            return Ok(());
        }
        let superseded = self.pending.lock().replace(Pending { on_done });
        if let Some(superseded) = superseded {
            (superseded.on_done)(None);
        }
        self.conn.send_request(&x::ConvertSelection {
            requestor: self.owner,
            selection,
            target: x::Atom::new(self.atoms.utf8_string),
            property: x::Atom::new(self.atoms.jfn_selection),
            time: x::CURRENT_TIME,
        });
        self.conn.flush()?;
        Ok(())
    }

    /// Answers `TARGETS`, `TIMESTAMP`, `UTF8_STRING`, `STRING`, `TEXT` and
    /// `text/plain;charset=utf-8`.
    ///
    /// A request naming any other target is refused with a `SelectionNotify`
    /// naming no property.
    pub(crate) fn on_selection_request(
        &self,
        ev: &x::SelectionRequestEvent,
    ) -> Result<(), SelectionError> {
        let property = self.answer(ev)?.unwrap_or(x::ATOM_NONE);
        self.conn.send_request(&x::SendEvent {
            propagate: false,
            destination: x::SendEventDest::Window(ev.requestor()),
            event_mask: x::EventMask::empty(),
            event: &x::SelectionNotifyEvent::new(
                ev.time(),
                ev.requestor(),
                ev.selection(),
                ev.target(),
                property,
            ),
        });
        self.conn.flush()?;
        Ok(())
    }

    /// The property the answer was written into, or `None` for a refusal.
    fn answer(&self, ev: &x::SelectionRequestEvent) -> Result<Option<x::Atom>, SelectionError> {
        let property = if ev.property() == x::ATOM_NONE {
            ev.target()
        } else {
            ev.property()
        };
        let Some(kind) = self.kind_of(ev.selection()) else {
            return Ok(None);
        };
        let Some(text) = self.stored.lock()[kind.slot()].clone() else {
            return Ok(None);
        };
        let target = ev.target();
        if target == x::Atom::new(self.atoms.targets) {
            let targets: [u32; 6] = [
                self.atoms.targets,
                self.atoms.timestamp,
                self.atoms.utf8_string,
                x::ATOM_STRING.resource_id(),
                self.atoms.text,
                self.atoms.text_plain_utf8,
            ];
            return self.put(ev.requestor(), property, x::ATOM_ATOM, 32, &targets);
        }
        if target == x::Atom::new(self.atoms.timestamp) {
            return self.put(
                ev.requestor(),
                property,
                x::ATOM_INTEGER,
                32,
                &[x::CURRENT_TIME],
            );
        }
        let text_targets = [
            self.atoms.utf8_string,
            x::ATOM_STRING.resource_id(),
            self.atoms.text,
            self.atoms.text_plain_utf8,
        ];
        if !text_targets.contains(&target.resource_id()) {
            return Ok(None);
        }
        self.put(ev.requestor(), property, target, 8, text.as_bytes())
    }

    fn put<T: x::PropEl>(
        &self,
        window: x::Window,
        property: x::Atom,
        type_: x::Atom,
        format: u8,
        data: &[T],
    ) -> Result<Option<x::Atom>, SelectionError> {
        let units = data.len() * (format as usize / 8);
        // The request header costs a handful of words; the whole value must
        // still fit inside one request.
        if units / 4 + 8 > self.conn.get_maximum_request_length() as usize {
            return Err(SelectionError::TooLarge(units));
        }
        let cookie = self.conn.send_request_checked(&x::ChangeProperty {
            mode: x::PropMode::Replace,
            window,
            property,
            r#type: type_,
            data,
        });
        match self.conn.check_request(cookie) {
            Ok(()) => Ok(Some(property)),
            Err(xcb::ProtocolError::X(x::Error::Window(_), _)) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    pub(crate) fn on_selection_notify(
        &self,
        ev: &x::SelectionNotifyEvent,
    ) -> Result<(), SelectionError> {
        let Some(pending) = self.pending.lock().take() else {
            return Ok(());
        };
        let text = if ev.property() == x::ATOM_NONE {
            None
        } else {
            self.take_property(ev.property())?
        };
        (pending.on_done)(text.as_deref());
        Ok(())
    }

    /// Reads and deletes the property a conversion was delivered into.
    fn take_property(&self, property: x::Atom) -> Result<Option<String>, SelectionError> {
        let cookie = self.conn.send_request(&x::GetProperty {
            delete: true,
            window: self.owner,
            property,
            r#type: x::ATOM_ANY,
            long_offset: 0,
            long_length: u32::MAX / 4,
        });
        let reply = self.conn.wait_for_reply(cookie)?;
        if reply.r#type() == x::Atom::new(self.atoms.incr) {
            return Err(SelectionError::Incremental);
        }
        let text = String::from_utf8(reply.value::<u8>().to_vec())?;
        Ok((!text.is_empty()).then_some(text))
    }

    /// Drops the stored text for the selection another client took.
    pub(crate) fn on_selection_clear(&self, ev: &x::SelectionClearEvent) {
        let Some(kind) = self.kind_of(ev.selection()) else {
            return;
        };
        self.stored.lock()[kind.slot()] = None;
    }

    /// Resolves every pending read with no text.
    pub(crate) fn cleanup(&self) {
        let pending = self.pending.lock().take();
        if let Some(pending) = pending {
            (pending.on_done)(None);
        }
    }

    fn kind_of(&self, selection: x::Atom) -> Option<Kind> {
        let raw = selection.resource_id();
        if raw == self.atoms.clipboard {
            Some(Kind::Clipboard)
        } else if raw == self.atoms.primary {
            Some(Kind::Primary)
        } else {
            None
        }
    }
}

impl jfn_platform_abi::PrimarySelection for Selections {
    fn read_text_async(&self, on_done: OnText) -> Result<(), PlatformError> {
        self.read_text_async(Kind::Primary, on_done)
            .map_err(|e| PlatformError::new("X11 primary selection read", e))
    }

    fn write_text(&self, text: &str) -> Result<(), PlatformError> {
        self.write_text(Kind::Primary, text)
            .map_err(|e| PlatformError::new("X11 primary selection write", e))
    }
}

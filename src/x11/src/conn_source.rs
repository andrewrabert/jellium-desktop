//! tokio readiness over an X connection's socket, shared by x11rb and xcb.

use std::collections::VecDeque;
use std::os::fd::{AsRawFd, RawFd};
use std::sync::Arc;

use tokio::io::unix::AsyncFd;
use x11rb::connection::Connection as _;
use x11rb::errors::ConnectionError;
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

/// An X connection that owns one socket and a userspace event queue.
pub(crate) trait PollConn: 'static {
    type Event;
    type Error: std::error::Error + Send + Sync + 'static;

    fn socket_fd(&self) -> RawFd;

    /// Reads the socket, then yields the next parsed event; never blocks.
    fn next_event(&self) -> Result<Option<Self::Event>, Self::Error>;

    /// A failure of the readiness registration itself, in this connection's
    /// own error type.
    fn readiness_error(error: std::io::Error) -> Self::Error;
}

/// The connection's socket as tokio sees it. It closes nothing: the
/// connection held beside it owns the descriptor.
struct Socket(RawFd);

impl AsRawFd for Socket {
    fn as_raw_fd(&self) -> RawFd {
        self.0
    }
}

/// The event stream of one X connection. Awaited from the loop task of the
/// thread that owns the connection's dispatch.
pub(crate) struct ConnSource<C: PollConn> {
    // Declared before `conn` so the registration is dropped while the socket
    // is still open.
    ready: AsyncFd<Socket>,
    conn: Arc<C>,
    pending: VecDeque<C::Event>,
}

impl<C: PollConn> ConnSource<C> {
    /// Registers the socket with the runtime of the calling task, so this
    /// must run inside the runtime that will await [`ConnSource::next`].
    pub(crate) fn new(conn: Arc<C>) -> std::io::Result<ConnSource<C>> {
        // SAFETY: `conn` is stored beside the registration and declared after
        // it, so the connection's socket stays open, and the same one, until
        // the registration has dropped.
        let ready = unsafe {
            AsyncFd::register_with_interest(Socket(conn.socket_fd()), tokio::io::Interest::READABLE)
        }?;
        Ok(ConnSource {
            ready,
            conn,
            pending: VecDeque::new(),
        })
    }

    /// The next event of the connection. Cancel-safe: an event is removed
    /// from the queue only at the point it is returned.
    ///
    /// Every X round trip drains the socket and parses whatever events it
    /// finds into userspace, so the socket can look idle while events sit
    /// unhandled. Each call therefore asks the connection before it waits on
    /// the socket, and asks again after every wake.
    pub(crate) async fn next(&mut self) -> Result<C::Event, C::Error> {
        loop {
            while let Some(ev) = self.conn.next_event()? {
                self.pending.push_back(ev);
            }
            if let Some(ev) = self.pending.pop_front() {
                return Ok(ev);
            }
            // Cleared before the connection is asked again, so traffic that
            // lands between the two raises readiness anew.
            self.ready
                .readable()
                .await
                .map_err(C::readiness_error)?
                .clear_ready();
        }
    }
}

pub(crate) type X11Source = ConnSource<RustConnection>;

pub(crate) type XcbSource = ConnSource<xcb::Connection>;

#[derive(Debug, thiserror::Error)]
pub(crate) enum X11SourceError {
    #[error("x11 connection error: {0}")]
    Connection(#[source] ConnectionError),
    #[error("x11 socket i/o error: {0}")]
    Io(#[source] std::io::Error),
}

impl PollConn for RustConnection {
    type Event = Event;
    type Error = X11SourceError;

    fn socket_fd(&self) -> RawFd {
        self.stream().as_raw_fd()
    }

    fn next_event(&self) -> Result<Option<Event>, X11SourceError> {
        match self.poll_for_event() {
            Ok(ev) => Ok(ev),
            Err(ConnectionError::IoError(e)) => Err(X11SourceError::Io(e)),
            Err(e) => Err(X11SourceError::Connection(e)),
        }
    }

    fn readiness_error(error: std::io::Error) -> X11SourceError {
        X11SourceError::Io(error)
    }
}

/// `xcb::Error`'s own `Display` names only the category, so the cause is
/// formatted with `Debug` here and carried as `source()`.
#[derive(Debug, thiserror::Error)]
#[error("xcb connection error: {0:?}")]
pub(crate) struct XcbSourceError(#[source] xcb::Error);

impl PollConn for xcb::Connection {
    type Event = xcb::Event;
    type Error = XcbSourceError;

    fn socket_fd(&self) -> RawFd {
        self.as_raw_fd()
    }

    fn next_event(&self) -> Result<Option<xcb::Event>, XcbSourceError> {
        self.poll_for_event().map_err(XcbSourceError)
    }

    fn readiness_error(error: std::io::Error) -> XcbSourceError {
        tracing::error!(target: "x11", "xcb socket readiness: {error}");
        XcbSourceError(xcb::Error::Connection(xcb::ConnError::Connection))
    }
}

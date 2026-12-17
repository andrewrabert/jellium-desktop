//! Logging backend.

mod redact;

use parking_lot::Mutex;
use std::fs::File;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use time::OffsetDateTime;
use time::format_description::FormatItem;
use time::macros::format_description;

use tracing_appender::non_blocking::{NonBlockingBuilder, WorkerGuard};
use tracing_subscriber::{EnvFilter, Registry, filter::LevelFilter, fmt, layer::SubscriberExt};

/// Subsystem a record is attributed to; each maps to one tracing target so
/// filter directives such as `CEF=off` or `mpv=trace` address it by name.
#[derive(Clone, Copy, Eq, PartialEq, Debug)]
pub enum Category {
    Main,
    Mpv,
    Cef,
    Media,
    Platform,
    Js,
    Resource,
}

#[derive(Clone, Copy, Eq, PartialEq, Debug)]
pub enum Level {
    Trace,
    Debug,
    Info,
    Warn,
    Error,
}

impl Level {
    const fn label(self) -> &'static str {
        match self {
            Self::Trace => "TRACE",
            Self::Debug => "DEBUG",
            Self::Info => "INFO",
            Self::Warn => "WARN",
            Self::Error => "ERROR",
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum LogInitError {
    #[error("logging has already started")]
    AlreadyStarted,
    #[error("log filter {filter:?}: {source}")]
    Filter {
        filter: String,
        source: tracing_subscriber::filter::ParseError,
    },
    #[error("log file {}: {source}", .path.display())]
    File { path: PathBuf, source: io::Error },
    #[error("log console: {0}")]
    Console(#[source] io::Error),
    #[error("stderr capture: {0}")]
    StderrCapture(#[source] io::Error),
    #[error(transparent)]
    Subscriber(#[from] tracing::dispatcher::SetGlobalDefaultError),
}

#[derive(Debug, thiserror::Error)]
pub enum LogFailure {
    #[error("log console: {0}")]
    Console(#[source] io::Error),
    #[error("log file: {0}")]
    File(#[source] io::Error),
    #[error("stderr capture: {0}")]
    StderrCapture(#[source] io::Error),
    #[error("stderr capture ended in a panic")]
    StderrCapturePanicked,
    #[error("log timestamp: {0}")]
    Timestamp(#[from] time::Error),
}

// =====================================================================
// Rotating file writer
// =====================================================================

const MAX_FILE_BYTES: u64 = 10 * 1024 * 1024;
const MAX_BACKUPS: usize = 3;

struct RotatingFile {
    path: PathBuf,
    file: File,
    max_bytes: u64,
    max_backups: usize,
    bytes_written: u64,
}

impl RotatingFile {
    fn open(path: PathBuf, max_bytes: u64, max_backups: usize) -> io::Result<Self> {
        // Start each run with a fresh file; prior run's contents shift into
        // the backup chain.
        shift_backups(&path, max_backups)?;
        let file = File::create(&path)?;
        Ok(Self {
            path,
            file,
            max_bytes,
            max_backups,
            bytes_written: 0,
        })
    }

    fn rotate(&mut self) -> io::Result<()> {
        self.file.flush()?;
        shift_backups(&self.path, self.max_backups)?;
        self.file = File::create(&self.path)?;
        self.bytes_written = 0;
        Ok(())
    }
}

fn shift_backups(path: &Path, max_backups: usize) -> io::Result<()> {
    let shifted = |shift: io::Result<()>| match shift {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        shift => shift,
    };
    shifted(std::fs::remove_file(backup_path(path, max_backups)))?;
    for i in (1..max_backups).rev() {
        shifted(std::fs::rename(
            backup_path(path, i),
            backup_path(path, i + 1),
        ))?;
    }
    shifted(std::fs::rename(path, backup_path(path, 1)))
}

fn backup_path(path: &Path, n: usize) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(format!(".{n}"));
    PathBuf::from(name)
}

impl Write for RotatingFile {
    // Rotates before writing when the buffer would cross `max_bytes`, so a
    // record never spans two files.
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.bytes_written.saturating_add(buf.len() as u64) > self.max_bytes {
            self.rotate()?;
        }
        let n = self.file.write(buf)?;
        self.bytes_written += n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

struct LogDestination<W> {
    writer: W,
    failure: fn(io::Error) -> LogFailure,
    failures: UnboundedSender<LogFailure>,
}

impl<W> LogDestination<W> {
    fn reported<T>(&self, result: io::Result<T>) -> io::Result<T> {
        result.map_err(|e| {
            let kind = e.kind();
            if kind != io::ErrorKind::Interrupted
                && let Err(unowned) = self.failures.send((self.failure)(e))
            {
                eprintln!("{}", unowned.0);
                std::process::exit(1);
            }
            kind.into()
        })
    }
}

impl<W: Write> Write for LogDestination<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let written = self.writer.write(buf);
        self.reported(written)
    }
    fn flush(&mut self) -> io::Result<()> {
        let flushed = self.writer.flush();
        self.reported(flushed)
    }
}

// =====================================================================
// Per-OS console writer + stderr capture
// =====================================================================

#[cfg(unix)]
mod imp {
    use super::{Category, Level, LogFailure, emit};
    use nix::errno::Errno;
    use nix::fcntl::{FcntlArg, OFlag, fcntl};
    use nix::unistd::{dup, dup2_stderr, isatty, pipe, read, write};
    use std::io::{self, Write};
    use std::os::fd::OwnedFd;
    use std::thread::{self, JoinHandle};

    use tokio::io::Interest;
    use tokio::io::unix::AsyncFd;
    use tokio::sync::mpsc::UnboundedSender;
    use tokio::sync::oneshot;

    // Holds a dup of the original stderr taken before StderrCapture's
    // dup2 redirect; writing via io::stderr() here would feed each log
    // line back into the capture pipe.
    pub struct StderrWriter {
        fd: OwnedFd,
    }

    impl Write for StderrWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            Ok(write(&self.fd, buf)?)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    pub fn make_console_writer() -> io::Result<(StderrWriter, bool)> {
        let fd = dup(io::stderr())?;
        let is_tty = isatty(&fd)?;
        Ok((StderrWriter { fd }, is_tty))
    }

    pub struct StderrCapture {
        original_fd: Option<OwnedFd>,
        stop: Option<oneshot::Sender<()>>,
        join: Option<JoinHandle<io::Result<()>>>,
    }

    impl StderrCapture {
        /// `None` where stderr is not captured.
        pub(super) fn start(failures: UnboundedSender<LogFailure>) -> io::Result<Option<Self>> {
            let original = dup(io::stderr())?;
            let (pipe_read, pipe_write) = pipe()?;
            // Only the read end is non-blocking.
            fcntl(&pipe_read, FcntlArg::F_SETFL(OFlag::O_NONBLOCK))?;
            // A private runtime, because this thread blocks on log writes. Every
            // fallible step precedes the redirect, so a failure leaves stderr
            // untouched.
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_io()
                .build()?;
            let pipe_read = {
                let _in_rt = rt.enter();
                // SAFETY: the registration owns the pipe's read end, so the fd
                // stays open until the registration drops.
                unsafe { AsyncFd::register_with_interest(pipe_read, Interest::READABLE) }?
            };
            let (stop, stopped) = oneshot::channel();

            dup2_stderr(&pipe_write)?;
            drop(pipe_write);

            let join = thread::spawn(move || {
                rt.block_on(async {
                    let captured = capture_loop(pipe_read, stopped).await;
                    if let Err(e) = &captured {
                        let reported =
                            LogFailure::StderrCapture(io::Error::new(e.kind(), e.to_string()));
                        if failures.send(reported).is_err() {
                            std::process::exit(1);
                        }
                    }
                    captured
                })
            });

            Ok(Some(Self {
                original_fd: Some(original),
                stop: Some(stop),
                join: Some(join),
            }))
        }

        pub(super) fn stop(&mut self) -> Result<(), LogFailure> {
            // Order: restore STDERR FIRST (so any concurrent writer drains to
            // the real fd from now on), THEN wake the capture thread, THEN
            // join.
            let restored = self.original_fd.take().map_or(Ok(()), |original| {
                dup2_stderr(&original).map_err(|e| LogFailure::StderrCapture(e.into()))
            });
            drop(self.stop.take());
            let captured = self.join.take().map_or(Ok(()), |capture| {
                capture
                    .join()
                    .map_err(|_panic| LogFailure::StderrCapturePanicked)?
                    .map_err(LogFailure::StderrCapture)
            });
            restored.and(captured)
        }
    }

    async fn capture_loop(
        pipe_read: AsyncFd<OwnedFd>,
        mut stopped: oneshot::Receiver<()>,
    ) -> io::Result<()> {
        let mut buf = [0u8; 4096];
        let mut partial = Vec::<u8>::new();
        loop {
            let mut ready = tokio::select! {
                biased;
                _ = &mut stopped => return Ok(()),
                ready = pipe_read.readable() => ready?,
            };
            // Drain until the pipe is empty, checking for stop before each
            // further read; the select above checks it before the first.
            loop {
                let n = match read(pipe_read.get_ref(), &mut buf) {
                    Ok(n) => n,
                    Err(Errno::EAGAIN) => {
                        ready.clear_ready();
                        break;
                    }
                    Err(e) => return Err(e.into()),
                };
                if n == 0 {
                    return Ok(());
                }
                partial.extend_from_slice(&buf[..n]);
                while let Some(pos) = partial.iter().position(|&b| b == b'\n') {
                    let line: Vec<u8> = partial.drain(..=pos).take(pos).collect();
                    if !line.is_empty() {
                        let mut msg = String::new();
                        for chunk in line.utf8_chunks() {
                            msg.push_str(chunk.valid());
                            msg.extend(chunk.invalid().escape_ascii().map(char::from));
                        }
                        emit(Category::Cef, Level::Debug, &msg);
                    }
                }
                if !matches!(stopped.try_recv(), Err(oneshot::error::TryRecvError::Empty)) {
                    return Ok(());
                }
            }
        }
    }
}

#[cfg(windows)]
mod imp {
    use std::io::{self, Write};

    use tokio::sync::mpsc::UnboundedSender;
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Console::{
        CONSOLE_MODE, ENABLE_VIRTUAL_TERMINAL_PROCESSING, GetConsoleMode, GetStdHandle,
        STD_ERROR_HANDLE, SetConsoleMode,
    };

    use super::LogFailure;

    fn enable_vt_mode() -> io::Result<()> {
        unsafe {
            let h = GetStdHandle(STD_ERROR_HANDLE);
            let mut mode: CONSOLE_MODE = 0;
            if h == INVALID_HANDLE_VALUE
                || GetConsoleMode(h, &mut mode) == 0
                || SetConsoleMode(h, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING) == 0
            {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }

    pub(super) struct StderrWriter;

    impl Write for StderrWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            io::stderr().write(buf)
        }
        fn flush(&mut self) -> io::Result<()> {
            io::stderr().flush()
        }
    }

    pub(super) fn make_console_writer() -> io::Result<(StderrWriter, bool)> {
        use std::io::IsTerminal;
        let is_tty = io::stderr().is_terminal();
        if is_tty {
            enable_vt_mode()?;
        }
        Ok((StderrWriter, is_tty))
    }

    pub(super) struct StderrCapture;

    impl StderrCapture {
        pub(super) fn start(_failures: UnboundedSender<LogFailure>) -> io::Result<Option<Self>> {
            Ok(None)
        }
        pub(super) fn stop(&mut self) -> Result<(), LogFailure> {
            Ok(())
        }
    }
}

// =====================================================================
// State
// =====================================================================

struct State {
    _console_guard: WorkerGuard,
    file_guard: Option<WorkerGuard>,
    stderr_capture: Option<imp::StderrCapture>,
}

static STATE: OnceLock<Mutex<Option<State>>> = OnceLock::new();

fn state() -> &'static Mutex<Option<State>> {
    STATE.get_or_init(|| Mutex::new(None))
}

const ISO_FILE_FMT: &[FormatItem<'static>] =
    format_description!("[year]-[month]-[day]T[hour]:[minute]:[second]");
const CONSOLE_TRACE_FMT: &[FormatItem<'static>] =
    format_description!("[hour]:[minute]:[second].[subsecond digits:3]");

// =====================================================================
// Emit
// =====================================================================

// The one place a category maps to a target string; `$mac` is re-invoked
// with the target literal prepended to its arguments.
macro_rules! with_category_target {
    ($category:expr, $mac:ident $(, $arg:expr)*) => {
        match $category {
            Category::Main => $mac!("Main" $(, $arg)*),
            Category::Mpv => $mac!("mpv" $(, $arg)*),
            Category::Cef => $mac!("CEF" $(, $arg)*),
            Category::Media => $mac!("Media" $(, $arg)*),
            Category::Platform => $mac!("Platform" $(, $arg)*),
            Category::Js => $mac!("JS" $(, $arg)*),
            Category::Resource => $mac!("Resource" $(, $arg)*),
        }
    };
}

// `tracing::event!` requires a literal `target` (it builds a `static`
// Callsite at the call site), so the level match keeps `target` a literal
// and materializes one static callsite per (category, level).
macro_rules! emit_at {
    ($tgt:expr, $lvl:expr, $msg:expr) => {{
        use tracing::Level as L;
        match $lvl {
            Level::Trace => tracing::event!(target: $tgt, L::TRACE, "{}", $msg),
            Level::Debug => tracing::event!(target: $tgt, L::DEBUG, "{}", $msg),
            Level::Info => tracing::event!(target: $tgt, L::INFO, "{}", $msg),
            Level::Warn => tracing::event!(target: $tgt, L::WARN, "{}", $msg),
            Level::Error => tracing::event!(target: $tgt, L::ERROR, "{}", $msg),
        }
    }};
}

macro_rules! enabled_at {
    ($tgt:expr, $lvl:expr) => {{
        use tracing::Level as L;
        match $lvl {
            Level::Trace => tracing::event_enabled!(target: $tgt, L::TRACE),
            Level::Debug => tracing::event_enabled!(target: $tgt, L::DEBUG),
            Level::Info => tracing::event_enabled!(target: $tgt, L::INFO),
            Level::Warn => tracing::event_enabled!(target: $tgt, L::WARN),
            Level::Error => tracing::event_enabled!(target: $tgt, L::ERROR),
        }
    }};
}

fn emit(category: Category, level: Level, msg: &str) {
    let msg = msg.trim_end_matches(['\r', '\n']);
    with_category_target!(category, emit_at, level, msg);
}

/// # Errors
/// Fails when logging has already started, the filter is malformed, or the
/// console or the file cannot be written to.
pub fn jfn_log_init(
    path: Option<&Path>,
    filter: &str,
) -> Result<UnboundedReceiver<LogFailure>, LogInitError> {
    let filter = if filter.trim().is_empty() {
        "info"
    } else {
        filter
    };
    if state().lock().is_some() {
        return Err(LogInitError::AlreadyStarted);
    }
    let env_filter = EnvFilter::try_new(filter).map_err(|source| LogInitError::Filter {
        filter: filter.to_owned(),
        source,
    })?;
    let (failures, reported) = unbounded_channel();

    // Capture a dup of stderr now so console writes survive the later
    // dup2() redirect installed by StderrCapture, and aren't fed back into
    // the capture pipe.
    let (console_writer, is_tty) = imp::make_console_writer().map_err(LogInitError::Console)?;
    let color = is_tty && std::env::var_os("NO_COLOR").is_none();
    let (console_nb, console_guard) =
        NonBlockingBuilder::default()
            .lossy(true)
            .finish(LogDestination {
                writer: console_writer,
                failure: LogFailure::Console,
                failures: failures.clone(),
            });

    let (file_nb, file_guard) = match path {
        None => (None, None),
        Some(path) => {
            let file = RotatingFile::open(path.to_owned(), MAX_FILE_BYTES, MAX_BACKUPS).map_err(
                |source| LogInitError::File {
                    path: path.to_owned(),
                    source,
                },
            )?;
            let (nb, g) = NonBlockingBuilder::default()
                .lossy(true)
                .finish(LogDestination {
                    writer: file,
                    failure: LogFailure::File,
                    failures: failures.clone(),
                });
            (Some(nb), Some(g))
        }
    };

    let trace_mode = env_filter.max_level_hint() == Some(LevelFilter::TRACE);

    let console_layer = fmt::layer()
        .event_format(ConsoleFormat {
            trace_mode,
            color,
            failures: failures.clone(),
        })
        .with_writer(RedactMake(console_nb));

    let subscriber = Registry::default().with(env_filter).with(console_layer);

    // Add file layer conditionally without changing the subscriber type
    // for the install call. SubscriberExt::with returns a new type each
    // time, so we use boxed dispatch.
    let dispatch: tracing::Dispatch = if let Some(file_nb) = file_nb {
        let file_layer = fmt::layer()
            .event_format(FileFormat {
                failures: failures.clone(),
            })
            .with_writer(RedactMake(file_nb));
        subscriber.with(file_layer).into()
    } else {
        subscriber.into()
    };

    tracing::dispatcher::set_global_default(dispatch)?;

    let stderr_capture =
        imp::StderrCapture::start(failures).map_err(LogInitError::StderrCapture)?;

    *state().lock() = Some(State {
        _console_guard: console_guard,
        file_guard,
        stderr_capture,
    });
    Ok(reported)
}

/// # Errors
/// Fails when stderr could not be captured to the end or restored.
pub fn jfn_log_shutdown() -> Result<(), LogFailure> {
    let mut stopped = Ok(());
    let started = state().lock().take();
    if let Some(mut s) = started {
        if let Some(mut cap) = s.stderr_capture.take() {
            stopped = cap.stop();
        }
        // Drop file guard first so the file worker flushes before the
        // console worker; final console line therefore appears after
        // file flush completes on exit.
        drop(s.file_guard.take());
        drop(s);
    }
    stopped
}

pub fn log_enabled(category: Category, level: Level) -> bool {
    with_category_target!(category, enabled_at, level)
}

pub fn log(category: Category, level: Level, msg: &str) {
    emit(category, level, msg);
}

// =====================================================================
// tracing-subscriber FormatEvent impls (commit 2 wires these in)
// =====================================================================

use tracing::{Event, Subscriber, field::Field};
use tracing_subscriber::{
    fmt::{FmtContext, FormatEvent, FormatFields, format::Writer},
    registry::LookupSpan,
};

/// Records only the `"message"` field; ignores any structured fields.
#[derive(Default)]
struct MsgVisitor(String);

impl tracing::field::Visit for MsgVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            use std::fmt::Write;
            let _ = write!(self.0, "{value:?}");
        }
    }
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.0.push_str(value);
        }
    }
}

struct ConsoleFormat {
    trace_mode: bool,
    color: bool,
    failures: UnboundedSender<LogFailure>,
}

fn write_timestamp(
    w: &mut Writer<'_>,
    format: &[FormatItem<'static>],
    failures: &UnboundedSender<LogFailure>,
) -> std::fmt::Result {
    let stamped = OffsetDateTime::now_local()
        .map_err(time::Error::from)
        .and_then(|now| now.format(format).map_err(time::Error::from));
    match stamped {
        Ok(stamp) => write!(w, "{stamp} "),
        Err(e) => {
            if failures.send(e.into()).is_err() {
                std::process::exit(1);
            }
            Err(std::fmt::Error)
        }
    }
}

const fn level_to_local_level(l: tracing::Level) -> Level {
    match l {
        tracing::Level::TRACE => Level::Trace,
        tracing::Level::DEBUG => Level::Debug,
        tracing::Level::INFO => Level::Info,
        tracing::Level::WARN => Level::Warn,
        tracing::Level::ERROR => Level::Error,
    }
}

const fn ansi_for(level: tracing::Level) -> (&'static str, &'static str) {
    match level {
        tracing::Level::ERROR => ("\x1b[31m", "\x1b[0m"),
        tracing::Level::WARN => ("\x1b[33m", "\x1b[0m"),
        tracing::Level::INFO => ("\x1b[32m", "\x1b[0m"),
        tracing::Level::DEBUG => ("\x1b[36m", "\x1b[0m"),
        tracing::Level::TRACE => ("\x1b[2m", "\x1b[0m"),
    }
}

impl<S, N> FormatEvent<S, N> for ConsoleFormat
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        _ctx: &FmtContext<'_, S, N>,
        mut w: Writer<'_>,
        event: &Event<'_>,
    ) -> std::fmt::Result {
        if self.trace_mode {
            write_timestamp(&mut w, CONSOLE_TRACE_FMT, &self.failures)?;
        }
        let meta = event.metadata();
        let target = meta.target();
        if self.color {
            let (open, close) = ansi_for(*meta.level());
            write!(w, "{open}[{target}]{close} ")?;
        } else {
            write!(w, "[{target}] ")?;
        }
        let mut v = MsgVisitor::default();
        event.record(&mut v);
        writeln!(w, "{}", v.0)
    }
}

struct FileFormat {
    failures: UnboundedSender<LogFailure>,
}

impl<S, N> FormatEvent<S, N> for FileFormat
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        _ctx: &FmtContext<'_, S, N>,
        mut w: Writer<'_>,
        event: &Event<'_>,
    ) -> std::fmt::Result {
        write_timestamp(&mut w, ISO_FILE_FMT, &self.failures)?;
        let meta = event.metadata();
        let label = level_to_local_level(*meta.level()).label();
        write!(w, "{label}")?;
        for _ in label.len()..7 {
            w.write_char(' ')?;
        }
        write!(w, " [{}] ", meta.target())?;
        let mut v = MsgVisitor::default();
        event.record(&mut v);
        writeln!(w, "{}", v.0)
    }
}

// =====================================================================
// Redacting MakeWriter — runs `jfn_log_redact::censor` on each event's
// bytes before they reach the underlying non-blocking writer.
// =====================================================================

use tracing_subscriber::fmt::MakeWriter;

struct RedactMake<W>(W);

struct RedactGuard<W: Write> {
    inner: W,
    buf: Vec<u8>,
}

impl<W: Write> Write for RedactGuard<W> {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<W: Write> Drop for RedactGuard<W> {
    fn drop(&mut self) {
        if redact::contains_secret(&self.buf) {
            redact::censor(&mut self.buf);
        }
        let _ = self.inner.write_all(&self.buf);
    }
}

impl<'a, W> MakeWriter<'a> for RedactMake<W>
where
    W: Write + Clone + 'a,
{
    type Writer = RedactGuard<W>;
    fn make_writer(&'a self) -> Self::Writer {
        RedactGuard {
            inner: self.0.clone(),
            buf: Vec::new(),
        }
    }
}

// =====================================================================
// Tests
// =====================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use parking_lot::Mutex as StdMutex;
    use std::sync::Arc;

    #[derive(Clone)]
    struct VecSink(Arc<StdMutex<Vec<u8>>>);
    impl Write for VecSink {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            self.0.lock().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn redact_make_writer_censors_before_forwarding() -> io::Result<()> {
        let sink = VecSink(Arc::new(StdMutex::new(Vec::new())));
        let make = RedactMake(sink.clone());
        {
            let mut w = make.make_writer();
            w.write_all(b"GET /Items?api_key=abc123secret&x=1\n")?;
        }
        let bytes = sink.0.lock().clone();
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            !text.contains("abc123secret"),
            "secret leaked through redactor: {text}"
        );
        assert!(
            text.contains("api_key=xxx"),
            "expected censored bytes: {text}"
        );
        Ok(())
    }

    #[test]
    fn redact_make_writer_passes_clean_bytes() -> io::Result<()> {
        let sink = VecSink(Arc::new(StdMutex::new(Vec::new())));
        let make = RedactMake(sink.clone());
        {
            let mut w = make.make_writer();
            w.write_all(b"[mpv] hello\n")?;
        }
        assert_eq!(&*sink.0.lock(), b"[mpv] hello\n");
        Ok(())
    }

    #[test]
    fn level_label_padding_matches_file_format() {
        // FileFormat pads level label to 7 chars via a fill loop.
        // Sanity-check Level::label widths so padding code stays correct.
        assert_eq!(Level::Trace.label(), "TRACE");
        assert_eq!(Level::Debug.label(), "DEBUG");
        assert_eq!(Level::Info.label(), "INFO");
        assert_eq!(Level::Warn.label(), "WARN");
        assert_eq!(Level::Error.label(), "ERROR");
        for l in [
            Level::Trace,
            Level::Debug,
            Level::Info,
            Level::Warn,
            Level::Error,
        ] {
            assert!(l.label().len() <= 7);
        }
    }

    fn enabled_under(directive: &str, category: Category, level: Level) -> bool {
        let dispatch = tracing::Dispatch::new(Registry::default().with(EnvFilter::new(directive)));
        tracing::dispatcher::with_default(&dispatch, || log_enabled(category, level))
    }

    #[test]
    fn log_enabled_respects_global_filter() {
        // "warn" → Info disabled, Warn/Error enabled for any category.
        assert!(!enabled_under("warn", Category::Main, Level::Info));
        assert!(enabled_under("warn", Category::Main, Level::Warn));
        assert!(enabled_under("warn", Category::Main, Level::Error));
    }

    #[test]
    fn log_enabled_respects_target_override() {
        // Global warn, but mpv=trace → mpv Trace enabled, Main Trace not.
        assert!(enabled_under("warn,mpv=trace", Category::Mpv, Level::Trace));
        assert!(!enabled_under(
            "warn,mpv=trace",
            Category::Main,
            Level::Trace
        ));
    }

    #[test]
    fn log_enabled_respects_off_directive() {
        // Global info, CEF=off → CEF Error disabled, Main Error enabled.
        assert!(!enabled_under("info,CEF=off", Category::Cef, Level::Error));
        assert!(enabled_under("info,CEF=off", Category::Main, Level::Error));
    }

    #[test]
    fn open_shifts_previous_run_into_backup_one() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("run.log");
        std::fs::write(&path, b"previous run\n")?;
        let mut rf = RotatingFile::open(path.clone(), 1024, 3)?;
        rf.write_all(b"current run\n")?;
        rf.flush()?;
        assert_eq!(std::fs::read(&path)?, b"current run\n");
        assert_eq!(std::fs::read(backup_path(&path, 1))?, b"previous run\n");
        Ok(())
    }

    #[test]
    fn write_past_limit_rotates_without_splitting_a_record() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("run.log");
        let mut rf = RotatingFile::open(path.clone(), 8, 3)?;
        rf.write_all(b"aaaaa\n")?;
        rf.write_all(b"bbbbb\n")?;
        rf.flush()?;
        assert_eq!(std::fs::read(&path)?, b"bbbbb\n");
        assert_eq!(std::fs::read(backup_path(&path, 1))?, b"aaaaa\n");
        Ok(())
    }

    #[test]
    fn backups_beyond_max_are_dropped() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("run.log");
        let mut rf = RotatingFile::open(path.clone(), 8, 2)?;
        for record in [&b"1111\n"[..], b"2222\n", b"3333\n", b"4444\n"] {
            rf.write_all(record)?;
        }
        rf.flush()?;
        assert_eq!(std::fs::read(&path)?, b"4444\n");
        assert_eq!(std::fs::read(backup_path(&path, 1))?, b"3333\n");
        assert_eq!(std::fs::read(backup_path(&path, 2))?, b"2222\n");
        assert!(!backup_path(&path, 3).exists());
        Ok(())
    }

    fn capture_console(color: bool) -> String {
        let sink = VecSink(Arc::new(StdMutex::new(Vec::new())));
        let (failures, _reported) = unbounded_channel();
        let layer = fmt::layer()
            .event_format(ConsoleFormat {
                trace_mode: false,
                color,
                failures,
            })
            .with_writer({
                let sink = sink.clone();
                move || sink.clone()
            });
        let subscriber = Registry::default().with(layer);
        let dispatch = tracing::Dispatch::new(subscriber);
        tracing::dispatcher::with_default(&dispatch, || {
            tracing::event!(target: "mpv", tracing::Level::ERROR, "boom");
        });
        let bytes = sink.0.lock().clone();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    #[test]
    fn console_format_no_color_is_plain() {
        let s = capture_console(false);
        assert!(s.starts_with("[mpv] "), "unexpected line: {s:?}");
        assert!(!s.contains('\x1b'), "unexpected ANSI in: {s:?}");
        assert!(s.ends_with("boom\n"), "unexpected line: {s:?}");
    }

    #[test]
    fn console_format_color_wraps_target() {
        let s = capture_console(true);
        let (open, close) = ansi_for(tracing::Level::ERROR);
        let expected_prefix = format!("{open}[mpv]{close} ");
        assert!(
            s.starts_with(&expected_prefix),
            "expected colored prefix in: {s:?}"
        );
    }

    #[test]
    fn ansi_for_each_level_distinct() {
        let palette = [
            tracing::Level::ERROR,
            tracing::Level::WARN,
            tracing::Level::INFO,
            tracing::Level::DEBUG,
            tracing::Level::TRACE,
        ];
        let mut seen = std::collections::HashSet::new();
        for l in palette {
            let (open, _) = ansi_for(l);
            assert!(open.starts_with("\x1b["), "missing ANSI escape: {open:?}");
            assert!(seen.insert(open), "duplicate color for {l:?}");
        }
    }
}

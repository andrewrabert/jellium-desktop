//! CEF library loading, before subprocess dispatch or browser initialization.

use std::marker::PhantomData;
use std::rc::Rc;
use std::sync::OnceLock;

use crate::version::{CefVersion, VersionError};

#[derive(Debug, thiserror::Error)]
pub enum LoadError {
    #[error("CEF must be loaded on the process main thread")]
    WrongThread,
    #[error("CEF bootstrap has already been claimed")]
    BootstrapAlreadyClaimed,
    #[error("cannot locate the executable: {0}")]
    Executable(#[source] std::io::Error),
    #[error("cannot resolve CEF framework {path}: {source}")]
    Path {
        path: std::path::PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("CEF framework path contains a NUL byte: {0}")]
    InvalidPath(std::path::PathBuf),
    #[error("failed to load CEF framework {0}")]
    Framework(std::path::PathBuf),
    #[error("CEF version discovery: {0}")]
    Version(#[from] VersionError),
}

/// A unique bootstrap capability, confined to its loading thread.
///
/// The library stays loaded until process exit: CEF's global thunk table and
/// native reference-counted objects can outlive application teardown. Dropping
/// this handle neither unloads the library nor calls CefShutdown.
///
/// ```compile_fail
/// fn move_to_worker(runtime: jfn_cef::LoadedCef) {
///     std::thread::spawn(move || runtime.version().clone());
/// }
/// ```
#[must_use]
pub struct LoadedCef {
    version: CefVersion,
    _thread: PhantomData<Rc<()>>,
}

/// Only this module constructs proof that native entry points are available.
pub(crate) struct LibraryLoaded {
    _private: (),
}

static CLAIMED: OnceLock<()> = OnceLock::new();

impl LoadedCef {
    pub fn load() -> Result<Self, LoadError> {
        #[cfg(target_os = "macos")]
        {
            let exe = std::env::current_exe().map_err(LoadError::Executable)?;
            let parent = exe
                .parent()
                .ok_or_else(|| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "executable has no parent",
                    )
                })
                .map_err(LoadError::Executable)?;
            Self::load_framework(&parent.join(
                "../Frameworks/Chromium Embedded Framework.framework/Chromium Embedded Framework",
            ))
        }
        #[cfg(not(target_os = "macos"))]
        {
            CLAIMED
                .set(())
                .map_err(|()| LoadError::BootstrapAlreadyClaimed)?;
            Self::from_library(LibraryLoaded { _private: () })
        }
    }

    /// Load an explicitly located framework binary, including an unpacked CEF
    /// SDK. Uses the same process and thread restrictions as bundled loading.
    #[cfg(target_os = "macos")]
    pub fn load_framework(path: &std::path::Path) -> Result<Self, LoadError> {
        use std::os::unix::ffi::OsStrExt;
        unsafe extern "C" {
            fn pthread_main_np() -> std::ffi::c_int;
        }
        // SAFETY: pthread_main_np has no initialization requirements.
        if unsafe { pthread_main_np() } == 0 {
            return Err(LoadError::WrongThread);
        }
        let resolved = path.canonicalize().map_err(|source| LoadError::Path {
            path: path.to_owned(),
            source,
        })?;
        let path = std::ffi::CString::new(resolved.as_os_str().as_bytes())
            .map_err(|_| LoadError::InvalidPath(resolved.clone()))?;
        // Claim before mutating CEF's global thunk table. Native load/probe
        // failures are terminal startup errors; never race or retry loading.
        CLAIMED
            .set(())
            .map_err(|()| LoadError::BootstrapAlreadyClaimed)?;
        // SAFETY: the path is NUL-terminated and loading is serialized on main.
        // We deliberately never call unload_library, including on probe failure.
        if unsafe { cef::load_library(Some(&*path.as_ptr().cast())) } != 1 {
            return Err(LoadError::Framework(resolved));
        }
        Self::from_library(LibraryLoaded { _private: () })
    }

    fn from_library(library: LibraryLoaded) -> Result<Self, LoadError> {
        Ok(Self {
            version: crate::version::probe(&library)?,
            _thread: PhantomData,
        })
    }

    pub fn version(&self) -> &CefVersion {
        &self.version
    }
}

/// Outcome of dispatching the process command line through CEF.
pub enum ProcessDispatch {
    Browser(BrowserCef),
    SubprocessExit(std::os::raw::c_int),
}

/// Browser process ownership, before initialization.
#[must_use]
pub struct BrowserCef {
    loaded: LoadedCef,
}

#[derive(Clone, Copy, Debug)]
pub enum LogSeverity {
    Verbose,
    Info,
    Warning,
    Error,
}
impl LogSeverity {
    pub(crate) fn native(self) -> cef::LogSeverity {
        match self {
            Self::Verbose => cef::LogSeverity::VERBOSE,
            Self::Info => cef::LogSeverity::INFO,
            Self::Warning => cef::LogSeverity::WARNING,
            Self::Error => cef::LogSeverity::ERROR,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DebuggingPort {
    #[default]
    Disabled,
    Enabled(DebugPort),
}
/// CEF supports explicit debugging ports in 1024..=65535.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DebugPort(u16);

#[derive(Debug, thiserror::Error)]
#[error("remote debugging port must be 0 (disabled) or 1024..=65535")]
pub struct InvalidDebuggingPort;
impl TryFrom<u16> for DebuggingPort {
    type Error = InvalidDebuggingPort;
    fn try_from(port: u16) -> Result<Self, Self::Error> {
        match port {
            0 => Ok(Self::Disabled),
            1024..=65535 => Ok(Self::Enabled(DebugPort(port))),
            _ => Err(InvalidDebuggingPort),
        }
    }
}
impl std::str::FromStr for DebuggingPort {
    type Err = InvalidDebuggingPort;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        value
            .parse::<u16>()
            .map_err(|_| InvalidDebuggingPort)?
            .try_into()
    }
}

impl DebuggingPort {
    pub(crate) fn native(self) -> i32 {
        match self {
            Self::Disabled => 0,
            Self::Enabled(port) => i32::from(port.0),
        }
    }
}

pub struct InitOptions {
    pub log_severity: LogSeverity,
    pub remote_debugging_port: DebuggingPort,
    pub disable_gpu_compositing: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum InitError {
    #[error("CEF initialization failed")]
    Native,
    #[error("CEF readiness task was rejected")]
    Readiness,
    #[error("CEF paths: {0}")]
    Paths(#[from] std::io::Error),
}

/// One state machine governs native producer admission, overlay registration,
/// and revocation. Native operations run outside its short state lock.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SessionState {
    Active { overlay: bool },
    Closing,
    Drained,
}
struct DispatchState {
    phase: SessionState,
    in_flight: usize,
}
pub(crate) struct Session {
    dispatch_state: parking_lot::Mutex<DispatchState>,
    /// Notified when the last issued permit is returned.
    idle: tokio::sync::Notify,
    /// Each producer owns the receiving half; dropping it closes the sender
    /// kept here.
    producers:
        parking_lot::Mutex<Vec<tokio::sync::mpsc::UnboundedSender<std::convert::Infallible>>>,
    /// The shared runtime. CEF's UI thread blocks on it, at the edge of
    /// CEF's own loop, for the acknowledgement of a commit it issued.
    rt: tokio::runtime::Handle,
}
/// Native work holds a count, never the lifecycle mutex. Synchronous callbacks
/// and work on other threads can enter independently until revocation.
struct DispatchPermit<'a>(&'a Session);
impl Drop for DispatchPermit<'_> {
    fn drop(&mut self) {
        let mut state = self.0.dispatch_state.lock();
        state.in_flight -= 1;
        if state.in_flight == 0 {
            self.0.idle.notify_waiters();
        }
    }
}
impl Session {
    pub(crate) fn new(rt: &tokio::runtime::Handle) -> Self {
        Self {
            producers: parking_lot::Mutex::new(Vec::new()),
            dispatch_state: parking_lot::Mutex::new(DispatchState {
                phase: SessionState::Active { overlay: false },
                in_flight: 0,
            }),
            idle: tokio::sync::Notify::new(),
            rt: rt.clone(),
        }
    }
    /// Blocks CEF's UI thread on `wait`. This is the interop edge of CEF's
    /// message loop: that loop's own thread takes from tokio the
    /// acknowledgement it must not run past. Only TID_UI calls it, and only
    /// where TID_UI is CEF's own thread, never one that drives a runtime.
    pub(crate) fn block_on<F: Future>(&self, wait: F) -> F::Output {
        self.rt.block_on(wait)
    }
    /// Awaits `wait` until `deadline`; `None` when the deadline passes
    /// first. A `wait` that is already complete is reported even when the
    /// deadline has passed.
    pub(crate) async fn wait_until<F: Future>(
        &self,
        deadline: std::time::Instant,
        wait: F,
    ) -> Option<F::Output> {
        let deadline = tokio::time::Instant::from_std(deadline);
        tokio::time::timeout_at(deadline, wait).await.ok()
    }
    pub(crate) fn track_producer(
        &self,
        owner: tokio::sync::mpsc::UnboundedSender<std::convert::Infallible>,
    ) {
        let mut producers = self.producers.lock();
        producers.retain(|owner| !owner.is_closed());
        producers.push(owner);
    }
    pub(crate) async fn wait_for_producers(
        &self,
        deadline: std::time::Instant,
    ) -> Result<(), crate::CloseDeliveryError> {
        let producers = self.producers.lock().clone();
        for owner in &producers {
            if self.wait_until(deadline, owner.closed()).await.is_none() {
                return Err(crate::CloseDeliveryError::Timeout("probe owner release"));
            }
        }
        Ok(())
    }

    pub(crate) fn register_overlay(&self) -> bool {
        let mut state = self.dispatch_state.lock();
        if state.phase != (SessionState::Active { overlay: false }) {
            return false;
        }
        state.phase = SessionState::Active { overlay: true };
        true
    }
    fn acquire(&self) -> Option<DispatchPermit<'_>> {
        let mut state = self.dispatch_state.lock();
        if !matches!(state.phase, SessionState::Active { .. }) {
            return None;
        }
        state.in_flight += 1;
        Some(DispatchPermit(self))
    }
    pub(crate) fn dispatch<R>(&self, work: impl FnOnce() -> R) -> Option<R> {
        let _permit = self.acquire()?;
        Some(work())
    }
    /// `close` starts only once admission is revoked: it is first polled here.
    pub(crate) async fn drain<E>(
        &self,
        close: impl Future<Output = Result<(), E>>,
    ) -> Result<(), E> {
        self.revoke();
        close.await?;
        self.dispatch_state.lock().phase = SessionState::Drained;
        Ok(())
    }
    pub(crate) fn revoke(&self) {
        let mut state = self.dispatch_state.lock();
        state.phase = match state.phase {
            SessionState::Active { overlay: false } | SessionState::Drained => {
                SessionState::Drained
            }
            _ => SessionState::Closing,
        };
    }
    /// Stop admission immediately, then wait for the permits already issued.
    pub(crate) async fn revoke_until(
        &self,
        deadline: std::time::Instant,
    ) -> Result<(), crate::CloseDeliveryError> {
        self.revoke();
        let idle = async {
            loop {
                // Registered before the count is read, so a permit returned
                // in between still wakes this wait.
                let mut notified = std::pin::pin!(self.idle.notified());
                notified.as_mut().enable();
                let in_flight = self.dispatch_state.lock().in_flight;
                if in_flight == 0 {
                    return;
                }
                notified.await;
            }
        };
        self.wait_until(deadline, idle)
            .await
            .ok_or(crate::CloseDeliveryError::Timeout("producer dispatch"))
    }
    pub(crate) fn is_active(&self) -> bool {
        matches!(
            self.dispatch_state.lock().phase,
            SessionState::Active { .. }
        )
    }
    pub(crate) fn is_drained(&self) -> bool {
        matches!(
            self.dispatch_state.lock().phase,
            SessionState::Drained | SessionState::Active { overlay: false }
        )
    }
}

#[derive(Debug, thiserror::Error)]
#[error("CEF browser drain was not confirmed")]
pub struct ShutdownError;

/// Initialized CEF remains pinned on abandoned/failed shutdown. Its retained
/// platform lease prevents backend cleanup. Application rollback calls shutdown
/// explicitly; arbitrary Drop cannot safely pump and drain native browsers.
#[must_use = "CEF requires explicit shutdown after confirmed browser drain"]
pub struct InitializedCef {
    _loaded: LoadedCef,
    platform: jfn_platform_abi::PlatformLease,
    shutdown_complete: bool,
    pub(crate) session: std::sync::Arc<Session>,
}

impl LoadedCef {
    pub fn dispatch(self) -> ProcessDispatch {
        let code = crate::ffi::jfn_cef_start(&self);
        if code >= 0 {
            ProcessDispatch::SubprocessExit(code)
        } else {
            ProcessDispatch::Browser(BrowserCef { loaded: self })
        }
    }
}

struct InitializationPin<T>(Option<T>);
impl<T> Drop for InitializationPin<T> {
    fn drop(&mut self) {
        if let Some(value) = self.0.take() {
            let _ = Box::leak(Box::new(value));
        }
    }
}

impl BrowserCef {
    pub fn version(&self) -> &CefVersion {
        self.loaded.version()
    }

    /// Borrows the platform, so failure leaves cleanup ownership with the caller.
    ///
    /// Native startup pins a platform lease before its first mutation. A reported
    /// failure releases that lease after rollback; unwinding retains it until exit.
    ///
    /// `rt` is the shared runtime; CEF's UI thread blocks on it for the
    /// acknowledgement of a commit it issued. `gpu` is the process's GPU
    /// device, which Chromium's GPU process is pinned to where the platform
    /// names adapters.
    pub fn initialize(
        self,
        platform: &jfn_platform_abi::PlatformRuntime,
        gpu: &std::sync::Arc<jfn_gpu_paint::Surfaces>,
        rt: &tokio::runtime::Handle,
        options: InitOptions,
    ) -> Result<InitializedCef, InitError> {
        let session = Session::new(rt);
        // The guard pins platform dependencies if native startup unwinds before
        // it can report whether initialization or rollback completed.
        let mut pin = InitializationPin(Some(platform.lease()));
        let result =
            crate::ffi::jfn_cef_initialize(&self.loaded, platform.platform(), gpu, &options);
        let lease = pin.0.take().ok_or(InitError::Native)?;
        result?;
        Ok(InitializedCef {
            _loaded: self.loaded,
            platform: lease,
            shutdown_complete: false,
            session: std::sync::Arc::new(session),
        })
    }
}

impl InitializedCef {
    /// Retains ownership on failure so the caller can retry browser drain.
    pub async fn try_shutdown(&mut self) -> Result<(), ShutdownError> {
        if self.shutdown_complete {
            return Ok(());
        }
        self.session
            .revoke_until(std::time::Instant::now() + std::time::Duration::from_secs(10))
            .await
            .map_err(|_| ShutdownError)?;
        crate::ready::stop();
        if !self.session.is_drained() {
            return Err(ShutdownError);
        }
        crate::ffi::jfn_cef_shutdown(self);
        self.shutdown_complete = true;
        Ok(())
    }
    /// Permanently retain native dependencies when drain cannot be confirmed.
    pub fn abandon(self) {
        drop(self);
    }

    pub(crate) fn platform_lease(&self) -> jfn_platform_abi::PlatformLease {
        self.platform.clone()
    }

    pub(crate) fn platform(&self) -> &dyn jfn_platform_abi::Platform {
        self.platform.platform()
    }
}
impl Drop for InitializedCef {
    fn drop(&mut self) {
        self.session.revoke();
        crate::ready::stop();
        if !self.shutdown_complete {
            // Native state may still reference the backend. Never falsely release
            // its dependency when normal shutdown was skipped or drain failed.
            let _ = Box::leak(Box::new(self.platform.clone()));
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)] // Test assertions and bounded synchronization.
mod tests {
    use super::Session;
    use std::sync::Arc;
    use tokio::sync::oneshot::channel;

    /// Multi-thread, as the process's shared runtime is.
    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .enable_time()
            .build()
            .unwrap()
    }

    #[test]
    fn debugging_port_obeys_cef_settings_range() {
        use super::DebuggingPort;
        for invalid in ["-1", "1", "1023", "65536", "abc"] {
            assert!(invalid.parse::<DebuggingPort>().is_err());
        }
        for (input, native) in [("0", 0), ("1024", 1024), ("9222", 9222), ("65535", 65535)] {
            assert_eq!(input.parse::<DebuggingPort>().unwrap().native(), native);
        }
    }

    #[test]
    fn failed_close_revokes_dispatch_without_confirming_drain() {
        let rt = runtime();
        let session = Session::new(rt.handle());
        assert!(session.register_overlay());
        assert_eq!(
            rt.block_on(session.drain(async { Err::<(), _>("close rejected") })),
            Err("close rejected")
        );
        assert!(!session.is_active());
        assert!(session.dispatch(|| ()).is_none());
        assert!(!session.is_drained());
        assert_eq!(
            rt.block_on(session.drain(async { Ok::<(), &str>(()) })),
            Ok(())
        );
        assert!(session.is_drained());
    }

    #[test]
    fn native_initialization_unwind_pins_its_dependency() {
        let dependency = Arc::new(());
        let retained = Arc::clone(&dependency);
        let result = std::panic::catch_unwind(move || {
            let _guard = super::InitializationPin(Some(retained));
            std::panic::resume_unwind(Box::new("injected native initialization panic"));
        });
        assert!(result.is_err());
        assert_eq!(Arc::strong_count(&dependency), 2);
    }

    #[test]
    fn reported_initialization_failure_releases_the_pin() {
        let dependency = Arc::new(());
        let mut guard = super::InitializationPin(Some(Arc::clone(&dependency)));
        drop(guard.0.take());
        drop(guard);
        assert_eq!(Arc::strong_count(&dependency), 1);
    }

    #[test]
    fn native_dispatch_allows_reentry_and_other_threads_without_holding_a_lock() {
        let rt = runtime();
        let session = Arc::new(Session::new(rt.handle()));
        session.dispatch(|| {
            assert_eq!(session.dispatch(|| 7), Some(7));
            let other = Arc::clone(&session);
            assert_eq!(
                std::thread::spawn(move || other.dispatch(|| 9))
                    .join()
                    .unwrap(),
                Some(9)
            );
        });
        assert_eq!(session.dispatch_state.lock().in_flight, 0);
    }

    #[test]
    fn unwinding_native_dispatch_releases_its_permit() {
        let rt = runtime();
        let session = Session::new(rt.handle());
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            session.dispatch(|| std::panic::resume_unwind(Box::new("injected")));
        }));
        assert!(result.is_err());
        assert_eq!(session.dispatch_state.lock().in_flight, 0);
        assert!(
            rt.block_on(session.revoke_until(std::time::Instant::now()))
                .is_ok()
        );
    }

    #[test]
    fn blocked_native_dispatch_has_a_bounded_revocation_wait() {
        let rt = runtime();
        let session = Arc::new(Session::new(rt.handle()));
        assert!(session.register_overlay());
        let gate = session.acquire().unwrap();
        let result = rt.block_on(session.revoke_until(std::time::Instant::now()));
        assert_eq!(
            result,
            Err(crate::CloseDeliveryError::Timeout("producer dispatch"))
        );
        assert!(!session.is_active());
        drop(gate);
        assert!(
            rt.block_on(session.revoke_until(std::time::Instant::now()))
                .is_ok()
        );
    }

    #[test]
    fn producer_ownership_must_be_released_before_drain_confirmation() {
        let rt = runtime();
        let session = Session::new(rt.handle());
        let (disconnected, owner) =
            tokio::sync::mpsc::unbounded_channel::<std::convert::Infallible>();
        session.track_producer(disconnected);
        session.revoke();
        assert_eq!(
            rt.block_on(session.wait_for_producers(std::time::Instant::now())),
            Err(crate::CloseDeliveryError::Timeout("probe owner release"))
        );
        drop(owner);
        assert!(
            rt.block_on(session.wait_for_producers(std::time::Instant::now()))
                .is_ok()
        );
    }

    #[test]
    fn registration_is_exclusive_and_cannot_restart_a_closed_session() {
        let rt = runtime();
        let session = Session::new(rt.handle());
        assert!(session.register_overlay());
        assert!(!session.register_overlay());
        session.revoke();
        assert!(!session.register_overlay());
        assert!(
            rt.block_on(session.drain(async { Ok::<_, ()>(()) }))
                .is_ok()
        );
        assert!(session.is_drained());
        assert!(!session.register_overlay());
    }

    #[test]
    fn rollback_without_an_overlay_requires_no_browser_drain() {
        let rt = runtime();
        let session = Session::new(rt.handle());
        session.revoke();
        assert!(session.is_drained());
        let mut called = false;
        assert!(session.dispatch(|| called = true).is_none());
        assert!(!called);
    }

    #[test]
    fn revocation_serializes_with_an_inflight_producer() {
        let rt = runtime();
        let session = Arc::new(Session::new(rt.handle()));
        let dispatch = session.acquire().unwrap();
        let worker_session = Arc::clone(&session);
        let (started_tx, started_rx) = channel();
        let (done_tx, mut done_rx) = channel();
        let worker = rt.spawn(async move {
            started_tx.send(()).unwrap();
            worker_session
                .revoke_until(std::time::Instant::now() + std::time::Duration::from_secs(1))
                .await
                .unwrap();
            done_tx.send(()).unwrap();
        });
        rt.block_on(started_rx).unwrap();
        assert!(done_rx.try_recv().is_err());
        drop(dispatch);
        rt.block_on(&mut done_rx).unwrap();
        rt.block_on(worker).unwrap();
        assert!(session.dispatch(|| ()).is_none());
    }
}

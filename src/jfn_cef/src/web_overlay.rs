use crate::cef_object::CefObject;
pub mod size;

use std::ffi::c_int;
use std::sync::{Arc, OnceLock, Weak};

use cef::ThreadId;
use parking_lot::Mutex;

use jfn_color::Rgb;
use jfn_config::CurrentSettings;
use jfn_gpu_paint::{DisplayRefresh, RefreshRate};
use jfn_paths::Directories;
use jfn_platform_abi::Visibility;
use jfn_playback::CoordinatorHandle;

use crate::cef_bool::CefBool;
use crate::client::{
    BrowserConfig, DeferredNavigation, Inner, post_close_and_wait, post_set_hidden,
};
use crate::frame_rate::FrameRate;
use crate::paint_scheduler::PaintMode;
use crate::select_popup::ViewPoint;
use jfn_platform_abi::{
    PaintFrame, PlatformError, PlatformLease, Presented, SurfaceSize, WindowStateError,
    WindowSubscription, WindowTarget,
};
use size::view_size;
use url::Url;

pub struct WebOverlayConfig {
    pub on_event: crate::WebEventHandler,
    pub application_menu: crate::ApplicationMenu,
    pub open_client_settings: Arc<dyn Fn() + Send + Sync>,
    pub page_color: tokio::sync::watch::Sender<Rgb>,
    pub playback: CoordinatorHandle,
    pub settings: CurrentSettings,
    pub directories: Directories,
    pub display: DisplayRefresh,
    pub input: Arc<jfn_input::Router>,
    pub frame_rate: Option<RefreshRate>,
    pub shared_textures: bool,
    pub device_profile_json: String,
}

struct Attachment {
    _window_subscription: WindowSubscription,
    application_menu: crate::ApplicationMenu,
    platform: PlatformLease,
}

enum OverlayPhase {
    Attached(Attachment),
    Released,
}

pub(crate) struct Overlay {
    phase: Mutex<OverlayPhase>,
    open_client_settings: Arc<dyn Fn() + Send + Sync>,
    page_color: tokio::sync::watch::Sender<Rgb>,
    playback: CoordinatorHandle,
    settings: CurrentSettings,
    directories: Directories,
    pub(crate) display: DisplayRefresh,
    input: Arc<jfn_input::Router>,
    session: Arc<crate::runtime::Session>,
    close: tokio::sync::Mutex<()>,
    /// CEF is the sole strong authority after a creation request is accepted.
    /// Written and read on `TID_UI` only (`ensure_browser`, `SetRefreshTask`).
    client: OnceLock<Weak<Inner>>,
    deferred_navigation: Arc<DeferredNavigation>,
    /// Fixed for the process; seeds every `Inner` this overlay creates.
    paint_mode: PaintMode,
    device_profile_json: Arc<str>,
    /// The rate the next-created `Inner` is seeded with; `None` leaves CEF's
    /// default. Written and read on `TID_UI` only (`ensure_browser`,
    /// `SetRefreshTask`).
    frame_rate: Mutex<Option<FrameRate>>,
    /// The in-flight probe, kept alive for the length of the request it made.
    probe: Mutex<Option<crate::server_probe::Probe>>,
}

impl Overlay {
    pub(crate) fn platform(&self) -> Option<PlatformLease> {
        match &*self.phase.lock() {
            OverlayPhase::Attached(attachment) => Some(attachment.platform.clone()),
            OverlayPhase::Released => None,
        }
    }

    /// Hold the dispatch gate through native input calls; a cloned client must not
    /// escape the gate and race native shutdown. Reentrant callbacks on the same
    /// thread may safely route another input operation while this gate is held.
    pub(crate) fn with_client<R>(&self, f: impl FnOnce(&Inner) -> R) -> Option<R> {
        self.session
            .dispatch(|| {
                let client = self.client.get().and_then(Weak::upgrade)?;
                Some(f(&client))
            })
            .flatten()
    }

    pub(crate) fn set_refresh_rate(self: &Arc<Self>, rate: RefreshRate) {
        let Some(platform) = self.platform() else {
            return;
        };
        let posted = self.session.dispatch(|| {
            crate::ui_task::post_ui(&mut cef::Task::new(SetRefreshTask {
                overlay: Arc::downgrade(self),
                platform: platform.clone(),
                frame_rate: FrameRate::from(rate),
                cef: CefObject::default(),
            }))
        });
        if let Some(Err(e)) = posted {
            platform.failed(PlatformError::new("web overlay refresh rate", e));
        }
    }

    fn cancel_probe_on_ui(&self) {
        let previous = self.probe.lock().take();
        if let Some(previous) = previous {
            previous.cancel_on_ui();
        }
    }
}

#[derive(Clone)]
pub struct WebOverlay {
    inner: Arc<Overlay>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum CloseDeliveryError {
    #[error("browser close cannot block the CEF UI thread")]
    WrongThread,
    #[error("the browser close ended before CEF answered it")]
    Abandoned,
    #[error("CEF rejected the TID_UI browser-close task")]
    PostRejected,
    #[error("the accepted TID_UI browser-close task was canceled")]
    TaskCanceled,
    #[cfg(any(windows, test))]
    #[error("timed out waiting for CEF browser drain")]
    DrainTimedOut,
}

#[cfg(any(windows, test))]
async fn bounded_close(
    close: impl Future<Output = Result<(), CloseDeliveryError>>,
    budget: std::time::Duration,
) -> Result<(), CloseDeliveryError> {
    tokio::time::timeout(budget, close)
        .await
        .map_err(|_| CloseDeliveryError::DrainTimedOut)?
}

#[derive(Debug, thiserror::Error)]
pub enum OverlayStartError {
    #[error("the session already owns a web overlay")]
    AlreadyOwned,
    #[error("web overlay first sync: {0}")]
    Sync(#[from] crate::ui_task::UiTaskRejected),
    #[error(transparent)]
    Input(#[from] jfn_input::ConsumerInstalled),
}

#[derive(Debug, thiserror::Error)]
enum SyncError {
    #[error("window state: {0}")]
    WindowState(#[from] WindowStateError),
    #[error("size: {0}")]
    Size(#[from] jfn_platform_abi::ExtentError),
    #[error("surface: {0}")]
    Surface(#[from] jfn_platform_abi::AllocError),
    #[error("a browser client is already installed")]
    ClientInstalled,
    #[error(transparent)]
    Create(#[from] crate::client::BrowserRefused),
    #[error("view resize: {0}")]
    Resize(#[from] crate::ui_task::UiTaskRejected),
}

impl WebOverlay {
    /// # Errors
    /// Fails when the session already owns a web overlay or CEF rejects the
    /// first sync.
    pub fn start(
        runtime: &crate::InitializedCef,
        config: WebOverlayConfig,
    ) -> Result<Self, OverlayStartError> {
        if !runtime.session.register_overlay() {
            return Err(OverlayStartError::AlreadyOwned);
        }
        let platform = runtime.platform_lease();
        let playback = config.playback.clone();
        let settings = config.settings.clone();
        let overlay = Self {
            inner: Arc::new_cyclic(|overlay: &Weak<Overlay>| {
                let changed = overlay.clone();
                let observer = platform.clone();
                let window_subscription = config.playback.window_changes().subscribe(move || {
                    if let Some(inner) = changed.upgrade()
                        && let Err(e) = (Self { inner }).sync(&observer)
                    {
                        observer.failed(PlatformError::new("web overlay sync", e));
                    }
                });
                Overlay {
                    phase: Mutex::new(OverlayPhase::Attached(Attachment {
                        _window_subscription: window_subscription,
                        application_menu: config.application_menu,
                        platform: platform.clone(),
                    })),
                    open_client_settings: config.open_client_settings,
                    page_color: config.page_color,
                    playback: config.playback,
                    settings: config.settings,
                    directories: config.directories,
                    display: config.display,
                    input: Arc::clone(&config.input),
                    session: Arc::clone(&runtime.session),
                    close: tokio::sync::Mutex::new(()),
                    client: OnceLock::new(),
                    deferred_navigation: DeferredNavigation::new(config.on_event),
                    paint_mode: PaintMode::new(config.shared_textures),
                    device_profile_json: config.device_profile_json.into(),
                    frame_rate: Mutex::new(config.frame_rate.map(FrameRate::from)),
                    probe: Mutex::new(None),
                }
            }),
        };
        config
            .input
            .install_web(Box::new(crate::web_input::WebSink::new(Arc::downgrade(
                &overlay.inner,
            ))))?;

        runtime.session.rt.spawn(
            crate::web_playback::WebPlayback::new(Arc::downgrade(&overlay.inner), &playback).run(),
        );
        runtime.session.rt.spawn(
            crate::web_server_address::WebServerAddress::new(
                Arc::downgrade(&overlay.inner),
                &settings,
            )
            .run(),
        );

        overlay.sync(&platform)?;
        Ok(overlay)
    }

    pub(crate) fn client(&self) -> Option<Arc<Inner>> {
        self.inner.client.get().and_then(Weak::upgrade)
    }

    fn sync(&self, platform: &PlatformLease) -> Result<(), crate::ui_task::UiTaskRejected> {
        self.inner
            .session
            .dispatch(|| {
                crate::ui_task::post_ui(&mut cef::Task::new(SyncTask {
                    overlay: self.clone(),
                    platform: platform.clone(),
                    cef: CefObject::default(),
                }))
            })
            .unwrap_or(Ok(()))
    }

    /// Re-derives the size, creates the browser at the first size, and shows
    /// the surface — on `TID_UI`, so every acknowledgement it awaits is delivered
    /// by a thread that is not this one.
    fn sync_on_ui(&self, platform: &PlatformLease) -> Result<(), SyncError> {
        if !self.inner.session.is_active() {
            return Ok(());
        }
        let window = match platform.platform().window_owner().source().window_state() {
            Ok(window) => window,
            Err(WindowStateError::NoWindow | WindowStateError::WebOffsetUnstated) => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        let Some(size) = view_size(&window)? else {
            return Ok(());
        };
        self.ensure_browser(platform, size)
    }

    /// Create the browser once, with the view already sized: CEF reads the view
    /// rect during creation, and a zero-sized one aborts Chromium on the first
    /// navigation.
    fn ensure_browser(&self, platform: &PlatformLease, size: SurfaceSize) -> Result<(), SyncError> {
        if self.inner.client.get().is_some() {
            if let Some(client) = self.client() {
                client.apply_view_size(size)?;
            }
            return Ok(());
        }

        let application_menu = match &*self.inner.phase.lock() {
            OverlayPhase::Attached(attachment) => attachment.application_menu.clone(),
            OverlayPhase::Released => return Ok(()),
        };
        let surface = WebOverlaySurface::allocate(platform.clone())?;
        let frame_rate = *self.inner.frame_rate.lock();
        let client = Inner::new(BrowserConfig {
            session: Arc::clone(&self.inner.session),
            surface,
            input: Arc::clone(&self.inner.input),
            deferred_navigation: Arc::clone(&self.inner.deferred_navigation),
            device_profile_json: Arc::clone(&self.inner.device_profile_json),
            settings: self.inner.settings.clone(),
            paint_mode: self.inner.paint_mode,
            frame_rate,
            display: self.inner.display.clone(),
        });
        client.set_name("web");
        client.apply_view_size(size)?;
        crate::business_web::install(
            &client,
            application_menu,
            Arc::clone(&self.inner.open_client_settings),
            self.inner.page_color.clone(),
            self.inner.playback.clone(),
            self.inner.settings.clone(),
            self.inner.directories.clone(),
        );
        self.inner
            .client
            .set(Arc::downgrade(&client))
            .map_err(|_| SyncError::ClientInstalled)?;
        jfn_logging::log(
            jfn_logging::Category::Cef,
            jfn_logging::Level::Info,
            &format!(
                "CreateBrowser(web) logical={}x{} physical={}x{} scale={}",
                size.extent.logical().w,
                size.extent.logical().h,
                size.extent.physical().w,
                size.extent.physical().h,
                size.extent.scale(),
            ),
        );
        client.create("")?;
        // TID_UI does nothing further until the Shown commit has landed.
        client
            .surface()
            .set_visibility(&client.session, Visibility::Shown);
        Ok(())
    }

    /// Thread-agnostic; posts a `TID_UI` task that calls `WasHidden(hidden)`.
    ///
    /// # Errors
    /// Fails when CEF's UI thread rejects the task.
    pub fn set_hidden(&self, hidden: bool) -> Result<(), crate::ui_task::UiTaskRejected> {
        self.inner
            .session
            .dispatch(|| {
                self.client()
                    .map_or(Ok(()), |client| post_set_hidden(client, hidden))
            })
            .unwrap_or(Ok(()))
    }

    /// No-op where the platform does not drive frames itself.
    pub fn send_external_begin_frame(&self) {
        self.inner.session.dispatch(|| {
            if let Some(client) = self.client() {
                client.send_external_begin_frame();
            }
        });
    }

    /// Queue a probe using Chromium's proxy and TLS configuration.
    ///
    /// # Errors
    /// Fails when the CEF session cannot accept the operation.
    pub fn probe(&self, cycle: u64, url: Url) -> Result<(), crate::ready::ReadinessError> {
        self.post_operation(Operation::Probe { cycle, url })
    }

    /// # Errors
    /// Fails when the CEF session cannot accept the operation.
    pub fn cancel_probe(&self) -> Result<(), crate::ready::ReadinessError> {
        self.post_operation(Operation::CancelProbe)
    }

    /// Queue a navigation, retaining it until a browser exists.
    ///
    /// # Errors
    /// Fails when the CEF session cannot accept the operation.
    pub fn navigate(
        &self,
        navigation: crate::Navigation,
        url: Url,
    ) -> Result<(), crate::ready::ReadinessError> {
        self.post_operation(Operation::Navigate { navigation, url })
    }

    /// # Errors
    /// Fails when the CEF session cannot accept the operation.
    pub fn abandon(
        &self,
        navigation: crate::Navigation,
    ) -> Result<(), crate::ready::ReadinessError> {
        self.post_operation(Operation::Abandon { navigation })
    }

    fn post_operation(&self, operation: Operation) -> Result<(), crate::ready::ReadinessError> {
        let overlay = self.clone();
        crate::ready::on_cef_ready(
            &self.inner.session,
            Box::new(move || match operation {
                Operation::Probe { cycle, url } => {
                    overlay.inner.cancel_probe_on_ui();
                    let Some(platform) = overlay.inner.platform() else {
                        return;
                    };
                    let handler = Arc::clone(&overlay.inner.deferred_navigation.on_event);
                    let probe = crate::server_probe::Probe::start(
                        &overlay.inner.session,
                        platform.clone(),
                        url,
                        Box::new(move |base| {
                            handler(crate::WebEvent::ProbeFinished { cycle, base });
                        }),
                    );
                    match probe {
                        Ok(probe) => *overlay.inner.probe.lock() = Some(probe),
                        Err(e) => platform.failed(PlatformError::new("server probe", e)),
                    }
                }
                Operation::CancelProbe => overlay.inner.cancel_probe_on_ui(),
                Operation::Navigate { navigation, url } => overlay.navigate_on_ui(navigation, url),
                Operation::Abandon { navigation } => overlay.abandon_on_ui(navigation),
            }),
        )
    }

    fn navigate_on_ui(&self, navigation: crate::Navigation, url: Url) {
        if let Some(client) = self.client() {
            client.navigate(navigation, url);
        } else {
            self.inner.deferred_navigation.navigate(navigation, url);
        }
    }

    /// A matching deferred or live navigation becomes an intentional blank
    /// load; a nonmatching request changes neither live nor deferred navigation.
    fn abandon_on_ui(&self, navigation: crate::Navigation) {
        if let Some(client) = self.client() {
            client.abandon_navigation(navigation);
        } else {
            self.inner.deferred_navigation.abandon(navigation);
        }
    }

    /// Posts one `TID_UI` close and resolves once `OnBeforeClose` has fired.
    /// Awaited from a task, never from `TID_UI`.
    ///
    /// # Errors
    /// Fails on the CEF UI thread, on rejected or canceled delivery, or when
    /// browser drain exceeds the Windows shutdown deadline.
    pub async fn close(&self) -> Result<(), CloseDeliveryError> {
        // Retained overlay handles remain harmless after CefShutdown.
        if self.inner.session.is_drained() {
            return Ok(());
        }
        if CefBool::from(cef::currently_on(ThreadId::UI)) == CefBool::True {
            return Err(CloseDeliveryError::WrongThread);
        }
        let _closing = self.inner.close.lock().await;
        if self.inner.session.is_drained() {
            return Ok(());
        }
        self.inner.session.stop_dispatch().await;
        self.inner
            .session
            .drain(async {
                // The Windows main loop waits for this task. A lost close
                // callback or retained client must not strand the window.
                // Timeout leaves the session Closing so native shutdown
                // follows the same abandonment path as canceled delivery.
                let close = self.drain_browser();
                #[cfg(windows)]
                // Match the measured Windows SPI_GETWAITTOKILLTIMEOUT (5000 ms).
                let close = bounded_close(close, std::time::Duration::from_secs(5));
                close.await?;
                let released =
                    std::mem::replace(&mut *self.inner.phase.lock(), OverlayPhase::Released);
                drop(released);
                Ok(())
            })
            .await
    }

    async fn drain_browser(&self) -> Result<(), CloseDeliveryError> {
        crate::ready::stop(&self.inner.session);
        let platform = self.inner.platform().ok_or(CloseDeliveryError::Abandoned)?;
        // This barrier runs after every accepted UI task, including browser
        // creation. Looking up the client before it would miss queued creation.
        let (tx, rx) = tokio::sync::oneshot::channel();
        // The CEF task object stays on this side of the wait.
        let accepted = {
            let mut task = cef::Task::new(DrainBarrierTask {
                overlay: self.clone(),
                platform,
                sender: Arc::new(Mutex::new(Some(tx))),
                cef: CefObject::default(),
            });
            crate::ui_task::post_ui(&mut task)
        };
        accepted.map_err(|_rejected| CloseDeliveryError::PostRejected)?;
        let client = rx.await.map_err(|_| CloseDeliveryError::TaskCanceled)?;
        if let Some(client) = client {
            post_close_and_wait(client).await?;
        }
        self.inner.session.wait_for_producers().await;
        Ok(())
    }
}

/// The exclusive owner of the web overlay's platform handle.
pub(crate) struct WebOverlaySurface {
    platform: jfn_platform_abi::PlatformLease,
    handle: jfn_platform_abi::SurfaceHandle,
}

impl WebOverlaySurface {
    pub(crate) const fn platform(&self) -> &PlatformLease {
        &self.platform
    }

    pub(crate) fn allocate(
        platform: jfn_platform_abi::PlatformLease,
    ) -> Result<Arc<Self>, jfn_platform_abi::AllocError> {
        Ok(Arc::new(Self {
            handle: platform.platform().alloc_web_overlay()?,
            platform,
        }))
    }

    /// Returns once the commit carrying `visibility` has landed. The caller
    /// is `TID_UI`.
    pub(crate) fn set_visibility(
        &self,
        session: &crate::runtime::Session,
        visibility: Visibility,
    ) -> Visibility {
        let commit = self
            .platform
            .platform()
            .set_surface_visibility(self.handle, visibility);
        match commit.applied() {
            Ok(visibility) => visibility,
            Err(pending) => session.block_on(pending.acknowledged()),
        }
    }

    pub(crate) fn resize(&self, size: SurfaceSize) {
        self.platform.platform().surface_resize(self.handle, size);
    }

    pub(crate) fn present<'a>(&self, frame: PaintFrame<'a>) -> Result<Presented, PaintFrame<'a>> {
        self.platform.platform().surface_present(self.handle, frame)
    }

    pub(crate) fn popup_show(&self, at: ViewPoint, width: c_int, height: c_int) {
        self.platform
            .platform()
            .osr_popup_surface()
            .show(self.handle, at.x, at.y, width, height);
    }

    pub(crate) fn popup_hide(&self) {
        self.platform
            .platform()
            .osr_popup_surface()
            .hide(self.handle);
    }

    pub(crate) fn popup_present<'a>(
        &self,
        frame: PaintFrame<'a>,
        width: c_int,
        height: c_int,
    ) -> Result<Presented, PaintFrame<'a>> {
        self.platform
            .platform()
            .osr_popup_surface()
            .present(self.handle, frame, width, height)
    }

    #[expect(dead_code, reason = "reserved for external accelerated-paint targets")]
    pub(crate) fn window_target(&self) -> Option<WindowTarget> {
        self.platform.platform().surface_window_target(self.handle)
    }
}

impl Drop for WebOverlaySurface {
    fn drop(&mut self) {
        if let Err(e) = self.platform.platform().free_surface(self.handle) {
            self.platform
                .failed(PlatformError::new("web overlay surface release", e));
        }
    }
}

enum Operation {
    Probe {
        cycle: u64,
        url: Url,
    },
    CancelProbe,
    Navigate {
        navigation: crate::Navigation,
        url: Url,
    },
    Abandon {
        navigation: crate::Navigation,
    },
}

type DrainSender = Arc<Mutex<Option<tokio::sync::oneshot::Sender<Option<Arc<Inner>>>>>>;

#[derive(Clone)]
struct DrainBarrierTask {
    overlay: WebOverlay,
    platform: PlatformLease,
    sender: DrainSender,
    cef: CefObject<cef::sys::_cef_task_t, Self>,
}

impl cef::WrapTask for DrainBarrierTask {
    fn wrap_rc(&mut self, object: *mut cef::rc::RcImpl<cef::sys::_cef_task_t, Self>) {
        self.cef = object.into();
    }
}

impl cef::rc::Rc for DrainBarrierTask {
    fn as_base(&self) -> &cef::sys::cef_base_ref_counted_t {
        self.cef.as_base()
    }
}

impl cef::ImplTask for DrainBarrierTask {
    fn execute(&self) {
        // URL request cancellation belongs on its CEF UI thread.
        self.overlay.inner.cancel_probe_on_ui();
        let sender = self.sender.lock().take();
        if let Some(sender) = sender
            && sender.send(self.overlay.client()).is_err()
        {
            self.platform.failed(PlatformError::new(
                "web overlay close",
                CloseDeliveryError::Abandoned,
            ));
        }
    }

    fn get_raw(&self) -> *mut cef::sys::_cef_task_t {
        self.cef.raw()
    }
}

#[derive(Clone)]
struct SyncTask {
    overlay: WebOverlay,
    platform: PlatformLease,
    cef: CefObject<cef::sys::_cef_task_t, Self>,
}

impl cef::WrapTask for SyncTask {
    fn wrap_rc(&mut self, object: *mut cef::rc::RcImpl<cef::sys::_cef_task_t, Self>) {
        self.cef = object.into();
    }
}

impl cef::rc::Rc for SyncTask {
    fn as_base(&self) -> &cef::sys::cef_base_ref_counted_t {
        self.cef.as_base()
    }
}

impl cef::ImplTask for SyncTask {
    fn execute(&self) {
        if let Err(e) = self.overlay.sync_on_ui(&self.platform) {
            self.platform
                .failed(PlatformError::new("web overlay sync", e));
        }
    }

    fn get_raw(&self) -> *mut cef::sys::_cef_task_t {
        self.cef.raw()
    }
}

#[derive(Clone)]
struct SetRefreshTask {
    overlay: Weak<Overlay>,
    platform: PlatformLease,
    frame_rate: FrameRate,
    cef: CefObject<cef::sys::_cef_task_t, Self>,
}

impl cef::WrapTask for SetRefreshTask {
    fn wrap_rc(&mut self, object: *mut cef::rc::RcImpl<cef::sys::_cef_task_t, Self>) {
        self.cef = object.into();
    }
}

impl cef::rc::Rc for SetRefreshTask {
    fn as_base(&self) -> &cef::sys::cef_base_ref_counted_t {
        self.cef.as_base()
    }
}

impl cef::ImplTask for SetRefreshTask {
    fn execute(&self) {
        let Some(overlay) = self.overlay.upgrade() else {
            return;
        };
        if !overlay.session.is_active() {
            return;
        }
        *overlay.frame_rate.lock() = Some(self.frame_rate);
        if let Some(client) = overlay.client.get().and_then(Weak::upgrade)
            && let Err(e) = client.set_refresh_rate(self.frame_rate)
        {
            self.platform
                .failed(PlatformError::new("web overlay refresh rate", e));
        }
    }

    fn get_raw(&self) -> *mut cef::sys::_cef_task_t {
        self.cef.raw()
    }
}

#[cfg(test)]
mod tests {
    use super::{CloseDeliveryError, bounded_close};
    use crate::runtime::Session;
    use std::time::Duration;

    #[test]
    fn stalled_browser_close_never_confirms_drain() -> std::io::Result<()> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()?;
        let session = Session::new(rt.handle());
        assert!(session.register_overlay());
        let result =
            rt.block_on(session.drain(bounded_close(std::future::pending(), Duration::ZERO)));
        assert_eq!(result, Err(CloseDeliveryError::DrainTimedOut));
        assert!(!session.is_active());
        assert!(!session.is_drained());
        Ok(())
    }
}

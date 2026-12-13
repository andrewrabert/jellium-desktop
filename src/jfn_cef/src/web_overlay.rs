use crate::cef_object::CefObject;
pub mod size;

use std::ffi::c_int;
use std::sync::{Arc, OnceLock, Weak};

use cef::ThreadId;
use parking_lot::Mutex;

use jfn_gpu_paint::RefreshRate;
use jfn_platform_abi::Visibility;

use crate::client::{DeferredNavigation, Inner, post_close_and_wait, post_set_hidden};
use crate::frame_rate::FrameRate;
use crate::paint_scheduler::PaintMode;
use jfn_platform_abi::{PaintFrame, Presented, SurfaceSize, WindowStateError, WindowTarget};
use size::view_size;

pub struct WebOverlayConfig {
    pub on_event: crate::WebEventHandler,
    pub application_menu: crate::ApplicationMenu,
    pub frame_rate: Option<RefreshRate>,
    pub shared_textures: bool,
}

struct Overlay {
    application_menu: Mutex<Option<crate::ApplicationMenu>>,
    session: Arc<crate::runtime::Session>,
    platform: Mutex<Option<jfn_platform_abi::PlatformLease>>,
    close: tokio::sync::Mutex<()>,
    window_subscription: Mutex<Option<jfn_platform_abi::WindowSubscription>>,
    /// CEF is the sole strong authority after a creation request is accepted.
    /// Written and read on `TID_UI` only (`ensure_browser`, `SetRefreshTask`).
    client: OnceLock<Weak<Inner>>,
    deferred_navigation: Arc<DeferredNavigation>,
    /// Fixed for the process; seeds every `Inner` this overlay creates.
    paint_mode: PaintMode,
    /// The rate the next-created `Inner` is seeded with; `None` leaves CEF's
    /// default. Written and read on `TID_UI` only (`ensure_browser`,
    /// `SetRefreshTask`).
    frame_rate: Mutex<Option<FrameRate>>,
}

#[derive(Clone)]
pub struct WebOverlay {
    inner: Arc<Overlay>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum CloseDeliveryError {
    #[error("browser close cannot block the CEF UI thread")]
    WrongThread,
    #[error("CEF shutdown timed out waiting for {0}")]
    Timeout(&'static str),
    #[error("CEF rejected the TID_UI browser-close task")]
    PostRejected,
    #[error("the accepted TID_UI browser-close task was canceled")]
    TaskCanceled,
}

#[derive(Debug, thiserror::Error)]
pub enum OverlayStartError {
    #[error("the session already owns a web overlay")]
    AlreadyOwned,
    #[error("web overlay first sync: {0}")]
    Sync(#[from] crate::ui_task::UiTaskRejected),
}

#[derive(Debug, thiserror::Error)]
enum SyncError {
    #[error("window state: {0}")]
    WindowState(#[from] WindowStateError),
    #[error("size: {0}")]
    Size(#[from] jfn_platform_abi::ExtentError),
    #[error("stacking: {0}")]
    Stack(#[from] jfn_platform_abi::StackError),
    #[error("a browser client is already installed")]
    ClientInstalled,
    #[error("CreateBrowser failed")]
    Create,
    #[error("view resize: {0}")]
    Resize(#[from] crate::ui_task::UiTaskRejected),
}

/// The started overlay registry does not prolong either the overlay or its
/// CEF-owned client.
static STARTED: Mutex<Weak<Overlay>> = Mutex::new(Weak::new());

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
        let overlay = Self {
            inner: Arc::new(Overlay {
                application_menu: Mutex::new(Some(config.application_menu)),
                session: Arc::clone(&runtime.session),
                platform: Mutex::new(Some(runtime.platform_lease())),
                close: tokio::sync::Mutex::new(()),
                window_subscription: Mutex::new(None),
                client: OnceLock::new(),
                deferred_navigation: DeferredNavigation::new(),
                paint_mode: PaintMode::new(config.shared_textures),
                frame_rate: Mutex::new(config.frame_rate.map(FrameRate::from)),
            }),
        };

        let _ = overlay
            .inner
            .deferred_navigation
            .on_event
            .set(config.on_event);
        crate::web_input::install();

        *STARTED.lock() = Arc::downgrade(&overlay.inner);
        *overlay.inner.window_subscription.lock() =
            Some(jfn_platform_abi::subscribe_window_changed(sync_started));

        overlay.sync()?;
        Ok(overlay)
    }

    pub(crate) fn client(&self) -> Option<Arc<Inner>> {
        self.inner.client.get().and_then(Weak::upgrade)
    }

    fn sync(&self) -> Result<(), crate::ui_task::UiTaskRejected> {
        self.inner
            .session
            .dispatch(|| {
                crate::ui_task::post_ui(&mut cef::Task::new(SyncTask {
                    overlay: self.clone(),
                    cef: CefObject::default(),
                }))
            })
            .unwrap_or(Ok(()))
    }

    /// Re-derives the size, creates the browser at the first size, and shows
    /// the surface — on `TID_UI`, so every acknowledgement it awaits is delivered
    /// by a thread that is not this one.
    fn sync_on_ui(&self) -> Result<(), SyncError> {
        if !self.inner.session.is_active() {
            return Ok(());
        }
        let Some(platform) = self.inner.platform.lock().clone() else {
            return Ok(());
        };
        let window = match platform.platform().window_owner().source().window_state() {
            Ok(window) => window,
            Err(WindowStateError::NoWindow | WindowStateError::WebOffsetUnstated) => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        let Some(size) = view_size(&window)? else {
            return Ok(());
        };
        self.ensure_browser(size)
    }

    /// Create the browser once, with the view already sized: CEF reads the view
    /// rect during creation, and a zero-sized one aborts Chromium on the first
    /// navigation.
    fn ensure_browser(&self, size: SurfaceSize) -> Result<(), SyncError> {
        if self.inner.client.get().is_some() {
            if let Some(client) = self.client() {
                client.apply_view_size(size)?;
            }
            return Ok(());
        }

        let Some(platform) = self.inner.platform.lock().clone() else {
            return Ok(());
        };
        let Some(application_menu) = self.inner.application_menu.lock().clone() else {
            return Ok(());
        };
        let surface = WebOverlaySurface::allocate(platform)?;
        let frame_rate = *self.inner.frame_rate.lock();
        let client = Inner::new(
            Arc::clone(&self.inner.session),
            surface,
            Arc::clone(&self.inner.deferred_navigation),
            self.inner.paint_mode,
            frame_rate,
        );
        client.set_name("web");
        client.apply_view_size(size)?;
        crate::business_web::install(&client, application_menu);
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
        if !client.create("") {
            return Err(SyncError::Create);
        }
        // TID_UI does nothing further until the Shown commit has landed.
        client
            .surface()
            .set_visibility(&client.session, Visibility::Shown);
        Ok(())
    }

    /// Thread-agnostic; posts a `TID_UI` task.
    ///
    /// # Errors
    /// Fails when CEF's UI thread rejects the task.
    pub fn set_refresh_rate(
        &self,
        rate: RefreshRate,
    ) -> Result<(), crate::ui_task::UiTaskRejected> {
        self.inner
            .session
            .dispatch(|| {
                crate::ui_task::post_ui(&mut cef::Task::new(SetRefreshTask {
                    overlay: Arc::downgrade(&self.inner),
                    frame_rate: FrameRate::from(rate),
                    cef: CefObject::default(),
                }))
            })
            .unwrap_or(Ok(()))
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
    pub fn probe(&self, cycle: u64, url: &str) -> Result<(), crate::ready::ReadinessError> {
        self.post_operation(Operation::Probe {
            cycle,
            url: url.to_owned(),
        })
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
        url: &str,
    ) -> Result<(), crate::ready::ReadinessError> {
        self.post_operation(Operation::Navigate {
            navigation,
            url: url.to_owned(),
        })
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
                Operation::Probe { cycle, url } => probe(&overlay, cycle, &url),
                Operation::CancelProbe => cancel_probe_on_ui(),
                Operation::Navigate { navigation, url } => overlay.navigate_on_ui(navigation, &url),
                Operation::Abandon { navigation } => overlay.abandon_on_ui(navigation),
            }),
        )
    }

    fn navigate_on_ui(&self, navigation: crate::Navigation, url: &str) {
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

    pub fn exec_js(&self, js: &str) {
        self.inner.session.dispatch(|| {
            if let Some(client) = self.client() {
                client.exec_js(js);
            }
        });
    }

    /// Posts one `TID_UI` close and resolves once `OnBeforeClose` has fired.
    /// Awaited from a task, never from `TID_UI`.
    ///
    /// # Errors
    /// Fails when called on the CEF UI thread, when the close task is rejected
    /// or canceled, or when the close times out.
    pub async fn close(&self) -> Result<(), CloseDeliveryError> {
        // Retained overlay handles remain harmless after CefShutdown.
        if self.inner.session.is_drained() {
            return Ok(());
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        // Never wait for another closer: this also keeps a CEF UI caller from
        // blocking the very browser-close task that the other caller awaits.
        let Ok(_closing) = self.inner.close.try_lock() else {
            return Err(CloseDeliveryError::Timeout("concurrent close"));
        };
        if self.inner.session.is_drained() {
            return Ok(());
        }
        if cef::currently_on(ThreadId::UI) != 0 {
            return Err(CloseDeliveryError::WrongThread);
        }
        self.inner.session.revoke_until(deadline).await?;
        drain_and_release(&self.inner.session, &self.inner.platform, async {
            crate::ready::stop();
            self.inner.window_subscription.lock().take();
            // This barrier runs after every accepted UI task, including browser
            // creation. Looking up the client before it would miss queued creation.
            let (tx, rx) = tokio::sync::oneshot::channel();
            // The CEF task object stays on this side of the wait.
            let accepted = {
                let mut task = cef::Task::new(DrainBarrierTask {
                    overlay: self.clone(),
                    sender: Arc::new(Mutex::new(Some(tx))),
                    cef: CefObject::default(),
                });
                crate::ui_task::post_ui(&mut task).is_ok()
            };
            if !accepted {
                return Err(CloseDeliveryError::PostRejected);
            }
            let client = match self.inner.session.wait_until(deadline, rx).await {
                None => return Err(CloseDeliveryError::Timeout("drain barrier")),
                Some(Err(_)) => return Err(CloseDeliveryError::TaskCanceled),
                Some(Ok(client)) => client,
            };
            if let Some(client) = client {
                post_close_and_wait(client, deadline).await?;
            }
            self.inner.session.wait_for_producers(deadline).await?;
            let application_menu = self.inner.application_menu.lock().take();
            drop(application_menu);
            Ok(())
        })
        .await?;
        *STARTED.lock() = Weak::new();
        Ok(())
    }
}

/// Release the overlay's creation dependency only after native drain succeeds.
/// Inert clones can then survive CEF and platform shutdown without pinning them.
async fn drain_and_release<T, E>(
    session: &crate::runtime::Session,
    dependency: &Mutex<Option<T>>,
    close: impl Future<Output = Result<(), E>>,
) -> Result<(), E> {
    session
        .drain(async {
            close.await?;
            let released = dependency.lock().take();
            drop(released);
            Ok(())
        })
        .await
}

/// The exclusive owner of the web overlay's platform handle.
pub(crate) struct WebOverlaySurface {
    platform: jfn_platform_abi::PlatformLease,
    handle: jfn_platform_abi::SurfaceHandle,
}

impl WebOverlaySurface {
    pub(crate) fn platform(&self) -> &dyn jfn_platform_abi::Platform {
        self.platform.platform()
    }
    pub(crate) fn allocate(
        platform: jfn_platform_abi::PlatformLease,
    ) -> Result<Arc<Self>, jfn_platform_abi::StackError> {
        let surface = Arc::new(Self {
            handle: platform.platform().alloc_surface(
                Visibility::Hidden,
                jfn_platform_abi::SurfacePlacement::BelowTitlebar,
            ),
            platform,
        });
        let stacker: Arc<dyn jfn_platform_abi::stack::WebOverlayStacker> = surface.clone();
        jfn_platform_abi::stack::install_web_overlay_stacker(Arc::downgrade(&stacker))?;
        Ok(surface)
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

    pub(crate) fn popup_show(&self, x: c_int, y: c_int, width: c_int, height: c_int) {
        self.platform
            .platform()
            .osr_popup_surface()
            .show(self.handle, x, y, width, height);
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

impl jfn_platform_abi::stack::WebOverlayStacker for WebOverlaySurface {
    fn apply_web_overlay_stack(
        &self,
        lower: &[jfn_platform_abi::SurfaceHandle],
        upper: &[jfn_platform_abi::SurfaceHandle],
    ) -> Result<(), jfn_platform_abi::StackError> {
        let mut ordered = Vec::with_capacity(lower.len() + upper.len() + 1);
        ordered.extend_from_slice(lower);
        if !self.handle.is_none() {
            ordered.push(self.handle);
        }
        ordered.extend_from_slice(upper);
        self.platform.platform().apply_stack(&ordered)
    }
}

impl Drop for WebOverlaySurface {
    fn drop(&mut self) {
        if let Err(e) = jfn_platform_abi::stack::remove_web_overlay_stacker() {
            jfn_logging::log(
                jfn_logging::Category::Cef,
                jfn_logging::Level::Error,
                &format!("web overlay unstacking: {e}"),
            );
        }
        if !self.handle.is_none()
            && let Err(e) = self.platform.platform().free_surface(self.handle)
        {
            jfn_logging::log(
                jfn_logging::Category::Cef,
                jfn_logging::Level::Error,
                &format!("web overlay surface: {e}"),
            );
        }
    }
}

/// Hold the dispatch gate through native input calls; a cloned client must not
/// escape the gate and race native shutdown. Reentrant callbacks on the same
/// thread may safely route another input operation while this gate is held.
pub(crate) fn with_current_client<R>(f: impl FnOnce(&Inner) -> R) -> Option<R> {
    let overlay = STARTED.lock().upgrade()?;
    overlay
        .session
        .dispatch(|| {
            let client = overlay.client.get().and_then(Weak::upgrade)?;
            Some(f(&client))
        })
        .flatten()
}

fn sync_started() {
    if let Some(inner) = STARTED.lock().upgrade()
        && let Err(e) = (WebOverlay { inner }).sync()
    {
        jfn_logging::log(
            jfn_logging::Category::Cef,
            jfn_logging::Level::Error,
            &format!("web overlay sync: {e}"),
        );
    }
}

enum Operation {
    Probe {
        cycle: u64,
        url: String,
    },
    CancelProbe,
    Navigate {
        navigation: crate::Navigation,
        url: String,
    },
    Abandon {
        navigation: crate::Navigation,
    },
}

fn cancel_probe_on_ui() {
    let previous = PROBE.lock().take();
    if let Some(previous) = previous {
        previous.cancel_on_ui();
    }
}

fn probe(overlay: &WebOverlay, cycle: u64, url: &str) {
    cancel_probe_on_ui();
    let Some(handler) = overlay.inner.deferred_navigation.on_event.get().cloned() else {
        return;
    };
    let probe = crate::server_probe::Probe::start(
        &overlay.inner.session,
        url,
        Box::new(move |base| handler(crate::WebEvent::ProbeFinished { cycle, base })),
    );
    *PROBE.lock() = Some(probe);
}

/// The in-flight probe, kept alive for the length of the request it made.
static PROBE: Mutex<Option<crate::server_probe::Probe>> = Mutex::new(None);

type DrainSender = Arc<Mutex<Option<tokio::sync::oneshot::Sender<Option<Arc<Inner>>>>>>;

#[derive(Clone)]
struct DrainBarrierTask {
    overlay: WebOverlay,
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
        let probe = PROBE.lock().take();
        if let Some(probe) = probe {
            probe.cancel_on_ui();
        }
        let sender = self.sender.lock().take();
        if let Some(sender) = sender {
            let _ = sender.send(self.overlay.client());
        }
    }

    fn get_raw(&self) -> *mut cef::sys::_cef_task_t {
        self.cef.raw()
    }
}

#[derive(Clone)]
struct SyncTask {
    overlay: WebOverlay,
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
        if let Err(e) = self.overlay.sync_on_ui() {
            jfn_logging::log(
                jfn_logging::Category::Cef,
                jfn_logging::Level::Error,
                &format!("web overlay: {e}"),
            );
        }
    }

    fn get_raw(&self) -> *mut cef::sys::_cef_task_t {
        self.cef.raw()
    }
}

#[derive(Clone)]
struct SetRefreshTask {
    overlay: Weak<Overlay>,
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
            jfn_logging::log(
                jfn_logging::Category::Cef,
                jfn_logging::Level::Error,
                &format!("refresh rate: {e}"),
            );
        }
    }

    fn get_raw(&self) -> *mut cef::sys::_cef_task_t {
        self.cef.raw()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retained_closed_handle_releases_its_platform_dependency() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_time()
            .build()
            .unwrap();
        let session = crate::runtime::Session::new(rt.handle());
        assert!(session.register_overlay());
        let platform = Arc::new(());
        let observer = Arc::downgrade(&platform);
        let retained_handle = Arc::new(Mutex::new(Some(platform)));
        let closer = Arc::clone(&retained_handle);
        assert!(
            rt.block_on(drain_and_release(&session, &closer, async {
                assert!(observer.upgrade().is_some());
                assert!(!session.is_drained());
                Ok::<(), ()>(())
            }))
            .is_ok()
        );
        assert!(session.is_drained());
        assert!(retained_handle.lock().is_none());
        assert!(observer.upgrade().is_none());
    }

    #[test]
    fn failed_drain_keeps_the_platform_dependency_for_retry() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_time()
            .build()
            .unwrap();
        let session = crate::runtime::Session::new(rt.handle());
        assert!(session.register_overlay());
        let platform = Arc::new(());
        let observer = Arc::downgrade(&platform);
        let retained_handle = Mutex::new(Some(platform));
        assert_eq!(
            rt.block_on(drain_and_release(&session, &retained_handle, async {
                Err("close rejected")
            })),
            Err("close rejected")
        );
        assert!(!session.is_drained());
        assert!(observer.upgrade().is_some());
        assert!(
            rt.block_on(drain_and_release(&session, &retained_handle, async {
                Ok::<(), ()>(())
            }))
            .is_ok()
        );
        assert!(observer.upgrade().is_none());
    }
}

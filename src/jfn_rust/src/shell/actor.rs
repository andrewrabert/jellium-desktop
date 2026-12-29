//! The render actor.
//!
//! Its thread is the sole writer of the swapchain and of the `CAMetalLayer` /
//! `IDCompositionVisual` / `wl_surface` behind it. Everything else in the
//! process talks to the overlay by posting [`Input`].

use std::convert::Infallible;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use iced_core::mouse::{self, Cursor};
use iced_core::widget::{Id, Operation as _};
use iced_core::{Element, Event, Point, Size, clipboard, renderer, shell, window};
use iced_runtime::user_interface::{self, UserInterface};
use iced_widget::Widget as _;
use jfn_gpu_paint::{Acquired, Presented};
use jfn_platform_abi::{
    ExtentError, FrameSource, LogicalSize, PlatformError, PlatformLease, SurfaceHandle, Visibility,
    WindowBasis, WindowExtent, WindowPoint, WindowState, WindowStateError,
};
use jfn_playback::Shutdown;

use crate::shell::controls::{self, Direction};
use crate::shell::field::Act;
use crate::shell::fields::{Apply, Fields};

use crate::shell::chrome::Titlebar;
use crate::shell::lang::{self, Strings};
use crate::shell::modal::{Identity, Stack, Transition};
use crate::shell::paint::Painter;
use crate::shell::state::{self, ChromeInputs};
use crate::shell::theme::{self, Theme};
use crate::theme_color::ConnectScreen;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::{Notify, oneshot, watch};

pub enum Input {
    Event(Event),
    /// A selection read's text; `None` for a read that fetched nothing.
    SelectionText {
        reader: Reader,
        text: Option<String>,
    },
    /// A right press the shell overlay owns, in window coordinates.
    ContextMenu(WindowPoint),
    /// The Menu key or Shift+F10: the edit menu at the focused field's caret.
    /// With no field focused it raises nothing.
    EditMenuAtCaret,
    /// A middle press the shell overlay owns, in window coordinates.
    PrimaryPaste(WindowPoint),
    /// An edit menu's selection, for the field it named.
    EditAt {
        field: Target,
        command: jfn_input::EditCommand,
    },
}

/// Which field an edit acts on.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Target {
    /// The field holding keyboard focus, whichever it is.
    Focused,
    /// The field a menu was raised over, focused or not.
    Named(Id),
}

/// Where a selection read's text goes.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Reader {
    /// iced asked for it; it reaches the focused field as
    /// [`iced_core::clipboard::Event::Read`].
    Iced,
    /// A menu paste or a middle press asked for it; it is applied to the field
    /// it names.
    Field(Id),
}

/// When the next redraw is due, folded from every source.
///
/// Those sources are iced's `RedrawRequest`, the connection deadline, the
/// spinner's own animation while the connect screen is working, and a model
/// that changed during the pass.
///
/// The caret's blink is not among
/// them — a focused editor asks for its own next frame through the
/// `RedrawRequest` this already folds, and an unfocused one asks for nothing.
///
/// A deadline already in the past yields one immediate pass and then `None`,
/// never a zero-length wait that spins.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct Deadline(Option<Instant>);

impl Deadline {
    #[must_use]
    pub const fn none() -> Self {
        Self(None)
    }

    #[must_use]
    pub const fn at(when: Instant) -> Self {
        Self(Some(when))
    }

    #[must_use]
    pub fn merge(self, other: Self) -> Self {
        match (self.0, other.0) {
            (Some(a), Some(b)) => Self(Some(a.min(b))),
            (a, b) => Self(a.or(b)),
        }
    }

    #[must_use]
    pub fn elapsed(self, now: Instant) -> bool {
        self.0.is_some_and(|at| now >= at)
    }

    /// `None` blocks until the next posted work; `Some` is the bounded wait.
    #[must_use]
    pub fn wait_for(self, now: Instant) -> Option<Duration> {
        self.0.map(|at| at.saturating_duration_since(now))
    }
}

#[derive(Clone)]
pub struct ShellHandle {
    shutdown: Shutdown,
    input_tx: UnboundedSender<Input>,
    transition_tx: UnboundedSender<Transition>,
    web_overlay_tx: UnboundedSender<jfn_cef::WebOverlay>,
    web_event_tx: UnboundedSender<jfn_cef::WebEvent>,
    window_tx: watch::Sender<Option<WindowState>>,
    frame_requested: Arc<Notify>,
}

#[derive(Clone, Copy, Debug, thiserror::Error)]
#[error("the shell render thread has ended")]
pub struct RenderThreadEnded;

impl ShellHandle {
    pub fn open_about(&self) {
        self.deliver(&self.transition_tx, Transition::OpenAbout);
    }

    pub fn open_client_settings(&self) {
        self.deliver(&self.transition_tx, Transition::OpenClientSettings);
    }

    pub fn web_started(&self, overlay: jfn_cef::WebOverlay) {
        self.deliver(&self.web_overlay_tx, overlay);
    }

    pub fn web_event(&self, event: jfn_cef::WebEvent) {
        self.deliver(&self.web_event_tx, event);
    }

    pub(crate) fn post(&self, input: Input) {
        self.deliver(&self.input_tx, input);
    }

    pub(crate) fn frame_requested(&self) -> Arc<Notify> {
        Arc::clone(&self.frame_requested)
    }

    pub(crate) fn window(&self) -> watch::Sender<Option<WindowState>> {
        self.window_tx.clone()
    }

    fn deliver<T>(&self, requests: &UnboundedSender<T>, request: T) {
        if requests.send(request).is_err() && !self.shutdown.is_requested() {
            self.shutdown.fail(PlatformError::new(
                "shell overlay request",
                RenderThreadEnded,
            ));
        }
    }
}

/// The actor's channel, built before its thread exists. Work posted into it
/// waits in the queue the thread takes at spawn rather than being dropped.
pub struct Channel {
    shell: ShellHandle,
    input_rx: UnboundedReceiver<Input>,
    transition_rx: UnboundedReceiver<Transition>,
    web_overlay_rx: UnboundedReceiver<jfn_cef::WebOverlay>,
    web_event_rx: UnboundedReceiver<jfn_cef::WebEvent>,
    window_rx: watch::Receiver<Option<WindowState>>,
}

impl Channel {
    #[must_use]
    pub fn new(shutdown: Shutdown) -> Self {
        let (input_tx, input_rx) = unbounded_channel();
        let (transition_tx, transition_rx) = unbounded_channel();
        let (web_overlay_tx, web_overlay_rx) = unbounded_channel();
        let (web_event_tx, web_event_rx) = unbounded_channel();
        let (window_tx, window_rx) = watch::channel(None);
        Self {
            shell: ShellHandle {
                shutdown,
                input_tx,
                transition_tx,
                web_overlay_tx,
                web_event_tx,
                window_tx,
                frame_requested: Arc::new(Notify::new()),
            },
            input_rx,
            transition_rx,
            web_overlay_rx,
            web_event_rx,
            window_rx,
        }
    }

    #[must_use]
    pub fn handle(&self) -> ShellHandle {
        self.shell.clone()
    }
}

pub struct Actor {
    stop: oneshot::Sender<Infallible>,
    thread: JoinHandle<()>,
    /// Closes when the render thread's closure has ended, by return or unwind.
    exited: oneshot::Receiver<Infallible>,
}

impl Actor {
    /// Spawns the render thread. It is the sole writer of the swapchain and of
    /// the `CAMetalLayer` / `IDCompositionVisual` / `wl_surface` behind it.
    ///
    /// One pass, in order:
    ///   1. drain every queued [`Input`], blocking only when the queue is empty
    ///      and no deadline is due;
    ///   2. build the `UserInterface` from the model;
    ///   3. `update` it with the drained events followed by a
    ///      `RedrawRequested`, on which widgets commit hover, press, focus and
    ///      caret state;
    ///   4. apply every produced message, and every event `update` reported
    ///      ignored, to the model;
    ///   5. if that changed the model, or `update` returned `State::Outdated`,
    ///      begin the next pass immediately and draw nothing this one;
    ///   6. otherwise acquire a frame, draw into it and present it. A hidden
    ///      overlay, or a swapchain with no frame to give, draws nothing.
    ///
    /// A pass that changed the model re-applies focus to
    /// [`Connect::focus_target`] before drawing, so the URL field keeps its
    /// caret across a window resize and across an Escape the editor consumed as
    /// an unfocus.
    ///
    /// The thread waits for [`crate::shell::Fonts::ready`] before its first draw and
    /// never again.
    ///
    /// # Errors
    ///
    /// Returns a [`crate::shell::StartError`] when the runtime or the thread
    /// cannot be created.
    pub fn spawn(
        surface: SurfaceHandle,
        channel: Channel,
        gpu: Arc<jfn_gpu_paint::Surfaces>,
        application: crate::shell::Application,
        platform: PlatformLease,
        on_ready: oneshot::Sender<Result<(), LoopStartError>>,
    ) -> Result<Self, crate::shell::StartError> {
        let (stop, stopped) = oneshot::channel();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()?;
        let (exit, exited) = oneshot::channel();
        let thread = std::thread::Builder::new()
            .name("jfn-shell".to_owned())
            .spawn(move || {
                // Dropped last, after the lease and the runtime.
                let _exit = exit;
                let platform = platform;
                let runtime = runtime;
                let ran = catch_unwind(AssertUnwindSafe(|| {
                    runtime.block_on(run(
                        surface,
                        &gpu,
                        channel,
                        stopped,
                        application,
                        &platform,
                        on_ready,
                    ));
                }));
                if let Err(panic) = ran {
                    platform.failed(PlatformError::new("shell overlay", RenderThreadPanicked));
                    resume_unwind(panic);
                }
            })?;
        Ok(Self {
            stop,
            thread,
            exited,
        })
    }

    /// Requests shutdown and confirms termination, including TLS destructors.
    ///
    /// # Errors
    ///
    /// Returns [`RenderThreadPanicked`] when the render thread unwound.
    pub async fn join(self) -> Result<(), RenderThreadPanicked> {
        drop(self.stop);
        match self.exited.await {
            Ok(never) => match never {},
            Err(_closed) => self.thread.join().map_err(|_panic| RenderThreadPanicked),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("the shell render thread panicked")]
pub struct RenderThreadPanicked;

/// A key ignored by the focused widget that the modal layer handles.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum IgnoredKey {
    Escape,
    Focus(Direction),
}

/// Escape reaches any occupied modal. Tab and Shift-Tab cycle through the
/// combined overlay's tabs and the active tab's controls.
fn ignored_key(model: &Model, event: &Event) -> Option<IgnoredKey> {
    use iced_core::keyboard::{self, Key, key::Named};
    let Event::Keyboard(keyboard::Event::KeyPressed { key, modifiers, .. }) = event else {
        return None;
    };
    match key.as_ref() {
        Key::Named(Named::Escape) if model.stack.occupied() => Some(IgnoredKey::Escape),
        Key::Named(Named::Tab) if model.stack.identity() == Some(Identity::SettingsOverlay) => {
            Some(IgnoredKey::Focus(if modifiers.shift() {
                Direction::Backward
            } else {
                Direction::Forward
            }))
        }
        _ => None,
    }
}

fn focus_after_rebuild(
    previous_identity: Option<Identity>,
    identity: Option<Identity>,
    previous_tab: Option<crate::shell::settings_overlay::Tab>,
    tab: Option<crate::shell::settings_overlay::Tab>,
    initial: Option<Id>,
) -> Option<Id> {
    if previous_identity != identity || previous_tab != tab {
        initial
    } else {
        None
    }
}

#[derive(Clone, Debug)]
enum Message {
    Modal(crate::shell::modal::Message),
    Chrome(crate::shell::chrome::Message),
}

pub struct Model {
    platform: PlatformLease,
    shutdown: Shutdown,
    strings: Strings,
    connection: crate::connection::Connection,
    stack: Stack,
    screen: crate::connection::Screen,
    titlebar: Titlebar,
    inputs: ChromeInputs,
    web_top: std::ffi::c_int,
    basis: WindowBasis,
    theme: Theme,
}

impl Model {
    const fn titlebar_shown(&self) -> bool {
        state::titlebar_shown(self.web_top, self.inputs)
    }

    /// The modal stack's own view, then the titlebar, then nothing.
    fn view(&self) -> Element<'_, Message, Theme, iced_wgpu::Renderer> {
        if self.stack.occupied() {
            return self.stack.view(&self.screen).map(Message::Modal).boxed();
        }
        if self.titlebar_shown() {
            return self.titlebar.view().map(Message::Chrome).boxed();
        }
        iced_widget::space::horizontal().boxed()
    }

    fn advance(&mut self, now: Instant) {
        self.transition(Transition::Tick(now));
        // Derive the modal view from the actor-owned connection.
        self.screen = self.connection.screen();
        self.stack.reconcile(&self.screen);
        self.theme.backdrop = self.backdrop();
    }

    fn transition(&mut self, transition: Transition) {
        self.stack.update(transition, &mut self.connection);
        self.flush_connection();
    }

    fn flush_connection(&mut self) {
        match self.connection.flush_requests() {
            Ok(()) => {}
            Err(jfn_cef::WebOperationError::Stopped) if self.shutdown.is_requested() => {}
            Err(error) => self
                .platform
                .failed(PlatformError::new("web connection operation", error)),
        }
    }

    fn update(&mut self, message: Message) {
        match message {
            Message::Modal(m) => self.transition(Transition::Message(m)),
            Message::Chrome(m) => self.titlebar.update(m),
        }
    }

    fn apply_message_batch(&mut self, messages: Vec<Message>) {
        for message in settings_overlay_dismiss_last(messages) {
            self.update(message);
        }
    }

    /// The open modal's backdrop; fully transparent when none is open, so
    /// jellyfin-web shows through everywhere no widget draws.
    fn backdrop(&self) -> iced_core::Color {
        self.stack.backdrop(&self.screen)
    }

    /// When the model next needs a frame on its own.
    fn deadline(&self) -> Deadline {
        self.stack.deadline(&self.screen)
    }

    /// What this model asks the overlay surface to be.
    const fn visibility(&self) -> Visibility {
        Visibility::shown(state::overlay_visible(
            self.stack.occupied(),
            self.titlebar_shown(),
        ))
    }
}

fn settings_overlay_dismiss_last(messages: Vec<Message>) -> Vec<Message> {
    let (mut ordinary, dismissals): (Vec<_>, Vec<_>) = messages.into_iter().partition(|message| {
        !matches!(
            message,
            Message::Modal(crate::shell::modal::Message::SettingsOverlay(
                crate::shell::settings_overlay::Message::Dismiss
                    | crate::shell::settings_overlay::Message::Settings(
                        crate::shell::settings::Message::ResetSavedServer
                    )
            ))
        )
    });
    ordinary.extend(dismissals);
    ordinary
}

type Ui<'a> = UserInterface<'a, Message, Theme, iced_wgpu::Renderer>;

/// Focus bookkeeping that outlives a rebuilt widget tree. A changed modal gets
/// its own initial target.
#[derive(Default)]
struct FocusMemory {
    modal_identity: Option<Identity>,
    modal_tab: Option<crate::shell::settings_overlay::Tab>,
    pending_move: Option<Direction>,
    settings_chain: Option<Box<dyn iced_core::widget::Operation>>,
}

/// What a rebuilt tree has to be told about focus before it takes events.
struct FocusPlan {
    target: Option<Id>,
    restoration: Option<crate::shell::settings_overlay::Restoration>,
}

impl FocusMemory {
    /// Decides the focus for the tree about to be built and records the modal
    /// it was decided for.
    fn plan(&mut self, model: &mut Model) -> FocusPlan {
        let identity = model.stack.identity();
        let restoration = model.stack.settings_overlay_mut().and_then(|overlay| {
            if overlay.active() == crate::shell::settings_overlay::Tab::Settings {
                overlay.take_restoration()
            } else {
                None
            }
        });
        let tab = model.stack.active_settings_tab();
        let target = focus_after_rebuild(
            self.modal_identity,
            identity,
            self.modal_tab,
            tab,
            model.stack.initial_focus(&model.screen),
        );
        self.modal_identity = identity;
        self.modal_tab = tab;
        FocusPlan {
            target,
            restoration,
        }
    }

    /// Applies the plan, the settings focus chain a previous pass left, and a
    /// pending focus move. Returns true when the move left a chain to finish
    /// on the next pass.
    fn apply(&mut self, ui: &mut Ui<'_>, renderer: &iced_wgpu::Renderer, plan: FocusPlan) -> bool {
        if let Some(id) = plan.target {
            ui.operate(
                renderer,
                &mut iced_core::widget::operation::focusable::focus::<()>(id),
            );
        }
        if self.modal_identity == Some(Identity::SettingsOverlay)
            && let Some(mut operation) = self.settings_chain.take()
        {
            operate_all(ui, renderer, &mut *operation);
        } else if self.modal_identity != Some(Identity::SettingsOverlay) {
            self.settings_chain = None;
        }
        if let Some(restoration) = plan.restoration {
            if let Some(focus) = restoration.focus {
                ui.operate(
                    renderer,
                    &mut iced_core::widget::operation::focusable::focus::<()>(focus),
                );
            }
            ui.operate(
                renderer,
                &mut controls::restore_scroll(
                    crate::shell::settings::SETTINGS_SCROLL,
                    restoration.scroll,
                ),
            );
        }
        let mut chained = false;
        if let Some(direction) = self.pending_move.take() {
            let mut movement =
                controls::move_focus(crate::shell::settings::SETTINGS_SCROLL, direction);
            ui.operate(renderer, &mut movement);
            if let iced_core::widget::operation::Outcome::Chain(operation) = movement.finish() {
                self.settings_chain = Some(operation);
                chained = true;
            }
        }
        chained
    }
}

/// What `update` left behind for the rest of the pass.
struct Updated {
    messages: Vec<Message>,
    /// Events the focused widget ignored, offered to the open modal.
    ignored: Vec<Event>,
    outdated: bool,
    interaction: mouse::Interaction,
    redraw: Deadline,
}

/// The render loop's state between passes.
struct Loop {
    actions: crate::shell::ApplicationActions,
    surface: SurfaceHandle,
    shell: ShellHandle,
    router: Arc<jfn_input::Router>,
    input_rx: UnboundedReceiver<Input>,
    transition_rx: UnboundedReceiver<Transition>,
    web_overlay_rx: UnboundedReceiver<jfn_cef::WebOverlay>,
    web_event_rx: UnboundedReceiver<jfn_cef::WebEvent>,
    window_rx: watch::Receiver<Option<WindowState>>,
    chrome_rx: watch::Receiver<ChromeInputs>,
    theme_color: watch::Receiver<jfn_color::Rgb>,
    connect_screen: watch::Sender<ConnectScreen>,
    painter: Painter,
    model: Model,
    events: Vec<Event>,
    cursor: Cursor,
    waker: shell::Waker,
    redraw: Redraw,
    current: WindowExtent,
    focus: FocusMemory,
    pending: Deadline,
    /// Set by a pass that left the model unsettled: the next one starts
    /// without waiting and draws nothing until it does settle.
    immediate: bool,
    /// Edits waiting for a widget tree to apply them to, and the requests
    /// that need one to resolve against.
    queued: Vec<Apply>,
    deferred: Vec<Deferred>,
    /// The primary selection this process last published, so an unchanged
    /// selection does not re-take the selection every pass.
    last_primary: Option<(Id, u64)>,
    fonts: crate::shell::Fonts,
    /// The first draw waits for the bundled font; every later one does not.
    drew_nothing_yet: bool,
}

/// The render thread's body, run to completion on that thread's private
/// runtime: every wait of the loop is an await here.
async fn run(
    surface: SurfaceHandle,
    gpu: &Arc<jfn_gpu_paint::Surfaces>,
    channel: Channel,
    mut stopped: oneshot::Receiver<Infallible>,
    application: crate::shell::Application,
    platform: &PlatformLease,
    on_ready: oneshot::Sender<Result<(), LoopStartError>>,
) {
    let target = tokio::select! {
        biased;
        _ = &mut stopped => return,
        target = window_target(platform, surface, &channel.shell.frame_requested) => target,
    };
    let router = Arc::clone(&application.router);
    match Loop::start(surface, gpu, channel, target, application, platform).await {
        Ok(mut state) => {
            if on_ready.send(Ok(())).is_err() {
                return;
            }
            state.immediate = true;
            state.run(stopped).await;
        }
        Err(error) => {
            crate::shell::publish_no_overlay(platform, &router);
            if let Err(Err(unobserved)) = on_ready.send(Err(error)) {
                platform.failed(PlatformError::new("shell renderer", unobserved));
            }
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum LoopStartError {
    #[error("window extent: {0}")]
    Extent(#[from] ExtentError),
    #[error("window state: {0}")]
    WindowState(#[source] WindowStateError),
    #[error("system locale: {0}")]
    Locale(#[source] std::env::VarError),
    #[error("swapchain creation failed: {0}")]
    Painter(#[source] jfn_gpu_paint::SurfaceLost),
}

impl Loop {
    /// Brings the swapchain up at the window's current extent.
    async fn start(
        surface: SurfaceHandle,
        gpu: &Arc<jfn_gpu_paint::Surfaces>,
        channel: Channel,
        target: jfn_gpu_paint::WindowTarget,
        application: crate::shell::Application,
        platform: &PlatformLease,
    ) -> Result<Self, LoopStartError> {
        let crate::shell::Application {
            metadata,
            actions,
            mut theme_color,
            connect_screen,
            mut chrome,
            router,
            window_changes: _,
            settings,
            directories,
            fonts,
        } = application;
        let Channel {
            shell,
            input_rx,
            transition_rx,
            web_overlay_rx,
            web_event_rx,
            window_rx,
        } = channel;
        let chrome_background = theme::from_rgb(*theme_color.borrow_and_update());
        let locale = lang::system_locale().map_err(LoopStartError::Locale)?;
        let strings = lang::strings_for(&locale);
        let (extent, web_top, basis) = initial_window(platform)?;
        let wake = {
            let frame_requested = shell.frame_requested();
            Arc::new(move || {
                frame_requested.notify_one();
            }) as Arc<dyn Fn() + Send + Sync>
        };
        let mut painter = Painter::new(gpu, target, extent, Arc::clone(&wake))
            .map_err(LoopStartError::Painter)?;
        let server_url = settings.read(|settings| settings.server_url().to_owned());
        let connection = crate::connection::Connection::new(server_url, settings.clone());
        let model = Model {
            platform: platform.clone(),
            shutdown: shell.shutdown.clone(),
            stack: Stack::empty(
                metadata,
                platform.clone(),
                strings,
                gpu.refresh().clone(),
                settings,
                directories,
            ),
            strings,
            screen: connection.screen(),
            connection,
            titlebar: Titlebar::new(platform.clone(), shell.shutdown.clone()),
            inputs: *chrome.borrow_and_update(),
            web_top,
            basis,
            theme: Theme {
                chrome_background,
                ..Theme::default()
            },
        };
        let waker = shell::Waker::new({
            let wake = Arc::clone(&wake);
            move || wake()
        });
        publish(&router, &model);
        apply_visibility(&mut painter, surface, &model).await;
        let redraw = Redraw(shell.frame_requested());
        Ok(Self {
            actions,
            surface,
            shell,
            router,
            input_rx,
            transition_rx,
            web_overlay_rx,
            web_event_rx,
            window_rx,
            chrome_rx: chrome,
            theme_color,
            connect_screen,
            painter,
            model,
            events: Vec::new(),
            cursor: Cursor::Unavailable,
            waker,
            redraw,
            current: extent,
            focus: FocusMemory::default(),
            pending: Deadline::none(),
            immediate: false,
            queued: Vec::new(),
            deferred: Vec::new(),
            last_primary: None,
            fonts,
            drew_nothing_yet: true,
        })
    }

    async fn run(mut self, mut stopped: oneshot::Receiver<Infallible>) {
        loop {
            let mut deadline = if self.immediate {
                Deadline::at(Instant::now())
            } else {
                self.pending.merge(self.model.deadline())
            };
            loop {
                let wait = deadline.wait_for(Instant::now());
                let due = async move {
                    match wait {
                        Some(Duration::ZERO) => {}
                        Some(timeout) => tokio::time::sleep(timeout).await,
                        None => std::future::pending().await,
                    }
                };
                tokio::select! {
                    biased;
                    _ = &mut stopped => return,
                    Some(input) = self.input_rx.recv() => self.absorb(input),
                    Some(transition) = self.transition_rx.recv() => {
                        self.model.transition(transition);
                    }
                    Some(overlay) = self.web_overlay_rx.recv() => {
                        self.model.connection.attach(overlay);
                        self.model.flush_connection();
                    }
                    Some(event) = self.web_event_rx.recv() => {
                        let connection = &mut self.model.connection;
                        match event {
                            jfn_cef::WebEvent::ProbeFinished { cycle, base } => match base {
                                Some(base) => {
                                    if let Err(error) = connection.probe_resolved(cycle, base) {
                                        self.model
                                            .platform
                                            .failed(PlatformError::new("server setting", error));
                                    }
                                }
                                None => connection.probe_failed(cycle),
                            },
                            jfn_cef::WebEvent::NavigationFailed(navigation) => {
                                connection.navigation_failed(navigation);
                            }
                            jfn_cef::WebEvent::FramePresented(presented) => {
                                connection.frame_presented(presented, &self.connect_screen);
                            }
                        }
                        self.model.flush_connection();
                    }
                    Ok(()) = self.window_rx.changed() => {
                        let window = *self.window_rx.borrow_and_update();
                        if let Some(window) = window {
                            self.model.web_top = window.web_top;
                            self.model.basis = window.basis;
                            if window.extent != self.current {
                                self.painter.resize(window.extent);
                                self.current = window.extent;
                            }
                        }
                    }
                    Ok(()) = self.chrome_rx.changed() => {
                        self.model.inputs = *self.chrome_rx.borrow_and_update();
                    }
                    Ok(()) = self.theme_color.changed() => {
                        let color = *self.theme_color.borrow_and_update();
                        self.model.theme.chrome_background = theme::from_rgb(color);
                    }
                    () = self.shell.frame_requested.notified() => {}
                    () = due => break,
                }
                deadline = Deadline::at(Instant::now());
            }
            self.pending = Deadline::none();
            self.immediate = false;
            self.pass().await;
        }
    }

    /// Folds one input into the state the next pass builds from.
    fn absorb(&mut self, input: Input) {
        match input {
            Input::Event(event) => {
                if let Event::Mouse(mouse::Event::CursorMoved { position }) = event {
                    self.cursor = Cursor::Available(position);
                }
                if matches!(event, Event::Mouse(mouse::Event::CursorLeft)) {
                    self.cursor = Cursor::Unavailable;
                }
                self.events.push(event);
            }
            Input::SelectionText { reader, text } => match (reader, text) {
                (Reader::Iced, Some(text)) => {
                    self.events
                        .push(Event::Clipboard(clipboard::Event::Read(Ok(Arc::new(
                            clipboard::Content::Text(text),
                        )))));
                }
                (Reader::Field(id), Some(text)) => {
                    self.queued.push(Apply::act(id, Act::Paste(text)));
                }
                (_, None) => {}
            },
            Input::ContextMenu(p) => self.deferred.push(Deferred::ContextMenu(p)),
            Input::EditMenuAtCaret => self.deferred.push(Deferred::EditMenuAtCaret),
            Input::PrimaryPaste(p) => self.deferred.push(Deferred::PrimaryPaste(p)),
            Input::EditAt { field, command } => {
                self.deferred.push(Deferred::Edit(field, command));
            }
        }
    }

    /// One pass: rebuild the tree, update it with the drained events, and
    /// either draw the settled result or fold the changes back into the model
    /// for an immediate next pass.
    async fn pass(&mut self) {
        self.model.advance(Instant::now());
        self.pending = self.pending.merge(
            self.model
                .connection
                .deadline()
                .map_or_else(Deadline::none, Deadline::at),
        );
        let plan = self.focus.plan(&mut self.model);

        let this = &mut *self;
        let model = &this.model;
        let painter = &mut this.painter;
        let mut ui = painter.build(
            model.view(),
            Size::new(
                this.current.logical().w as f32,
                this.current.logical().h as f32,
            ),
        );
        if this.focus.apply(&mut ui, painter.renderer(), plan) {
            this.immediate = true;
        }
        resolve_deferred(
            &mut ui,
            painter,
            model,
            &mut this.deferred,
            &mut this.queued,
            &this.shell,
            &this.actions,
        );
        let retained_settings = retained_settings(&mut ui, painter, model);

        let updated = update_ui(
            &mut ui,
            painter,
            &mut this.events,
            this.cursor,
            &this.waker,
            &this.shell,
            &model.platform,
        );
        this.pending = this.pending.merge(updated.redraw);
        publish_settled(
            &mut ui,
            painter.renderer(),
            &mut this.last_primary,
            &model.platform,
            &this.router,
        );
        crate::shell::router_sink::set_interaction(&this.router, updated.interaction);

        // Asked while the widget tree still borrows the model, because applying
        // any of it has to wait until the tree is gone.
        let settled = updated.messages.is_empty()
            && !updated
                .ignored
                .iter()
                .any(|event| ignored_key(model, event).is_some())
            && !updated.outdated;

        if settled {
            if this.drew_nothing_yet {
                this.drew_nothing_yet = false;
                // The fontdb scan is paid on the warm-up thread, not here, and
                // no paragraph caches against a fallback family.
                if let Err(error) = this.fonts.ready().await {
                    model
                        .platform
                        .failed(PlatformError::new("shell overlay text", error));
                    return;
                }
            }
            match paint(
                painter,
                this.surface,
                &mut ui,
                model,
                this.cursor,
                &this.redraw,
            )
            .await
            {
                Ok(Painted::Deferred(retry_at)) => {
                    this.pending = this.pending.merge(Deadline::at(retry_at));
                }
                Ok(Painted::Shown(_) | Painted::Hidden | Painted::Requested) => {}
                Err(error) => {
                    model
                        .platform
                        .failed(PlatformError::new("shell overlay frame", error));
                    return;
                }
            }
        }
        painter.retain(ui);
        if let Some((focus, offset)) = retained_settings
            && let Some(overlay) = this.model.stack.settings_overlay_mut()
        {
            overlay.retain_settings_state(focus, offset);
        }
        if settled {
            publish(&this.router, &this.model);
            return;
        }

        this.fold(updated).await;
    }

    async fn fold(&mut self, updated: Updated) {
        self.model.apply_message_batch(updated.messages);
        for event in &updated.ignored {
            match ignored_key(&self.model, event) {
                Some(IgnoredKey::Escape) => self.model.transition(Transition::Escape),
                Some(IgnoredKey::Focus(direction)) => self.focus.pending_move = Some(direction),
                None => {}
            }
        }
        self.immediate = true;
        publish(&self.router, &self.model);
        apply_visibility(&mut self.painter, self.surface, &self.model).await;
    }
}

/// Resolves the requests that waited for a widget tree, applies the queued
/// edits, and opens the edit menu if one was requested.
fn resolve_deferred(
    ui: &mut Ui<'_>,
    painter: &mut Painter,
    model: &Model,
    deferred: &mut Vec<Deferred>,
    queued: &mut Vec<Apply>,
    shell: &ShellHandle,
    actions: &crate::shell::ApplicationActions,
) {
    let fields = Fields::collect(ui, painter.renderer());
    let mut menu_anchor = None;
    for request in deferred.drain(..) {
        match request {
            Deferred::ContextMenu(p) => {
                let raised = raise_menu(
                    &fields,
                    p,
                    model.basis,
                    queued,
                    model.stack.identity() == Some(Identity::SettingsOverlay),
                    actions,
                    &model.platform,
                );
                menu_anchor = menu_anchor.or(raised);
            }
            Deferred::EditMenuAtCaret => {
                menu_anchor = menu_anchor.or_else(|| {
                    fields.focused().map(|f| {
                        WindowPoint::from_window(f64::from(f.caret.x), f64::from(f.caret.y))
                    })
                });
            }
            Deferred::PrimaryPaste(p) => {
                if let Some(field) = fields.at(point(p)) {
                    read_primary(
                        &model.platform,
                        shell.clone(),
                        Reader::Field(field.id.clone()),
                    );
                }
            }
            Deferred::Edit(target, command) => {
                queue_edit(&fields, &target, command, queued, shell, &model.platform);
            }
        }
    }
    for text in apply_queued(ui, painter.renderer(), queued) {
        if let Err(error) = model.platform.platform().clipboard_write_text(&text) {
            model.platform.failed(error);
        }
    }
    if let Some(anchor) = menu_anchor {
        let raised = Fields::collect(ui, painter.renderer());
        if let Some(field) = raised.at(point(anchor)) {
            report_menu(
                &model.platform,
                "edit menu",
                crate::shell::menu::open_edit(
                    &model.platform,
                    shell.clone(),
                    field,
                    anchor,
                    model.basis,
                    &model.strings,
                ),
            );
        }
    }
}

/// The Settings tab's focus and scroll offset, read before `update` so the
/// overlay can keep them across a rebuild.
fn retained_settings(
    ui: &mut Ui<'_>,
    painter: &mut Painter,
    model: &Model,
) -> Option<(
    Option<Id>,
    iced_core::widget::operation::scrollable::AbsoluteOffset,
)> {
    if model.stack.active_settings_tab() != Some(crate::shell::settings_overlay::Tab::Settings) {
        return None;
    }
    let mut focused = controls::focused_id();
    ui.operate(painter.renderer(), &mut focused);
    let mut offset = controls::scroll_offset(crate::shell::settings::SETTINGS_SCROLL);
    ui.operate(painter.renderer(), &mut offset);
    offset.get().map(|offset| (focused.get(), offset))
}

/// Runs `update` with the drained events followed by a `RedrawRequested`, on
/// which widgets commit hover, press, focus and caret state. Then services the
/// clipboard traffic `update` produced.
fn update_ui(
    ui: &mut Ui<'_>,
    painter: &mut Painter,
    events: &mut Vec<Event>,
    cursor: Cursor,
    waker: &shell::Waker,
    shell: &ShellHandle,
    platform: &PlatformLease,
) -> Updated {
    events.push(Event::Window(
        window::Event::RedrawRequested(Instant::now()),
    ));
    let mut bus = shell::Bus::new();
    let (state, statuses) = ui.update(
        &window::Headless,
        waker,
        events,
        cursor,
        painter.renderer(),
        &mut bus,
    );
    // The focused widget sees every event first; only what iced ignored is
    // offered to the open modal.
    let ignored: Vec<Event> = events
        .iter()
        .zip(statuses)
        .filter(|(_, status)| *status == iced_core::event::Status::Ignored)
        .map(|(event, _)| event.clone())
        .collect();
    events.clear();

    let messages: Vec<Message> = bus.drain().map(|(message, _receipt)| message).collect();
    let (interaction, redraw) = match &state {
        user_interface::State::Updated {
            mouse_interaction,
            redraw_request,
            ..
        } => (
            *mouse_interaction,
            match redraw_request {
                window::RedrawRequest::NextFrame => Deadline::at(Instant::now()),
                window::RedrawRequest::At(at) => Deadline::at(*at),
                window::RedrawRequest::Wait => Deadline::none(),
            },
        ),
        user_interface::State::Outdated => (mouse::Interaction::None, Deadline::none()),
    };
    if let user_interface::State::Updated { clipboard, .. } = &state {
        if let Some(clipboard::Content::Text(text)) = &clipboard.write
            && let Err(error) = platform.platform().clipboard_write_text(text)
        {
            platform.failed(error);
        }
        if clipboard.reads.contains(&clipboard::Kind::Text) {
            read_clipboard(platform, shell.clone(), Reader::Iced);
        }
    }
    Updated {
        messages,
        ignored,
        outdated: matches!(state, user_interface::State::Outdated),
        interaction,
        redraw,
    }
}

/// What one settled pass did.
enum Painted {
    /// The frame it drew reached the surface's commit stream.
    Shown(Presented),
    /// It drew nothing, and the commit that hid the surface landed.
    Hidden,
    /// The swapchain had no frame; the next pass is due at this instant.
    Deferred(Instant),
    /// The swapchain had no frame and the display reports no refresh interval;
    /// the wake was requested from the overlay's own frame source.
    Requested,
}

/// The shell overlay's frame source: `request_frame` wakes the render loop.
struct Redraw(Arc<Notify>);

impl FrameSource for Redraw {
    fn request_frame(&self) {
        self.0.notify_one();
    }
}

/// Draws and commits one settled pass. A shown overlay acquires the frame it
/// draws into and presents it; a hidden or deferred one acquires nothing and
/// draws nothing.
///
/// Hidden, the widget tree still updates and nothing is presented: a present
/// against a surface that is not on screen blocks the thread inside the
/// compositor's FIFO queue.
async fn paint(
    painter: &mut Painter,
    surface: SurfaceHandle,
    ui: &mut UserInterface<'_, Message, Theme, iced_wgpu::Renderer>,
    model: &Model,
    cursor: Cursor,
    redraw: &Redraw,
) -> Result<Painted, jfn_gpu_paint::SurfaceLost> {
    Ok(match apply_visibility(painter, surface, model).await {
        Visibility::Hidden => Painted::Hidden,
        Visibility::Shown => match painter.acquire()? {
            Acquired::Deferred(deferred) => deferred.retry_at().map_or_else(
                || {
                    redraw.request_frame();
                    Painted::Requested
                },
                Painted::Deferred,
            ),
            Acquired::Frame(frame) => {
                ui.draw(
                    painter.renderer(),
                    &model.theme,
                    &renderer::Style::default(),
                    cursor,
                );
                Painted::Shown(painter.present(frame))
            }
        },
    })
}

/// A request that needs a widget tree to resolve against, held until the pass
/// has built one.
enum Deferred {
    ContextMenu(WindowPoint),
    EditMenuAtCaret,
    PrimaryPaste(WindowPoint),
    Edit(Target, jfn_input::EditCommand),
}

/// Applies every pass of a chained widget operation.
fn operate_all<'a, Message: 'a>(
    ui: &mut UserInterface<'a, Message, Theme, iced_wgpu::Renderer>,
    renderer: &iced_wgpu::Renderer,
    operation: &mut dyn iced_core::widget::Operation,
) {
    ui.operate(renderer, operation);
    let mut outcome = operation.finish();
    while let iced_core::widget::operation::Outcome::Chain(mut next) = outcome {
        ui.operate(renderer, &mut *next);
        outcome = next.finish();
    }
}

/// Applies every queued [`Apply`] and returns what `Cut` and `Copy` produced,
/// in order.
fn apply_queued<'a, Message: 'a>(
    ui: &mut UserInterface<'a, Message, Theme, iced_wgpu::Renderer>,
    renderer: &iced_wgpu::Renderer,
    queued: &mut Vec<Apply>,
) -> Vec<String> {
    let mut produced = Vec::new();
    for mut apply in queued.drain(..) {
        ui.operate(renderer, &mut apply);
        if let Some(text) = apply.produced() {
            produced.push(text.to_owned());
        }
    }
    produced
}

/// Queues the act for `command` on `target`. `Paste` requests a clipboard
/// read instead.
fn queue_edit(
    fields: &Fields,
    target: &Target,
    command: jfn_input::EditCommand,
    queued: &mut Vec<Apply>,
    shell: &ShellHandle,
    platform: &PlatformLease,
) {
    use jfn_input::EditCommand as E;
    let field = match target {
        Target::Focused => fields.focused(),
        Target::Named(id) => fields.named(id),
    };
    let Some(field) = field else {
        return;
    };
    let id = field.id.clone();
    let act = match command {
        E::Undo => Act::Undo,
        E::Redo => Act::Redo,
        E::Cut => Act::Cut,
        E::Copy => Act::Copy,
        E::SelectAll => Act::SelectAll,
        E::Paste => {
            read_clipboard(platform, shell.clone(), Reader::Field(id));
            return;
        }
    };
    queued.push(Apply::act(id, act));
}

/// Requests the OS clipboard's text; the reply arrives as
/// [`Input::SelectionText`].
fn read_clipboard(platform: &PlatformLease, shell: ShellHandle, reader: Reader) {
    match platform.platform().clipboard_read_text_async() {
        Ok(rx) => {
            tokio::spawn(async move {
                let text = rx.await.ok().flatten();
                shell.post(Input::SelectionText { reader, text });
            });
        }
        Err(error) => platform.failed(error),
    }
}

/// Requests the primary selection's text, replying `None` on a backend that
/// serves none.
fn read_primary(platform: &PlatformLease, shell: ShellHandle, reader: Reader) {
    let Some(primary) = platform.platform().primary_selection() else {
        shell.post(Input::SelectionText { reader, text: None });
        return;
    };
    match primary.read_text_async() {
        Ok(rx) => {
            tokio::spawn(async move {
                let text = rx.await.ok().flatten();
                shell.post(Input::SelectionText { reader, text });
            });
        }
        Err(error) => platform.failed(error),
    }
}

/// Writes the focused field's selection to the primary selection whenever the
/// selection changed and is not empty; a selection replaced by an identical
/// one is a change, and a backend that serves none writes nothing.
/// Publishes what the settled tree reports about its fields — the primary
/// selection and the focused field's edit state.
fn publish_settled(
    ui: &mut Ui<'_>,
    renderer: &iced_wgpu::Renderer,
    last_primary: &mut Option<(Id, u64)>,
    platform: &PlatformLease,
    router: &jfn_input::Router,
) {
    let fields = Fields::collect(ui, renderer);
    publish_primary(&fields, last_primary, platform);
    router.publish_field_edit(fields.focused().map(|field| field.edit));
}

fn publish_primary(fields: &Fields, last: &mut Option<(Id, u64)>, platform: &PlatformLease) {
    let Some(primary) = platform.platform().primary_selection() else {
        return;
    };
    let Some(field) = fields.focused() else {
        return;
    };
    let mark = (field.id.clone(), field.selection_generation);
    if last.as_ref() == Some(&mark) {
        return;
    }
    *last = Some(mark);
    let Some(text) = &field.selection else {
        return;
    };
    if let Err(error) = primary.write_text(text) {
        platform.failed(error);
    }
}

/// The menu a right press raises: the edit menu over a shell field, with the
/// focus and the caret act ADR 0012 gives the backend queued first, and the app
/// menu everywhere else the shell overlay owns.
///
/// The field takes focus on Windows and macOS whether or not the press landed
/// inside its selection, so the keys typed after the menu closes reach it and
/// macOS's own Edit menu resolves [`Target::Focused`] to it.
fn report_menu(
    platform: &PlatformLease,
    menu: &'static str,
    opened: Result<(), jfn_platform_abi::MenuOpenError>,
) {
    match opened {
        Ok(()) | Err(jfn_platform_abi::MenuOpenError::NothingSelectable) => {}
        Err(error) => platform.failed(PlatformError::new(menu, error)),
    }
}

fn raise_menu(
    fields: &Fields,
    p: WindowPoint,
    basis: WindowBasis,
    queued: &mut Vec<Apply>,
    restricted: bool,
    actions: &crate::shell::ApplicationActions,
    platform: &PlatformLease,
) -> Option<WindowPoint> {
    let at = point(p);
    let Some(field) = fields.at(at) else {
        report_menu(
            platform,
            "app menu",
            (actions.open_menu)(p, basis, restricted),
        );
        return None;
    };
    let backend = platform.platform().display();
    let caret = crate::shell::fields::press_caret(backend, field, at);
    if crate::shell::fields::press_focuses(backend) {
        queued.push(Apply::focus(field.id.clone(), caret));
    } else if let Some(act) = caret {
        queued.push(Apply::act(field.id.clone(), act));
    }
    Some(p)
}

fn publish(router: &jfn_input::Router, model: &Model) {
    router.publish_shell_state(crate::shell::state::shell_state(
        model.inputs,
        model.stack.occupied(),
    ));
}

/// Writes the overlay surface's visibility and returns once the commit
/// carrying it has landed. The surface's own backend holds the value; the model
/// holds only what it asked for.
///
/// On Windows, hidden shell overlays defer swapchain resizes because resizing
/// unpresented DXGI buffers strands allocations in System; sync the swapchain
/// right before a `Shown` commit so the commit publishes the rebound buffer.
async fn apply_visibility(
    painter: &mut Painter,
    surface: SurfaceHandle,
    model: &Model,
) -> Visibility {
    if cfg!(windows) && model.visibility().is_shown() {
        painter.sync_swapchain();
    }
    model
        .platform
        .platform()
        .set_surface_visibility(surface, model.visibility())
        .acknowledged()
        .await
}

async fn window_target(
    platform: &PlatformLease,
    surface: SurfaceHandle,
    frame_requested: &Arc<Notify>,
) -> jfn_gpu_paint::WindowTarget {
    let plat = platform.platform();
    let ready = Arc::clone(frame_requested);
    plat.on_surface_target_ready(
        surface,
        Box::new(move || {
            ready.notify_one();
        }),
    );
    loop {
        if let Some(target) = plat.surface_window_target(surface) {
            return target;
        }
        frame_requested.notified().await;
    }
}

fn initial_window(
    platform: &PlatformLease,
) -> Result<(WindowExtent, std::ffi::c_int, WindowBasis), LoopStartError> {
    let plat = platform.platform();
    match plat.window_owner().source().window_state() {
        Ok(window) => Ok((window.extent, window.web_top, window.basis)),
        Err(WindowStateError::NoWindow | WindowStateError::WebOffsetUnstated) => {
            let scale = plat.scale().map_err(LoopStartError::WindowState)?;
            let logical = LogicalSize { w: 1280, h: 720 };
            let physical = logical.to_physical(scale).map_err(ExtentError::from)?;
            Ok((
                WindowExtent::new(physical, scale, logical)?,
                0,
                WindowBasis::FIXED,
            ))
        }
        Err(e) => Err(LoopStartError::WindowState(e)),
    }
}

pub(crate) const fn point(p: WindowPoint) -> Point {
    Point::new(p.x() as f32, p.y() as f32)
}

#[cfg(test)]
mod tests {
    fn reporting(body: impl FnOnce() + Send + 'static) -> super::Actor {
        let (stop, _stopped) = super::oneshot::channel();
        let (exit, exited) = super::oneshot::channel();
        let thread = std::thread::spawn(move || {
            let _exit = exit;
            body();
        });
        super::Actor {
            stop,
            thread,
            exited,
        }
    }

    fn private_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
    }

    #[test]
    fn join_observes_exit_and_panic() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        assert_eq!(rt.block_on(reporting(|| {}).join()), Ok(()));
        assert_eq!(
            rt.block_on(reporting(|| std::panic::resume_unwind(Box::new("test panic"))).join()),
            Err(super::RenderThreadPanicked)
        );
    }

    #[test]
    fn join_waits_for_a_blocked_worker() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (tx, rx) = super::oneshot::channel::<()>();
        let mut joined = std::pin::pin!(
            reporting(move || {
                rx.blocking_recv().unwrap_or_default();
            })
            .join()
        );
        assert!(
            joined
                .as_mut()
                .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
                .is_pending()
        );
        drop(tx);
        assert_eq!(rt.block_on(joined), Ok(()));
    }

    #[test]
    fn target_wait_observes_readiness() {
        let rt = private_runtime();
        let platform = crate::fake_platform::lease(crate::fake_platform::gpu());
        let target = rt.block_on(super::window_target(
            &platform,
            super::SurfaceHandle::from_id(1),
            &Arc::new(super::Notify::new()),
        ));
        assert!(matches!(
            target,
            jfn_gpu_paint::WindowTarget::Xcb { window: 42, .. }
        ));
    }

    #[test]
    fn target_wait_stops_on_shutdown() {
        let rt = private_runtime();
        let gpu = crate::fake_platform::gpu();
        let platform = crate::fake_platform::lease(Arc::clone(&gpu));
        let shutdown = Shutdown::new().0;
        let window_changes = jfn_platform_abi::WindowChanges::default();
        let (lifecycle, _events) = unbounded_channel();
        let playback = jfn_playback::PlaybackCoordinator::new(
            jfn_platform_abi::LivePlatform::preparing(),
            jfn_playback::lifecycle::Lifecycle::new(lifecycle, shutdown.clone()),
            shutdown.clone(),
            window_changes.clone(),
        );
        let (_theme_color, theme_color) = watch::channel(jfn_color::Rgb::from_packed(0));
        let (_chrome, chrome) = watch::channel(ChromeInputs::default());
        let warmup = crate::shell::FontWarmup::start().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let directories =
            jfn_paths::Directories::new(Some(dir.path().into()), Some(dir.path().into()));
        let settings = jfn_config::Settings::load(&directories).unwrap();
        let writer = jfn_config::SettingsWriter::start(settings, |_| {}).unwrap();
        let application = crate::shell::Application {
            metadata: crate::shell::metadata::ApplicationMetadata::testing(),
            actions: crate::shell::ApplicationActions {
                open_menu: Arc::new(|_, _, _| Ok(())),
            },
            theme_color,
            connect_screen: watch::Sender::new(crate::theme_color::ConnectScreen::Showing),
            chrome,
            router: Arc::new(jfn_input::Router::new(
                jfn_platform_abi::LivePlatform::preparing(),
                playback.handle(),
            )),
            window_changes,
            settings: writer.current(),
            directories,
            fonts: warmup.fonts(),
        };
        let (stop, stopped) = super::oneshot::channel();
        let (on_ready, mut ready) = super::oneshot::channel();
        drop(stop);
        rt.block_on(super::run(
            super::SurfaceHandle::from_id(1),
            &gpu,
            Channel::new(shutdown),
            stopped,
            application,
            &platform,
            on_ready,
        ));
        assert!(matches!(
            ready.try_recv(),
            Err(super::oneshot::error::TryRecvError::Closed)
        ));
        warmup.join().unwrap();
    }

    use super::*;
    use iced_core::keyboard::key::{NativeCode, Physical};
    use iced_core::keyboard::{Location, Modifiers};

    fn key(name: iced_core::keyboard::key::Named, modifiers: Modifiers) -> Event {
        let key = iced_core::keyboard::Key::Named(name);
        Event::Keyboard(iced_core::keyboard::Event::KeyPressed {
            key: key.clone(),
            modified_key: key,
            physical_key: Physical::Unidentified(NativeCode::Unidentified),
            location: Location::Standard,
            modifiers,
            text: None,
            repeat: false,
        })
    }

    fn settings_message(message: crate::shell::settings::Message) -> Message {
        Message::Modal(crate::shell::modal::Message::SettingsOverlay(
            crate::shell::settings_overlay::Message::Settings(message),
        ))
    }

    #[test]
    fn settings_dismiss_is_applied_after_final_edits_without_reordering_ordinary_messages() {
        let messages = vec![
            Message::Modal(crate::shell::modal::Message::SettingsOverlay(
                crate::shell::settings_overlay::Message::Dismiss,
            )),
            settings_message(crate::shell::settings::Message::DeviceNameEdited(
                "final device".to_owned(),
            )),
            settings_message(crate::shell::settings::Message::CommitDeviceName),
            settings_message(crate::shell::settings::Message::AudioPassthroughEdited(
                "first audio".to_owned(),
            )),
            settings_message(crate::shell::settings::Message::AudioPassthroughEdited(
                "final audio".to_owned(),
            )),
        ];

        let ordered = settings_overlay_dismiss_last(messages.clone());
        assert!(matches!(
            &ordered[0],
            Message::Modal(crate::shell::modal::Message::SettingsOverlay(
                crate::shell::settings_overlay::Message::Settings(
                    crate::shell::settings::Message::DeviceNameEdited(value)
                )
            )) if value == "final device"
        ));
        assert!(matches!(
            &ordered[1],
            Message::Modal(crate::shell::modal::Message::SettingsOverlay(
                crate::shell::settings_overlay::Message::Settings(
                    crate::shell::settings::Message::CommitDeviceName
                )
            ))
        ));
        assert!(matches!(
            &ordered[2],
            Message::Modal(crate::shell::modal::Message::SettingsOverlay(
                crate::shell::settings_overlay::Message::Settings(
                    crate::shell::settings::Message::AudioPassthroughEdited(value)
                )
            )) if value == "first audio"
        ));
        assert!(matches!(
            &ordered[3],
            Message::Modal(crate::shell::modal::Message::SettingsOverlay(
                crate::shell::settings_overlay::Message::Settings(
                    crate::shell::settings::Message::AudioPassthroughEdited(value)
                )
            )) if value == "final audio"
        ));
        assert!(matches!(
            &ordered[4],
            Message::Modal(crate::shell::modal::Message::SettingsOverlay(
                crate::shell::settings_overlay::Message::Dismiss
            ))
        ));

        let platform = crate::fake_platform::lease(crate::fake_platform::gpu());
        let dir = tempfile::tempdir().unwrap();
        let directories =
            jfn_paths::Directories::new(Some(dir.path().into()), Some(dir.path().into()));
        let settings = jfn_config::Settings::load(&directories).unwrap();
        let writer = jfn_config::SettingsWriter::start(settings, |_| {}).unwrap();
        let mut model = Model {
            platform: platform.clone(),
            shutdown: Shutdown::new().0,
            strings: crate::shell::lang::strings_for("en"),
            stack: Stack::testing_settings(platform.clone()),
            screen: crate::connection::Screen::Gone,
            connection: crate::connection::Connection::new(String::new(), writer.current()),
            titlebar: Titlebar::new(platform, Shutdown::new().0),
            inputs: ChromeInputs::default(),
            web_top: 0,
            basis: WindowBasis::FIXED,
            theme: Theme::default(),
        };
        model.apply_message_batch(messages);

        assert!(!model.stack.occupied());
    }

    #[test]
    fn settings_reset_is_applied_after_final_edits_without_reordering_ordinary_messages() {
        let messages = vec![
            settings_message(crate::shell::settings::Message::ResetSavedServer),
            settings_message(crate::shell::settings::Message::DeviceNameEdited(
                "first device".to_owned(),
            )),
            settings_message(crate::shell::settings::Message::AudioPassthroughEdited(
                "first audio".to_owned(),
            )),
            settings_message(crate::shell::settings::Message::DeviceNameEdited(
                "final device".to_owned(),
            )),
            settings_message(crate::shell::settings::Message::AudioPassthroughEdited(
                "final audio".to_owned(),
            )),
        ];

        let ordered = settings_overlay_dismiss_last(messages);
        assert!(matches!(
            &ordered[0],
            Message::Modal(crate::shell::modal::Message::SettingsOverlay(
                crate::shell::settings_overlay::Message::Settings(
                    crate::shell::settings::Message::DeviceNameEdited(value)
                )
            )) if value == "first device"
        ));
        assert!(matches!(
            &ordered[1],
            Message::Modal(crate::shell::modal::Message::SettingsOverlay(
                crate::shell::settings_overlay::Message::Settings(
                    crate::shell::settings::Message::AudioPassthroughEdited(value)
                )
            )) if value == "first audio"
        ));
        assert!(matches!(
            &ordered[2],
            Message::Modal(crate::shell::modal::Message::SettingsOverlay(
                crate::shell::settings_overlay::Message::Settings(
                    crate::shell::settings::Message::DeviceNameEdited(value)
                )
            )) if value == "final device"
        ));
        assert!(matches!(
            &ordered[3],
            Message::Modal(crate::shell::modal::Message::SettingsOverlay(
                crate::shell::settings_overlay::Message::Settings(
                    crate::shell::settings::Message::AudioPassthroughEdited(value)
                )
            )) if value == "final audio"
        ));
        assert!(matches!(
            &ordered[4],
            Message::Modal(crate::shell::modal::Message::SettingsOverlay(
                crate::shell::settings_overlay::Message::Settings(
                    crate::shell::settings::Message::ResetSavedServer
                )
            ))
        ));

        let platform = crate::fake_platform::lease(crate::fake_platform::gpu());
        let dir = tempfile::tempdir().unwrap();
        let directories =
            jfn_paths::Directories::new(Some(dir.path().into()), Some(dir.path().into()));
        let settings = jfn_config::Settings::load(&directories).unwrap();
        let writer = jfn_config::SettingsWriter::start(settings, |_| {}).unwrap();
        let mut model = Model {
            platform: platform.clone(),
            shutdown: Shutdown::new().0,
            strings: crate::shell::lang::strings_for("en"),
            stack: Stack::testing_settings(platform.clone()),
            screen: crate::connection::Screen::Gone,
            connection: crate::connection::Connection::new(String::new(), writer.current()),
            titlebar: Titlebar::new(platform, Shutdown::new().0),
            inputs: ChromeInputs::default(),
            web_top: 0,
            basis: WindowBasis::FIXED,
            theme: Theme::default(),
        };
        for message in ordered[..4].iter().cloned() {
            model.update(message);
        }

        let settings = model
            .stack
            .settings_overlay_mut()
            .expect("reset must remain pending")
            .settings();
        assert_eq!(settings.device_name, "final device");
        assert_eq!(settings.audio_passthrough, "final audio");

        model.update(ordered[4].clone());
        assert!(!model.stack.occupied());
    }

    #[test]
    fn about_selection_retains_pre_event_settings_focus_and_scroll() {
        let platform = crate::fake_platform::lease(crate::fake_platform::gpu());
        let dir = tempfile::tempdir().unwrap();
        let directories =
            jfn_paths::Directories::new(Some(dir.path().into()), Some(dir.path().into()));
        let settings = jfn_config::Settings::load(&directories).unwrap();
        let writer = jfn_config::SettingsWriter::start(settings, |_| {}).unwrap();
        let mut model = Model {
            platform: platform.clone(),
            shutdown: Shutdown::new().0,
            strings: crate::shell::lang::strings_for("en"),
            stack: Stack::testing_settings(platform.clone()),
            screen: crate::connection::Screen::Gone,
            connection: crate::connection::Connection::new(String::new(), writer.current()),
            titlebar: Titlebar::new(platform, Shutdown::new().0),
            inputs: ChromeInputs::default(),
            web_top: 0,
            basis: WindowBasis::FIXED,
            theme: Theme::default(),
        };
        let pre_event_focus = Some(crate::shell::settings::DEVICE_NAME_FIELD);
        let pre_event_scroll =
            iced_core::widget::operation::scrollable::AbsoluteOffset { x: 3.0, y: 142.0 };
        let settled_focus: Option<Id> = None;

        assert!(
            model
                .stack
                .settings_overlay_mut()
                .map(|overlay| {
                    overlay.retain_settings_state(pre_event_focus.clone(), pre_event_scroll);
                })
                .is_some()
        );
        model.apply_message_batch(vec![Message::Modal(
            crate::shell::modal::Message::SettingsOverlay(
                crate::shell::settings_overlay::Message::Select(
                    crate::shell::settings_overlay::Tab::About,
                ),
            ),
        )]);
        model.transition(Transition::OpenClientSettings);

        assert_eq!(settled_focus, None);
        assert_eq!(
            model
                .stack
                .settings_overlay_mut()
                .and_then(crate::shell::settings_overlay::SettingsOverlay::take_restoration),
            Some(crate::shell::settings_overlay::Restoration {
                focus: pre_event_focus,
                scroll: pre_event_scroll,
            })
        );
    }

    #[test]
    fn settings_messages_preserve_the_current_focus_target() {
        assert_eq!(
            focus_after_rebuild(
                Some(Identity::SettingsOverlay),
                Some(Identity::SettingsOverlay),
                Some(crate::shell::settings_overlay::Tab::Settings),
                Some(crate::shell::settings_overlay::Tab::Settings),
                Some(Id::new("initial")),
            ),
            None
        );
    }

    #[test]
    fn tab_changes_choose_the_active_tabs_initial_target() {
        let initial = Id::new("new-initial");
        assert_eq!(
            focus_after_rebuild(
                Some(Identity::SettingsOverlay),
                Some(Identity::SettingsOverlay),
                Some(crate::shell::settings_overlay::Tab::About),
                Some(crate::shell::settings_overlay::Tab::Settings),
                Some(initial.clone()),
            ),
            Some(initial)
        );
    }

    #[test]
    fn fresh_overlay_uses_the_active_tabs_initial_target() {
        let initial = Id::new("fresh-initial");
        assert_eq!(
            focus_after_rebuild(
                None,
                Some(Identity::SettingsOverlay),
                None,
                Some(crate::shell::settings_overlay::Tab::Settings),
                Some(initial.clone()),
            ),
            Some(initial)
        );
    }

    #[test]
    fn tab_directions_are_forward_and_backward_in_settings() {
        let platform = crate::fake_platform::lease(crate::fake_platform::gpu());
        let dir = tempfile::tempdir().unwrap();
        let directories =
            jfn_paths::Directories::new(Some(dir.path().into()), Some(dir.path().into()));
        let settings = jfn_config::Settings::load(&directories).unwrap();
        let writer = jfn_config::SettingsWriter::start(settings, |_| {}).unwrap();
        let model = Model {
            platform: platform.clone(),
            shutdown: Shutdown::new().0,
            strings: crate::shell::lang::strings_for("en"),
            stack: Stack::testing_settings(platform.clone()),
            screen: crate::connection::Screen::Gone,
            connection: crate::connection::Connection::new(String::new(), writer.current()),
            titlebar: Titlebar::new(platform, Shutdown::new().0),
            inputs: ChromeInputs::default(),
            web_top: 0,
            basis: WindowBasis::FIXED,
            theme: Theme::default(),
        };

        assert_eq!(
            ignored_key(
                &model,
                &key(iced_core::keyboard::key::Named::Tab, Modifiers::empty())
            ),
            Some(IgnoredKey::Focus(Direction::Forward))
        );
        assert_eq!(
            ignored_key(
                &model,
                &key(iced_core::keyboard::key::Named::Tab, Modifiers::SHIFT)
            ),
            Some(IgnoredKey::Focus(Direction::Backward))
        );
    }
}

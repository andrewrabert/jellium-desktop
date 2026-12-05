//! The render actor.
//!
//! Its thread is the sole writer of the swapchain and of the `CAMetalLayer` /
//! `IDCompositionVisual` / `wl_surface` behind it. Everything else in the
//! process talks to the overlay by posting [`Work`].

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
    ExtentError, FrameSource, LogicalSize, SurfaceHandle, Visibility, WindowBasis, WindowExtent,
    WindowPoint, WindowStateError,
};

use crate::shell::controls::{self, Direction};
use crate::shell::field::Act;
use crate::shell::fields::{Apply, Fields};

use crate::shell::chrome::Titlebar;
use crate::shell::modal::{Identity, Stack, Transition};
use crate::shell::paint::Painter;
use crate::shell::state::{self, ChromeInputs};
use crate::shell::theme::Theme;
use tokio::sync::mpsc::error::TryRecvError;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::oneshot;

/// How long the actor waits for a surface target before giving up: the
/// backend creates the window on its own thread, moments after `alloc_surface`.
const TARGET_WAIT: Duration = Duration::from_secs(5);

pub enum Work {
    Event(Event),
    Window {
        extent: WindowExtent,
        web_top: std::ffi::c_int,
        basis: WindowBasis,
    },
    Redraw,
    OpenAbout,
    OpenClientSettings,
    Chrome(ChromeInputs),
    /// The buffered theme colour changed; the titlebar and backdrop repaint.
    ChromeBackground(iced_core::Color),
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
    /// CEF is initialized; pending connection operations can now be submitted.
    WebAttached(jfn_cef::WebOverlay),
    WebEvent(jfn_cef::WebEvent),
    Shutdown,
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

/// Bound on the render thread's shutdown drain; a wedged present must not hold
/// the process open.
pub const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

/// When the next redraw is due, folded from every source: iced's
/// `RedrawRequest`, the connection deadline, the spinner's own animation
/// while the connect screen is working, and a model that changed during the
/// pass. The caret's blink is not among
/// them — a focused editor asks for its own next frame through the
/// `RedrawRequest` this already folds, and an unfocused one asks for nothing.
///
/// A deadline already in the past yields one immediate pass and then `None`,
/// never a zero-length wait that spins.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct Deadline(Option<Instant>);

impl Deadline {
    pub fn none() -> Deadline {
        Deadline(None)
    }

    pub fn at(when: Instant) -> Deadline {
        Deadline(Some(when))
    }

    pub fn merge(self, other: Deadline) -> Deadline {
        match (self.0, other.0) {
            (Some(a), Some(b)) => Deadline(Some(a.min(b))),
            (a, b) => Deadline(a.or(b)),
        }
    }

    pub fn elapsed(self, now: Instant) -> bool {
        self.0.is_some_and(|at| now >= at)
    }

    /// `None` blocks until the next posted work; `Some` is the bounded wait.
    pub fn wait_for(self, now: Instant) -> Option<Duration> {
        self.0.map(|at| at.saturating_duration_since(now))
    }
}

/// The actor's channel, built before its thread exists. Work posted into it
/// waits in the queue the thread takes at spawn rather than being dropped.
pub struct Channel {
    tx: UnboundedSender<Work>,
    rx: parking_lot::Mutex<Option<UnboundedReceiver<Work>>>,
}

impl Default for Channel {
    fn default() -> Self {
        Self::new()
    }
}

impl Channel {
    pub fn new() -> Channel {
        let (tx, rx) = unbounded_channel();
        Channel {
            tx,
            rx: parking_lot::Mutex::new(Some(rx)),
        }
    }

    pub fn post(&self, work: Work) {
        drop(self.tx.send(work));
    }

    fn sender(&self) -> UnboundedSender<Work> {
        self.tx.clone()
    }

    fn take_receiver(&self) -> Option<UnboundedReceiver<Work>> {
        self.rx.lock().take()
    }
}

pub struct Actor {
    tx: UnboundedSender<Work>,
    thread: JoinHandle<()>,
    /// Closes when the render thread's closure has ended, by return or unwind.
    exited: oneshot::Receiver<()>,
}

impl Actor {
    /// Spawns the render thread. It is the sole writer of the swapchain and of
    /// the `CAMetalLayer` / `IDCompositionVisual` / `wl_surface` behind it.
    /// Presenting blocks, so the thread is its own; every wait it makes runs on
    /// its private current-thread runtime.
    ///
    /// One pass, in order:
    ///   1. drain every queued [`Work`], blocking only when the queue is empty
    ///      and no deadline is due, so a pointer stream faster than the refresh
    ///      rate collapses into one pass instead of backing up;
    ///   2. build the `UserInterface` from the model;
    ///   3. `update` it with the drained events followed by
    ///      `Event::Window(window::Event::RedrawRequested(Instant::now()))` —
    ///      the event widgets commit hover, press, focus and caret state on;
    ///   4. apply every produced message, and every event `update` reported
    ///      ignored, to the model;
    ///   5. if that changed the model, or `update` returned `State::Outdated`,
    ///      begin the next pass immediately and draw nothing this one;
    ///   6. otherwise acquire a frame, draw into it and present it. Hidden, and
    ///      on a swapchain that had no frame to give, the pass draws nothing.
    ///
    /// A pass that changed the model re-applies focus to
    /// [`Connect::focus_target`] before drawing, so the URL field keeps its
    /// caret across a window resize and across an Escape the editor consumed as
    /// an unfocus.
    ///
    /// The thread calls [`crate::shell::wait_fonts_ready`] before its first draw and
    /// never again.
    pub fn spawn(
        surface: SurfaceHandle,
        channel: &Channel,
        metadata: crate::shell::metadata::ApplicationMetadata,
        actions: crate::shell::ApplicationActions,
        platform: jfn_platform_abi::PlatformLease,
        on_ready: oneshot::Sender<Result<(), LoopStartError>>,
    ) -> Result<Actor, crate::shell::StartError> {
        let mut rx = channel
            .take_receiver()
            .ok_or(crate::shell::StartError::ReceiverUnavailable)?;
        let tx = channel.sender();
        let wake_tx = channel.sender();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()?;
        let (exit, exited) = oneshot::channel();
        let thread = std::thread::Builder::new()
            .name("jfn-shell".to_owned())
            .spawn(move || {
                // Dropped last, after the lease and the runtime.
                let _exit = exit;
                let _platform = platform;
                let runtime = runtime;
                run(
                    &runtime, surface, &mut rx, &wake_tx, metadata, actions, on_ready,
                );
            })?;
        Ok(Actor { tx, thread, exited })
    }

    pub fn post(&self, work: Work) {
        drop(self.tx.send(work));
    }

    /// Requests shutdown and confirms termination, including TLS destructors.
    ///
    /// `rt` is the shared runtime; the caller is never one of its workers.
    pub fn join(self, rt: &tokio::runtime::Handle) -> JoinOutcome {
        drop(self.tx.send(Work::Shutdown));
        join_bounded(self.thread, self.exited, rt, SHUTDOWN_TIMEOUT)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use = "unconfirmed termination must retain native dependencies"]
pub enum JoinOutcome {
    Terminated,
    Panicked,
    TimedOut,
    JoinerUnavailable,
}
impl JoinOutcome {
    pub fn terminated(self) -> bool {
        matches!(self, Self::Terminated | Self::Panicked)
    }
}

/// `exited` resolves, by value or by closing, once the thread's closure has
/// ended; the join that follows only covers the thread's own epilogue.
fn join_bounded(
    thread: JoinHandle<()>,
    exited: oneshot::Receiver<()>,
    rt: &tokio::runtime::Handle,
    timeout: Duration,
) -> JoinOutcome {
    if rt
        .block_on(async { tokio::time::timeout(timeout, exited).await })
        .is_err()
    {
        return JoinOutcome::TimedOut;
    }
    if thread.join().is_ok() {
        JoinOutcome::Terminated
    } else {
        JoinOutcome::Panicked
    }
}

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
    prior: Option<Id>,
    cache_lost: bool,
) -> Option<Id> {
    if previous_identity != identity || previous_tab != tab {
        initial
    } else if cache_lost {
        prior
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
    fn titlebar_shown(&self) -> bool {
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

    fn transition(&mut self, transition: Transition) {
        self.stack.update(transition, &mut self.connection);
        self.connection.flush_requests();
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
        self.stack
            .backdrop(self.theme.chrome_background, &self.screen)
    }

    /// When the model next needs a frame on its own.
    fn deadline(&self) -> Deadline {
        self.stack.deadline(&self.screen)
    }

    /// What this model asks the overlay surface to be.
    fn visibility(&self) -> Visibility {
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

/// Whether the loop goes on after a piece of work.
#[derive(PartialEq, Eq)]
enum Flow {
    Continue,
    Stop,
}

/// Focus bookkeeping that outlives a rebuilt widget tree. A changed modal gets
/// its own initial target; a discarded widget cache restores the exact prior
/// target instead of resetting Settings focus.
#[derive(Default)]
struct FocusMemory {
    modal_identity: Option<Identity>,
    modal_tab: Option<crate::shell::settings_overlay::Tab>,
    prior: Option<Id>,
    cache_lost: bool,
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
        let cache_was_lost = self.cache_lost;
        let restoration = model.stack.settings_overlay_mut().and_then(|overlay| {
            if overlay.active() != crate::shell::settings_overlay::Tab::Settings {
                None
            } else {
                overlay
                    .take_restoration()
                    .or_else(|| cache_was_lost.then(|| overlay.restoration()))
            }
        });
        let tab = model.stack.active_settings_tab();
        let target = focus_after_rebuild(
            self.modal_identity,
            identity,
            self.modal_tab,
            tab,
            model.stack.initial_focus(&model.screen),
            self.prior.clone(),
            self.cache_lost,
        );
        self.modal_identity = identity;
        self.modal_tab = tab;
        self.cache_lost = false;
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
    wake_tx: UnboundedSender<Work>,
    painter: Painter,
    model: Model,
    cache: user_interface::Cache,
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
    batch: Vec<Work>,
    /// Edits waiting for a widget tree to apply them to, and the requests
    /// that need one to resolve against.
    queued: Vec<Apply>,
    deferred: Vec<Deferred>,
    /// The primary selection this process last published, so an unchanged
    /// selection does not re-take the selection every pass.
    last_primary: Option<(Id, u64)>,
    /// The first draw waits for the bundled font; every later one does not.
    drew_nothing_yet: bool,
}

/// `rt` is this thread's private runtime: every wait of the loop is a
/// `block_on` of it, and nothing else of the loop runs inside it.
fn run(
    rt: &tokio::runtime::Runtime,
    surface: SurfaceHandle,
    rx: &mut UnboundedReceiver<Work>,
    wake_tx: &UnboundedSender<Work>,
    metadata: crate::shell::metadata::ApplicationMetadata,
    actions: crate::shell::ApplicationActions,
    on_ready: oneshot::Sender<Result<(), LoopStartError>>,
) {
    let mut pending = Vec::new();
    let target = match wait_for_target(rt, surface, rx, wake_tx, &mut pending) {
        Ok(target) => target,
        Err(error) => {
            crate::shell::publish_no_overlay();
            drop(on_ready.send(Err(LoopStartError::NoTarget(error))));
            return;
        }
    };
    let mut state = match Loop::start(surface, wake_tx, target, metadata, actions) {
        Ok(state) => state,
        Err(error) => {
            drop(on_ready.send(Err(error)));
            crate::shell::publish_no_overlay();
            return;
        }
    };
    drop(on_ready.send(Ok(())));
    state.batch = pending;
    state.immediate = true;
    state.run(rt, rx);
}

#[derive(Debug, PartialEq, thiserror::Error)]
pub enum TargetWaitError {
    #[error("platform unavailable")]
    NoPlatform,
    #[error("startup canceled by shutdown")]
    Shutdown,
    #[error("work channel disconnected")]
    Disconnected,
    #[error("no window target for the overlay surface before the deadline")]
    Timeout,
}

#[derive(Debug, thiserror::Error)]
pub enum LoopStartError {
    #[error("window target: {0}")]
    NoTarget(#[source] TargetWaitError),
    #[error("GPU device unavailable")]
    NoGpu,
    #[error("platform unavailable")]
    NoPlatform,
    #[error("window extent: {0}")]
    Extent(#[from] ExtentError),
    #[error("window state: {0}")]
    WindowState(#[source] WindowStateError),
    #[error("swapchain creation failed: {0}")]
    Painter(#[source] jfn_gpu_paint::SurfaceLost),
}

impl Loop {
    /// Brings the swapchain up at the window's current extent.
    fn start(
        surface: SurfaceHandle,
        wake_tx: &UnboundedSender<Work>,
        target: jfn_gpu_paint::WindowTarget,
        metadata: crate::shell::metadata::ApplicationMetadata,
        actions: crate::shell::ApplicationActions,
    ) -> Result<Loop, LoopStartError> {
        let gpu = jfn_gpu_paint::surfaces().ok_or(LoopStartError::NoGpu)?;
        let (extent, web_top, basis) = initial_window()?;
        let wake = {
            let tx = wake_tx.clone();
            Arc::new(move || {
                drop(tx.send(Work::Redraw));
            }) as Arc<dyn Fn() + Send + Sync>
        };
        let painter = Painter::new(gpu, target, extent, Arc::clone(&wake))
            .map_err(LoopStartError::Painter)?;
        let connection = crate::connection::Connection::new(jfn_config::server_url());
        let model = Model {
            stack: Stack::empty(metadata, crate::shell::settings::Settings::new),
            screen: connection.screen(),
            connection,
            titlebar: Titlebar::new(),
            inputs: crate::shell::chrome::inputs(),
            web_top,
            basis,
            theme: Theme {
                chrome_background: crate::shell::theme::chrome_background(),
                ..Theme::default()
            },
        };
        let waker = shell::Waker::new({
            let wake = Arc::clone(&wake);
            move || wake()
        });
        publish(&model);
        apply_visibility(surface, &model);
        Ok(Loop {
            actions,
            surface,
            wake_tx: wake_tx.clone(),
            painter,
            model,
            cache: user_interface::Cache::new(),
            events: Vec::new(),
            cursor: Cursor::Unavailable,
            waker,
            redraw: Redraw(wake_tx.clone()),
            current: extent,
            focus: FocusMemory {
                cache_lost: true,
                ..FocusMemory::default()
            },
            pending: Deadline::none(),
            immediate: false,
            batch: Vec::new(),
            queued: Vec::new(),
            deferred: Vec::new(),
            last_primary: None,
            drew_nothing_yet: true,
        })
    }

    fn run(mut self, rt: &tokio::runtime::Runtime, rx: &mut UnboundedReceiver<Work>) {
        loop {
            if !self.immediate && self.wait(rt, rx) == Flow::Stop {
                break;
            }
            self.pending = Deadline::none();
            self.immediate = false;
            if self.drain(rx) == Flow::Stop {
                break;
            }
            if self.absorb_batch() == Flow::Stop {
                break;
            }
            self.pass(rt);
        }
    }

    /// Blocks until work arrives or the nearest deadline is due. A deadline
    /// already in the past yields one immediate pass rather than a
    /// zero-length wait the loop would spin on.
    fn wait(&mut self, rt: &tokio::runtime::Runtime, rx: &mut UnboundedReceiver<Work>) -> Flow {
        let deadline = self.pending.merge(self.model.deadline());
        let now = Instant::now();
        if deadline.elapsed(now) {
            return Flow::Continue;
        }
        let blocked = match deadline.wait_for(now) {
            Some(timeout) => {
                match rt.block_on(async { tokio::time::timeout(timeout, rx.recv()).await }) {
                    Ok(Some(work)) => Some(work),
                    Err(_elapsed) => None,
                    Ok(None) => return Flow::Stop,
                }
            }
            None => match rt.block_on(rx.recv()) {
                Some(work) => Some(work),
                None => return Flow::Stop,
            },
        };
        self.batch.extend(blocked);
        Flow::Continue
    }

    /// Takes the whole queue, so a pointer stream faster than the refresh
    /// rate collapses into one pass instead of backing up.
    fn drain(&mut self, rx: &mut UnboundedReceiver<Work>) -> Flow {
        loop {
            match rx.try_recv() {
                Ok(work) => self.batch.push(work),
                Err(TryRecvError::Empty) => return Flow::Continue,
                Err(TryRecvError::Disconnected) => return Flow::Stop,
            }
        }
    }

    fn absorb_batch(&mut self) -> Flow {
        let batch = std::mem::take(&mut self.batch);
        for work in batch {
            if self.absorb(work) == Flow::Stop {
                return Flow::Stop;
            }
        }
        Flow::Continue
    }

    /// Folds one piece of work into the state the next pass builds from.
    fn absorb(&mut self, work: Work) -> Flow {
        match work {
            Work::Event(event) => {
                if let Event::Mouse(mouse::Event::CursorMoved { position }) = event {
                    self.cursor = Cursor::Available(position);
                }
                if matches!(event, Event::Mouse(mouse::Event::CursorLeft)) {
                    self.cursor = Cursor::Unavailable;
                }
                self.events.push(event);
            }
            Work::Window {
                extent,
                web_top,
                basis,
            } => {
                self.model.web_top = web_top;
                self.model.basis = basis;
                if extent != self.current {
                    self.painter.resize(extent);
                    self.current = extent;
                }
                self.discard_cache();
            }
            Work::Redraw => {}
            Work::OpenAbout => {
                self.model.transition(Transition::OpenAbout);
                self.discard_cache();
            }
            Work::OpenClientSettings => {
                self.model.transition(Transition::OpenClientSettings);
                self.discard_cache();
            }
            Work::Chrome(inputs) => self.model.inputs = inputs,
            Work::ChromeBackground(color) => self.model.theme.chrome_background = color,
            Work::SelectionText { reader, text } => match (reader, text) {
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
            Work::ContextMenu(p) => self.deferred.push(Deferred::ContextMenu(p)),
            Work::EditMenuAtCaret => self.deferred.push(Deferred::EditMenuAtCaret),
            Work::PrimaryPaste(p) => self.deferred.push(Deferred::PrimaryPaste(p)),
            Work::EditAt { field, command } => {
                self.deferred.push(Deferred::Edit(field, command));
            }
            Work::WebAttached(overlay) => self.model.connection.attach(overlay),
            Work::WebEvent(event) => {
                let connection = &mut self.model.connection;
                match event {
                    jfn_cef::WebEvent::ProbeFinished { cycle, base } => match base {
                        Some(base) => connection.probe_resolved(cycle, base),
                        None => connection.probe_failed(cycle),
                    },
                    jfn_cef::WebEvent::NavigationFailed(navigation) => {
                        connection.navigation_failed(navigation)
                    }
                    jfn_cef::WebEvent::FramePresented(presented) => {
                        connection.frame_presented(presented)
                    }
                }
                connection.flush_requests();
            }
            Work::Shutdown => return Flow::Stop,
        }
        Flow::Continue
    }

    fn discard_cache(&mut self) {
        self.cache = user_interface::Cache::new();
        self.focus.cache_lost = true;
    }

    /// One pass: rebuild the tree, update it with the drained events, and
    /// either draw the settled result or fold the changes back into the model
    /// for an immediate next pass.
    fn pass(&mut self, rt: &tokio::runtime::Runtime) {
        self.model.transition(Transition::Tick(Instant::now()));
        // Derive the modal view from the actor-owned connection.
        self.model.screen = self.model.connection.screen();
        self.model.stack.reconcile(&self.model.screen);
        self.pending = self.pending.merge(
            self.model
                .connection
                .deadline()
                .map_or_else(Deadline::none, Deadline::at),
        );
        self.model.theme.backdrop = self.model.backdrop();
        let plan = self.focus.plan(&mut self.model);

        let this = &mut *self;
        let model = &this.model;
        let painter = &mut this.painter;
        let mut ui = UserInterface::build(
            model.view(),
            Size::new(
                this.current.logical().w as f32,
                this.current.logical().h as f32,
            ),
            std::mem::replace(&mut this.cache, user_interface::Cache::new()),
            painter.renderer(),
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
            &this.wake_tx,
            this.actions,
        );
        let retained_settings = retained_settings(&mut ui, painter, model);

        let updated = update_ui(
            &mut ui,
            painter,
            &mut this.events,
            this.cursor,
            &this.waker,
            &this.wake_tx,
        );
        this.pending = this.pending.merge(updated.redraw);
        let settled_fields = Fields::collect(&mut ui, painter.renderer());
        let mut focused = controls::focused_id();
        ui.operate(painter.renderer(), &mut focused);
        this.focus.prior = focused.get();
        publish_primary(&settled_fields, &mut this.last_primary);
        jfn_input::publish_field_edit(
            settled_fields
                .focused()
                .map(crate::shell::fields::Snapshot::edit_state),
        );
        crate::shell::router_sink::set_interaction(updated.interaction);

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
                if let Err(error) = rt.block_on(crate::shell::wait_fonts_ready()) {
                    tracing::error!("shell cannot paint: {error}");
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
            ) {
                Painted::Shown(_) | Painted::Hidden | Painted::Requested => {}
                Painted::Deferred(retry_at) => {
                    this.pending = this.pending.merge(Deadline::at(retry_at));
                }
            }
        }
        this.cache = ui.into_cache();
        if let Some((focus, offset)) = retained_settings
            && let Some(overlay) = this.model.stack.settings_overlay_mut()
        {
            overlay.retain_settings_state(focus, offset);
        }
        if settled {
            publish(&this.model);
            return;
        }

        this.model.apply_message_batch(updated.messages);
        for event in &updated.ignored {
            match ignored_key(&this.model, event) {
                Some(IgnoredKey::Escape) => this.model.transition(Transition::Escape),
                Some(IgnoredKey::Focus(direction)) => this.focus.pending_move = Some(direction),
                None => {}
            }
        }
        this.immediate = true;
        publish(&this.model);
        apply_visibility(this.surface, &this.model);
    }
}

/// Resolves every request that waited for a widget tree, applies the edits
/// they and earlier passes queued, and opens the edit menu one of them asked
/// for.
fn resolve_deferred(
    ui: &mut Ui<'_>,
    painter: &mut Painter,
    model: &Model,
    deferred: &mut Vec<Deferred>,
    queued: &mut Vec<Apply>,
    wake_tx: &UnboundedSender<Work>,
    actions: crate::shell::ApplicationActions,
) {
    let fields = Fields::collect(ui, painter.renderer());
    let mut menu_anchor = None;
    for request in deferred.drain(..) {
        match request {
            Deferred::ContextMenu(p) => {
                menu_anchor = menu_anchor.or(raise_menu(
                    &fields,
                    p,
                    model.basis,
                    queued,
                    model.stack.identity() == Some(Identity::SettingsOverlay),
                    actions,
                ));
            }
            Deferred::EditMenuAtCaret => {
                menu_anchor = menu_anchor.or_else(|| fields.focused().map(caret_anchor));
            }
            Deferred::PrimaryPaste(p) => {
                if let Some(field) = fields.at(point(p)) {
                    read_primary(wake_tx.clone(), Reader::Field(field.id.clone()));
                }
            }
            Deferred::Edit(target, command) => {
                queue_edit(&fields, &target, command, queued, wake_tx);
            }
        }
    }
    for text in apply_queued(ui, painter.renderer(), queued) {
        if let Some(lease) = jfn_platform_abi::try_lease() {
            lease.platform().clipboard_write_text(&text);
        }
    }
    if let Some(anchor) = menu_anchor {
        let raised = Fields::collect(ui, painter.renderer());
        if let Some(field) = raised.at(point(anchor)) {
            report_menu(
                "edit menu",
                crate::shell::menu::open_edit(
                    field,
                    anchor,
                    model.basis,
                    crate::shell::lang::strings(),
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

/// Runs `update` with the drained events followed by a `RedrawRequested` —
/// the event widgets commit hover, press, focus and caret state on — and
/// services the clipboard traffic it produced.
fn update_ui(
    ui: &mut Ui<'_>,
    painter: &mut Painter,
    events: &mut Vec<Event>,
    cursor: Cursor,
    waker: &shell::Waker,
    wake_tx: &UnboundedSender<Work>,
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
        write_clipboard(clipboard);
        if clipboard.reads.contains(&clipboard::Kind::Text) {
            read_clipboard(wake_tx.clone(), Reader::Iced);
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

/// The shell overlay's own producer: a deferred acquire with no retry deadline
/// asks it for the wake that re-runs the pass.
struct Redraw(UnboundedSender<Work>);

impl FrameSource for Redraw {
    fn request_frame(&self) {
        drop(self.0.send(Work::Redraw));
    }
}

/// Draws and commits one settled pass. A shown overlay acquires the frame it
/// draws into and presents it; a hidden or deferred one acquires nothing and
/// draws nothing.
///
/// Hidden, the widget tree still updates and nothing is presented: a present
/// against a surface that is not on screen blocks the thread inside the
/// compositor's FIFO queue.
fn paint(
    painter: &mut Painter,
    surface: SurfaceHandle,
    ui: &mut UserInterface<'_, Message, Theme, iced_wgpu::Renderer>,
    model: &Model,
    cursor: Cursor,
    redraw: &Redraw,
) -> Painted {
    match apply_visibility(surface, model) {
        Visibility::Hidden => Painted::Hidden,
        Visibility::Shown => match painter.acquire() {
            Acquired::Deferred(deferred) => match deferred.retry_at() {
                Some(at) => Painted::Deferred(at),
                None => {
                    redraw.request_frame();
                    Painted::Requested
                }
            },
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
    }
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

/// Queues the acts `command` becomes for `target`, and requests the clipboard
/// read that `Paste` needs. An edit chosen from a menu leaves keyboard focus
/// where it is, so the edit menu acts on an unfocused field on Wayland and X11.
fn queue_edit(
    fields: &Fields,
    target: &Target,
    command: jfn_input::EditCommand,
    queued: &mut Vec<Apply>,
    tx: &UnboundedSender<Work>,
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
            read_clipboard(tx.clone(), Reader::Field(id));
            return;
        }
    };
    queued.push(Apply::act(id, act));
}

/// Requests the OS clipboard's text; the reply arrives as
/// [`Work::SelectionText`].
fn read_clipboard(tx: UnboundedSender<Work>, reader: Reader) {
    let Some(lease) = jfn_platform_abi::try_lease() else {
        return;
    };
    lease
        .platform()
        .clipboard_read_text_async(Box::new(move |text| {
            drop(tx.send(Work::SelectionText {
                reader,
                text: text.map(str::to_owned),
            }));
        }));
}

/// Requests the primary selection's text, replying `None` on a backend that
/// serves none.
fn read_primary(tx: UnboundedSender<Work>, reader: Reader) {
    let Some(lease) = jfn_platform_abi::try_lease() else {
        return;
    };
    let plat = lease.platform();
    let Some(primary) = plat.primary_selection() else {
        drop(tx.send(Work::SelectionText { reader, text: None }));
        return;
    };
    primary.read_text_async(Box::new(move |text| {
        drop(tx.send(Work::SelectionText {
            reader,
            text: text.map(str::to_owned),
        }));
    }));
}

/// Writes iced's pending clipboard content, text alone.
fn write_clipboard(clipboard: &clipboard::Clipboard) {
    if let Some(clipboard::Content::Text(text)) = &clipboard.write
        && let Some(lease) = jfn_platform_abi::try_lease()
    {
        lease.platform().clipboard_write_text(text);
    }
}

/// Writes the focused field's selection to the primary selection whenever the
/// selection changed and is not empty; a selection replaced by an identical
/// one is a change, and a backend that serves none writes nothing.
fn publish_primary(fields: &Fields, last: &mut Option<(Id, u64)>) {
    let Some(lease) = jfn_platform_abi::try_lease() else {
        return;
    };
    let plat = lease.platform();
    let Some(primary) = plat.primary_selection() else {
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
    primary.write_text(text);
}

/// The window point an edit menu raised from the keyboard anchors at: the
/// focused field's caret.
fn caret_anchor(field: &crate::shell::fields::Snapshot) -> WindowPoint {
    window_point(field.caret)
}

/// The menu a right press raises: the edit menu over a shell field, with the
/// focus and the caret act ADR 0012 gives the backend queued first, and the app
/// menu everywhere else the shell overlay owns.
///
/// The field takes focus on Windows and macOS whether or not the press landed
/// inside its selection, so the keys typed after the menu closes reach it and
/// macOS's own Edit menu resolves [`Target::Focused`] to it.
fn report_menu(menu: &str, opened: Result<(), jfn_platform_abi::MenuOpenError>) {
    match opened {
        Ok(()) | Err(jfn_platform_abi::MenuOpenError::NothingSelectable) => {}
        Err(e) => tracing::error!("{menu}: {e}"),
    }
}

fn raise_menu(
    fields: &Fields,
    p: WindowPoint,
    basis: WindowBasis,
    queued: &mut Vec<Apply>,
    restricted: bool,
    actions: crate::shell::ApplicationActions,
) -> Option<WindowPoint> {
    let at = point(p);
    let Some(field) = fields.at(at) else {
        report_menu("app menu", (actions.open_menu)(p, basis, restricted));
        return None;
    };
    let lease = jfn_platform_abi::try_lease()?;
    let backend = lease.platform().display();
    let caret = crate::shell::fields::press_caret(backend, field, at);
    if crate::shell::fields::press_focuses(backend) {
        queued.push(Apply::focus(field.id.clone(), caret));
    } else if let Some(act) = caret {
        queued.push(Apply::act(field.id.clone(), act));
    }
    Some(p)
}

fn publish(model: &Model) {
    jfn_input::publish_shell_state(crate::shell::state::shell_state(
        model.inputs,
        model.stack.occupied(),
    ));
}

/// Writes the overlay surface's visibility and returns once the commit
/// carrying it has landed. The surface's own backend holds the value; the model
/// holds only what it asked for.
fn apply_visibility(surface: SurfaceHandle, model: &Model) -> Visibility {
    let Some(lease) = jfn_platform_abi::try_lease() else {
        return Visibility::Hidden;
    };
    lease
        .platform()
        .set_surface_visibility(surface, model.visibility())
        .acknowledged()
}

fn wait_for_target(
    rt: &tokio::runtime::Runtime,
    surface: SurfaceHandle,
    rx: &mut UnboundedReceiver<Work>,
    wake_tx: &UnboundedSender<Work>,
    pending: &mut Vec<Work>,
) -> Result<jfn_gpu_paint::WindowTarget, TargetWaitError> {
    let lease = jfn_platform_abi::try_lease().ok_or(TargetWaitError::NoPlatform)?;
    let plat = lease.platform();
    let tx = wake_tx.clone();
    plat.on_surface_target_ready(
        surface,
        Box::new(move || {
            drop(tx.send(Work::Redraw));
        }),
    );
    await_target(rt, rx, pending, Instant::now() + TARGET_WAIT, || {
        plat.surface_window_target(surface)
    })
}

fn await_target<T>(
    rt: &tokio::runtime::Runtime,
    rx: &mut UnboundedReceiver<Work>,
    pending: &mut Vec<Work>,
    deadline: Instant,
    mut query: impl FnMut() -> Option<T>,
) -> Result<T, TargetWaitError> {
    loop {
        if let Some(target) = query() {
            return Ok(target);
        }
        if Instant::now() >= deadline {
            return Err(TargetWaitError::Timeout);
        }
        let timeout = deadline.saturating_duration_since(Instant::now());
        match rt.block_on(async { tokio::time::timeout(timeout, rx.recv()).await }) {
            Ok(Some(Work::Shutdown)) => return Err(TargetWaitError::Shutdown),
            Ok(Some(work)) => pending.push(work),
            Ok(None) => return Err(TargetWaitError::Disconnected),
            Err(_elapsed) => return Err(TargetWaitError::Timeout),
        }
    }
}

fn initial_window() -> Result<(WindowExtent, std::ffi::c_int, WindowBasis), LoopStartError> {
    let lease = jfn_platform_abi::try_lease().ok_or(LoopStartError::NoPlatform)?;
    let plat = lease.platform();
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

pub(crate) fn point(p: WindowPoint) -> Point {
    Point::new(p.x() as f32, p.y() as f32)
}

pub(crate) fn window_point(p: Point) -> WindowPoint {
    WindowPoint::from_window(f64::from(p.x), f64::from(p.y))
}

#[cfg(test)]
mod tests {
    /// A thread that reports the end of its closure the way the actor does.
    fn reporting(
        body: impl FnOnce() + Send + 'static,
    ) -> (std::thread::JoinHandle<()>, super::oneshot::Receiver<()>) {
        let (exit, exited) = super::oneshot::channel();
        let thread = std::thread::spawn(move || {
            let _exit = exit;
            body();
        });
        (thread, exited)
    }

    /// The loop's private runtime, as [`super::Actor::spawn`] builds it.
    fn private_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
    }

    #[test]
    fn bounded_join_observes_exit_and_panic() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (thread, exited) = reporting(|| {});
        assert_eq!(
            super::join_bounded(thread, exited, rt.handle(), super::SHUTDOWN_TIMEOUT),
            super::JoinOutcome::Terminated
        );
        let (thread, exited) = reporting(|| std::panic::resume_unwind(Box::new("test panic")));
        assert_eq!(
            super::join_bounded(thread, exited, rt.handle(), super::SHUTDOWN_TIMEOUT),
            super::JoinOutcome::Panicked
        );
    }

    #[test]
    fn bounded_join_does_not_wait_for_a_blocked_worker() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (tx, rx) = super::oneshot::channel::<()>();
        let (thread, exited) = reporting(move || {
            rx.blocking_recv().unwrap_or_default();
        });
        assert_eq!(
            super::join_bounded(thread, exited, rt.handle(), super::Duration::ZERO),
            super::JoinOutcome::TimedOut
        );
        // Release the worker after the bounded wait returns.
        drop(tx);
    }

    #[test]
    fn target_wait_preserves_work_and_observes_readiness() {
        let rt = private_runtime();
        let (tx, mut rx) = super::unbounded_channel();
        tx.send(super::Work::OpenAbout).unwrap();
        let mut pending = Vec::new();
        let mut queries = 0;
        let target = super::await_target(
            &rt,
            &mut rx,
            &mut pending,
            super::Instant::now() + super::TARGET_WAIT,
            || {
                queries += 1;
                (queries == 2).then_some(42)
            },
        );
        assert_eq!(target, Ok(42));
        assert!(matches!(pending.as_slice(), [super::Work::OpenAbout]));
    }

    #[test]
    fn target_wait_stops_on_shutdown_or_deadline() {
        let rt = private_runtime();
        let (tx, mut rx) = super::unbounded_channel();
        tx.send(super::Work::Shutdown).unwrap();
        let mut pending = Vec::new();
        assert_eq!(
            super::await_target(
                &rt,
                &mut rx,
                &mut pending,
                super::Instant::now() + super::TARGET_WAIT,
                || None::<()>
            ),
            Err(super::TargetWaitError::Shutdown)
        );
        // A continuous work stream must not extend the deadline.
        tx.send(super::Work::Redraw).unwrap();
        assert_eq!(
            super::await_target(
                &rt,
                &mut rx,
                &mut pending,
                super::Instant::now(),
                || None::<()>
            ),
            Err(super::TargetWaitError::Timeout)
        );
        assert!(pending.is_empty());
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

        let mut model = Model {
            stack: Stack::testing_settings(),
            screen: crate::connection::Screen::Gone,
            connection: crate::connection::Connection::new(String::new()),
            titlebar: Titlebar::new(),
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

        let mut model = Model {
            stack: Stack::testing_settings(),
            screen: crate::connection::Screen::Gone,
            connection: crate::connection::Connection::new(String::new()),
            titlebar: Titlebar::new(),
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
        let mut model = Model {
            stack: Stack::testing_settings(),
            screen: crate::connection::Screen::Gone,
            connection: crate::connection::Connection::new(String::new()),
            titlebar: Titlebar::new(),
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
        let focused = Id::new("focused-setting");
        assert_eq!(
            focus_after_rebuild(
                Some(Identity::SettingsOverlay),
                Some(Identity::SettingsOverlay),
                Some(crate::shell::settings_overlay::Tab::Settings),
                Some(crate::shell::settings_overlay::Tab::Settings),
                Some(Id::new("initial")),
                Some(focused),
                false,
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
                Some(Id::new("old-focus")),
                true,
            ),
            Some(initial)
        );
    }

    #[test]
    fn resize_or_cache_loss_restores_the_prior_target() {
        let prior = Id::new("prior-focus");
        assert_eq!(
            focus_after_rebuild(
                Some(Identity::SettingsOverlay),
                Some(Identity::SettingsOverlay),
                Some(crate::shell::settings_overlay::Tab::Settings),
                Some(crate::shell::settings_overlay::Tab::Settings),
                Some(Id::new("initial")),
                Some(prior.clone()),
                true,
            ),
            Some(prior)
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
                None,
                true,
            ),
            Some(initial)
        );
    }

    #[test]
    fn tab_directions_are_forward_and_backward_in_settings() {
        let model = Model {
            stack: Stack::testing_settings(),
            screen: crate::connection::Screen::Gone,
            connection: crate::connection::Connection::new(String::new()),
            titlebar: Titlebar::new(),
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
